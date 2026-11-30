//! What one session does from start to end. Sessions of different lanes run at the same time, each on its
//! own thread. They report an `Outcome`; the scheduler alone decides what happens to the job.

use super::guard;
use super::limit::{self, Limit};
use super::process::{self, End, Output};
use super::prompt;
use super::transcript::Transcript;
use crate::agents::{Agent, Placeholders};
use crate::git;
use crate::notify::{Level, Note, Notifier};
use crate::perforce::{self, Verdict, hook};
use crate::store::{self, Config, Delivery, Home, Job, JobDir, Kind, Status, Task};
use anyhow::{Context as _, Result};
use chrono::{DateTime, Local, TimeZone};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const FAILURE_TAIL_CHARS: usize = 3000;
/// How long the reader of an ended agent may take to finish.
const READER_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Plan,
    Work,
    Review,
}

impl Phase {
    pub fn name(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Work => "work",
            Self::Review => "review",
        }
    }
}

#[derive(Clone)]
pub struct Chosen {
    pub agent: Agent,
    pub program: PathBuf,
    pub model: Option<String>,
}

impl Chosen {
    pub fn label(&self) -> String {
        match &self.model {
            Some(model) => format!("{}/{model}", self.agent.name),
            None => self.agent.name.clone(),
        }
    }
}

/// What the sessions share with the scheduler.
pub struct Shared {
    pub home: Home,
    pub dir: JobDir,
    pub job: Job,
    pub config: Config,
    pub notifier: Notifier,
    /// Ends the running sessions when the worker itself fails.
    pub cancel: AtomicBool,
    log: Mutex<()>,
    /// git commands of two lanes must not run at the same moment: they share one repository.
    pub git: Mutex<()>,
}

impl Shared {
    pub fn new(home: Home, dir: JobDir, job: Job, config: Config) -> Self {
        Self {
            notifier: Notifier::from_config(&config),
            home,
            dir,
            job,
            config,
            cancel: AtomicBool::new(false),
            log: Mutex::new(()),
            git: Mutex::new(()),
        }
    }

    pub fn log(&self, message: &str) {
        let line = format!("{} {message}", store::now());
        let _guard = self.log.lock();
        // A background worker has no console, so a failed write here is not an error.
        let _ = writeln!(anstream::stdout(), "{}", crate::ui::log_line(&line));
        append(&self.dir.worker_log(), &line);
    }

    pub fn notify(&self, level: Level, event: &str, lines: Vec<String>) {
        let note = Note {
            level,
            title: format!("{}: {event}", self.job.title),
            lines,
        };
        let entry = serde_json::json!({
            "time": store::now(),
            "event": event,
            "lines": note.lines,
        });
        append(&self.dir.events_file(), &entry.to_string());
        for (channel, result) in self.notifier.send(&note) {
            if let Err(error) = result {
                self.log(&format!("{} note not sent: {error}", channel.name()));
            }
        }
    }

    pub fn notify_blocked(&self, task: &Task) {
        self.notify(
            Level::Warning,
            &format!("task {} is blocked", task.id),
            vec![
                task.title.clone(),
                task.result.clone(),
                format!(
                    "After you resolve it: autopilot task reopen {} --job {}, then autopilot start {}",
                    task.id, self.job.id, self.job.id
                ),
            ],
        );
    }

    pub fn progress(&self) -> Result<String> {
        let tasks = self.dir.queue().tasks()?;
        let count = |status| tasks.iter().filter(|t| t.status == status).count();
        Ok(format!(
            "{} of {} tasks done, {} blocked",
            count(Status::Done),
            tasks.len(),
            count(Status::Blocked)
        ))
    }

    pub fn poll(&self) -> Duration {
        Duration::from_millis(self.config.worker.poll_millis.max(10))
    }

    pub fn stop_requested(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.dir.stop_file().exists()
    }

    /// Takes the variables that the policy forbids out of a command's environment.
    fn guarded(&self, mut command: std::process::Command) -> std::process::Command {
        for pattern in &self.config.policy.env_remove {
            let (name, prefix) = match pattern.strip_suffix('*') {
                Some(prefix) => (prefix, true),
                None => (pattern.as_str(), false),
            };
            let name = name.to_ascii_uppercase();
            for (variable, _) in std::env::vars_os() {
                let upper = variable.to_string_lossy().to_ascii_uppercase();
                if upper == name || (prefix && upper.starts_with(&name)) {
                    command.env_remove(variable);
                }
            }
        }
        command
    }

    fn environment(
        &self,
        task: Option<&str>,
        lane: &str,
        number: u32,
    ) -> Result<Vec<(String, OsString)>> {
        let executable = std::env::current_exe()?;
        // The agent must find this same autopilot program by name.
        let mut path: Vec<PathBuf> = executable
            .parent()
            .map(Path::to_path_buf)
            .into_iter()
            .collect();
        if let Some(existing) = std::env::var_os("PATH") {
            path.extend(std::env::split_paths(&existing));
        }
        let temp = self.job.temp.as_os_str().to_os_string();
        let mut environment: Vec<(&str, OsString)> = vec![
            ("PATH", std::env::join_paths(path)?),
            // Tools that ask the system for a temporary folder use the job's too.
            ("AUTOPILOT_TEMP", temp.clone()),
            ("TMPDIR", temp.clone()),
            ("TEMP", temp.clone()),
            ("TMP", temp),
            ("AUTOPILOT_HOME", self.home.root().into()),
            ("AUTOPILOT_JOB", self.job.id.clone().into()),
            ("AUTOPILOT_BIN", executable.into()),
            ("AUTOPILOT_SESSION", number.to_string().into()),
            ("AUTOPILOT_TASK", task.unwrap_or_default().into()),
            ("AUTOPILOT_LANE", lane.into()),
        ];
        // Last, so that the policy has the final word.
        Ok(environment
            .drain(..)
            .map(|(name, value)| (name.to_string(), value))
            .chain(
                self.config
                    .policy
                    .env
                    .iter()
                    .map(|(name, value)| (name.clone(), value.into())),
            )
            .collect())
    }

    /// Runs a hook, verify or command line in a lane's folder. Returns the end of its output.
    pub fn run_shell(
        &self,
        name: &str,
        line: &str,
        place: &Place,
        task: Option<&str>,
    ) -> Result<(End, String)> {
        let id = task.unwrap_or("job");
        let base = format!("{name}-{id}-{:04}", place.number);
        let output = self.dir.logs_dir().join(format!("{base}.out"));
        let errors = self.dir.logs_dir().join(format!("{base}.err"));
        let running = process::spawn(
            self.guarded(process::shell_command(line)),
            &place.folder,
            &self.environment(task, &place.lane, place.number)?,
            Output::File(&output),
            &errors,
        )?;
        let limit = Duration::from_secs(self.job.limits.verify_minutes.saturating_mul(60));
        let end = running.wait(limit, self.poll(), || self.stop_requested())?;
        let text = format!("{}\n{}", limit::tail(&output), limit::tail(&errors));
        self.log(&format!("{name} ({id}): {}", end.describe()));
        Ok((end, last_chars(text.trim(), FAILURE_TAIL_CHARS)))
    }

    /// Records a failed attempt. Returns true when the task has no attempts left and is now blocked.
    pub fn count_failure(&self, id: &str, reason: &str) -> Result<bool> {
        let max = self.job.limits.max_attempts;
        let task = self.dir.queue().update(id, |task| {
            task.attempts += 1;
            task.last_failure = reason.to_string();
            if task.attempts >= max {
                task.status = Status::Blocked;
                task.result = format!("Failed {} times. Last: {reason}", task.attempts);
            } else {
                // Active: the next session of the lane takes it again before new work.
                task.status = Status::Active;
                task.result.clear();
            }
            Ok(task.clone())
        })?;
        let blocked = task.status == Status::Blocked;
        self.log(&format!(
            "task {id} failed (attempt {} of {max}){}",
            task.attempts,
            if blocked { ": blocked" } else { "" }
        ));
        if blocked {
            self.notify_blocked(&task);
        }
        Ok(blocked)
    }

    /// What follows a task that passed its checks: the commit in a job worktree, then the hook.
    /// Returns false when the commit failed, which counts as a failed attempt.
    fn accept(&self, task: &Task, place: &Place) -> Result<bool> {
        if self.job.worktree.is_some() {
            let committed = {
                let _guard = self.git.lock();
                git::commit_all(&place.folder, &format!("{}: {}", task.id, task.title))
            };
            if let Err(error) = committed {
                self.count_failure(&task.id, &format!("The commit failed: {error:#}"))?;
                return Ok(false);
            }
        }
        self.dir.queue().update(&task.id, |t| {
            t.status = Status::Done;
            Ok(())
        })?;
        self.log(&format!("task {} done", task.id));
        self.notify(
            Level::Good,
            &format!("task {} done", task.id),
            vec![task.title.clone(), task.result.clone(), self.progress()?],
        );
        if let Some(hook) = &self.job.hooks.after_task {
            let (end, output) = self.run_shell("after_task", hook, place, Some(&task.id))?;
            if !end.succeeded() && end != End::Interrupted {
                self.notify(
                    Level::Warning,
                    &format!("the after_task hook failed for {}", task.id),
                    vec![end.describe(), output],
                );
            }
        }
        Ok(true)
    }
}

/// Where something runs.
#[derive(Debug, Clone)]
pub struct Place {
    pub number: u32,
    pub lane: String,
    pub folder: PathBuf,
}

pub struct Spec {
    pub place: Place,
    pub phase: Phase,
    /// `None` for the review.
    pub task: Option<Task>,
    /// `None` for a command task, which needs no agent.
    pub agent: Option<Chosen>,
    /// A note for the prompt, such as work that must be merged by hand.
    pub note: String,
    /// The agent of the review gate. `None`: the task's own agent, in a fresh session.
    pub reviewer: Option<Chosen>,
    /// The task was open, not left active by an earlier session.
    pub was_open: bool,
}

#[derive(Default)]
pub struct Outcome {
    pub number: u32,
    pub lane: String,
    pub task: Option<String>,
    pub review: bool,
    pub agent: String,
    pub interrupted: bool,
    /// The session ran to a verdict: a report, a completion or new tasks.
    pub reported: bool,
    pub succeeded: bool,
    pub failed_fast: bool,
    pub done: u32,
    pub blocked: u32,
    pub added: usize,
    pub completion: Option<String>,
    pub limit: Option<Limit>,
    /// A `before_session` hook failed, so no agent started. How it ended and what it said.
    pub hook_failed: Option<String>,
    /// An agent session got past its `before_session` hooks.
    pub hooks_passed: bool,
    /// The worker cannot go on.
    pub fatal: Option<String>,
}

/// Runs a session and always returns an outcome, so that the scheduler never waits for one that is lost.
pub fn run(shared: &Shared, spec: Spec) -> Outcome {
    let mut outcome = Outcome {
        number: spec.place.number,
        lane: spec.place.lane.clone(),
        task: spec.task.as_ref().map(|t| t.id.clone()),
        review: spec.phase == Phase::Review,
        agent: spec
            .agent
            .as_ref()
            .map(|c| c.agent.name.clone())
            .unwrap_or_default(),
        ..Default::default()
    };
    let result = match &spec.agent {
        Some(chosen) => agent_session(shared, &spec, chosen, &mut outcome),
        None => command_task(shared, &spec, &mut outcome),
    };
    if let Err(error) = result {
        outcome.fatal = Some(format!("worker error: {error:#}"));
    }
    outcome
}

fn command_task(shared: &Shared, spec: &Spec, outcome: &mut Outcome) -> Result<()> {
    let task = spec.task.as_ref().context("a command needs a task")?;
    let command = task
        .command
        .clone()
        .context("a command task has no command")?;
    let queue = shared.dir.queue();
    shared.log(&format!("command task {}: {command}", task.id));
    let began = Instant::now();
    let (end, output) = shared.run_shell("command", &command, &spec.place, Some(&task.id))?;
    queue.update(&task.id, |t| {
        t.seconds += began.elapsed().as_secs();
        Ok(())
    })?;
    outcome.reported = true;
    outcome.succeeded = true;
    if end == End::Interrupted {
        outcome.interrupted = true;
        return Ok(());
    }
    if end.succeeded() {
        queue.finish(&task.id, Status::Reported, &output)?;
        if shared.accept(&queue.get(&task.id)?, &spec.place)? {
            outcome.done = 1;
        }
        return Ok(());
    }
    // An agent takes over, and the command becomes the check of its work.
    queue.update(&task.id, |t| {
        t.kind = Kind::Work;
        t.verify = Some(command.clone());
        t.details = format!(
            "{}\nFix the cause so that this command succeeds: {command}",
            t.details
        );
        Ok(())
    })?;
    let reason = format!(
        "The command `{command}` failed ({}). Output:\n{output}",
        end.describe()
    );
    if shared.count_failure(&task.id, &reason)? {
        outcome.blocked = 1;
    }
    Ok(())
}

fn agent_session(
    shared: &Shared,
    spec: &Spec,
    chosen: &Chosen,
    outcome: &mut Outcome,
) -> Result<()> {
    let place = &spec.place;
    let number = place.number;
    let queue = shared.dir.queue();
    let task = spec.task.as_ref();
    let task_id = task.map(|t| t.id.as_str());

    let hooks = [
        &shared.config.policy.hooks.before_session,
        &shared.job.hooks.before_session,
    ];
    for hook in hooks.into_iter().flatten() {
        let (end, output) = shared.run_shell("before_session", hook, place, task_id)?;
        if end == End::Interrupted {
            outcome.interrupted = true;
            return Ok(());
        }
        if !end.succeeded() {
            // Nothing was tried: the task is as it was, and the scheduler tries again later.
            if let Some(task) = task.filter(|_| spec.was_open) {
                queue.update(&task.id, |t| {
                    t.status = Status::Open;
                    Ok(())
                })?;
            }
            outcome.hook_failed = Some(format!("{}\n{output}", end.describe()));
            return Ok(());
        }
    }
    outcome.hooks_passed = true;

    let logs = shared.dir.logs_dir();
    let file = |extension: &str| logs.join(format!("session-{number:04}.{extension}"));
    let prompt_file = file("md");
    let status_file = file("status.md");
    let before = queue.tasks()?;
    let p4_baseline = file("p4-opened.txt");
    let mut perforce_task = None;
    if let Some(task) = task.filter(|t| {
        shared.job.perforce != Delivery::Off && spec.phase == Phase::Work && t.kind == Kind::Work
    }) {
        // What is open now belongs to others. Then the task gets its own changelist. A session that
        // cannot have both must not start.
        let prepared = perforce::opened(&place.folder, &shared.job.temp).and_then(|opened| {
            let marker = perforce::marker(&shared.job.id, &task.id);
            let number =
                perforce::task_changelist(&place.folder, &shared.job.temp, &marker, &task.title)?;
            Ok(PerforceTask {
                number,
                marker,
                opened_before: opened,
            })
        });
        match prepared {
            Ok(prepared) => {
                fs::write(&p4_baseline, prepared.opened_before.join("\n") + "\n")?;
                shared.log(&format!(
                    "task {}: its Perforce changelist is {}",
                    task.id, prepared.number
                ));
                perforce_task = Some(prepared);
            }
            Err(error) => {
                outcome.fatal = Some(format!(
                    "cannot prepare Perforce: {error:#} (is the server up, and are you logged in?)"
                ));
                return Ok(());
            }
        }
    }
    let guarded = shared.config.policy.guards();
    let baselines = if guarded {
        Some(Baselines::take(shared, place, task_id)?)
    } else {
        None
    };
    fs::write(
        &prompt_file,
        prompt::build(&prompt::Session {
            job: &shared.job,
            dir: &shared.dir,
            task,
            tasks: &before,
            folder: &place.folder,
            status_file: &status_file,
            note: &spec.note,
            p4_baseline: &p4_baseline,
            p4_changelist: perforce_task.as_ref().map(|p| p.number),
            policy: &shared.config.policy,
        }),
    )?;
    if spec.phase == Phase::Review {
        remove_if_present(&shared.dir.completion_file())?;
    }
    let label = match task {
        Some(task) => format!("{} {}", task.id, task.title),
        None => "final review".to_string(),
    };
    store::write_atomic(&status_file, &format!("Now: starting {label}\n"))?;
    let lane = if place.lane.is_empty() {
        String::new()
    } else {
        format!(" [{}]", place.lane)
    };
    shared.log(&format!(
        "session {number}: {} with {}{lane}: {label}",
        spec.phase.name(),
        chosen.label()
    ));

    let launch = format!(
        "Read the file {} and follow it exactly.",
        prompt_file.display()
    );
    let mut arguments = chosen.agent.arguments(
        &Placeholders {
            prompt: &launch,
            job_dir: shared.dir.root(),
            temp_dir: &shared.job.temp,
            workdir: &place.folder,
        },
        chosen.model.as_deref(),
    );
    let mut environment = shared.environment(task_id, &place.lane, number)?;
    let hooks = PerforceHooks::set_up(
        shared,
        chosen,
        &place.folder,
        perforce_task.as_ref().map(|p| p.number),
        &file("hooks.json"),
        &file("p4-hooks"),
    )?;
    if let Some(hooks) = &hooks {
        arguments.extend(hooks.arguments.iter().cloned());
        environment.extend(hooks.environment.iter().cloned());
    }
    let transcript_file = file("log");
    let errors = file("err");
    let max_bytes = shared.config.cleanup.max_transcript_mb * 1024 * 1024;
    let transcript = Arc::new(Mutex::new(
        Transcript::create(&transcript_file, chosen.agent.stream, max_bytes)
            .with_context(|| format!("cannot write {}", transcript_file.display()))?,
    ));
    let mut running = process::spawn(
        shared.guarded(process::program_command(&chosen.program, &arguments)),
        &place.folder,
        &environment,
        Output::Pipe,
        &errors,
    )?;
    let source = running.take_output().context("the agent has no output")?;
    let (finished, reading) = mpsc::channel();
    let sink = transcript.clone();
    thread::spawn(move || {
        Transcript::consume(&sink, source);
        let _ = finished.send(());
    });

    let began = Instant::now();
    let time_limit = Duration::from_secs(shared.job.limits.session_minutes.saturating_mul(60));
    let end = running.wait(time_limit, shared.poll(), || shared.stop_requested())?;
    // The process tree is gone, so the pipe closes. A helper that escaped it must not hang the worker.
    if reading.recv_timeout(READER_TIMEOUT) == Err(RecvTimeoutError::Timeout) {
        shared.log(&format!("session {number}: its output did not close"));
    }
    let seconds = began.elapsed().as_secs();
    shared.log(&format!(
        "session {number} ended after {}: {}",
        crate::ui::duration(seconds),
        end.describe()
    ));
    if let Some(task) = task {
        queue.update(&task.id, |t| {
            t.seconds += seconds;
            Ok(())
        })?;
    }

    let (stream_failed, rejected, diagnostics, written) = {
        let transcript = transcript
            .lock()
            .map_err(|_| anyhow::anyhow!("the transcript is broken"))?;
        (
            transcript.failed,
            transcript.rejected,
            transcript.diagnostics(),
            limit::tail(&transcript_file),
        )
    };
    outcome.interrupted = end == End::Interrupted;
    outcome.succeeded = end.succeeded() && !stream_failed;
    if outcome.succeeded && hooks.as_ref().is_some_and(PerforceHooks::did_not_run) {
        let why = format!(
            "The Perforce hooks of session {number} never ran, so its edits were not opened automatically. Check the changelist and `p4 reconcile -n` before you rely on it."
        );
        shared.log(&why);
        shared.notify(Level::Warning, "the Perforce hooks did not run", vec![why]);
    }
    outcome.failed_fast = seconds < shared.config.worker.fast_failure_seconds;

    // The agent said so itself: this holds whatever else happened.
    if let Some(reset) = rejected {
        outcome.limit = Some(Limit::Rate {
            line: format!("{} refuses requests (usage limit)", chosen.agent.name),
            reset: reset.and_then(|seconds| Local.timestamp_opt(seconds, 0).single()),
        });
    }

    // Before anything is accepted: did the session touch what only a person changes?
    if let Some(baselines) = &baselines {
        let touched = baselines.protected_changes(shared, place)?;
        if !touched.is_empty() {
            let why = format!(
                "The session changed protected files: {}. Only a person changes them: restore them exactly (do not undo anything else).",
                touched.join(", ")
            );
            shared.log(&why);
            shared.notify(
                Level::Warning,
                "protected files were changed",
                vec![why.clone()],
            );
            match task {
                Some(task) => {
                    outcome.reported = true;
                    if shared.count_failure(&task.id, &why)? {
                        outcome.blocked = 1;
                    }
                    return Ok(());
                }
                None => {
                    outcome.fatal = Some(why);
                    return Ok(());
                }
            }
        }
    }

    match task {
        Some(task) => {
            let now = queue.get(&task.id)?;
            outcome.reported = now.status != Status::Active && now.status != Status::Open;
            match now.status {
                // `Done` is a report that no session made, such as one by hand during a session.
                Status::Reported | Status::Done => {
                    let judged = Judged {
                        task: &now,
                        place,
                        perforce_task: perforce_task.as_ref(),
                        baselines: baselines.as_ref(),
                        reviewer: spec.reviewer.as_ref().unwrap_or(chosen),
                    };
                    verify_done(shared, &judged, outcome)?
                }
                Status::Blocked => {
                    outcome.blocked = 1;
                    shared.notify_blocked(&now);
                }
                Status::Open | Status::Active => {}
            }
        }
        None => {
            if !outcome.interrupted {
                outcome.completion = read_optional(&shared.dir.completion_file())?;
            }
            outcome.added = queue.tasks()?.len().saturating_sub(before.len());
            outcome.reported = outcome.completion.is_some() || outcome.added > 0;
        }
    }

    if let Some(prepared) = &perforce_task
        && perforce::delete_if_empty(&place.folder, &shared.job.temp, prepared.number)
    {
        shared.log(&format!("removed the empty changelist {}", prepared.number));
    }
    if outcome.reported || outcome.interrupted {
        return Ok(());
    }
    let error_text = format!("{diagnostics}\n{}", limit::tail(&errors));
    // Text is searched for a limit only when the session failed and reported nothing: a good session may
    // write about rate limits as part of its work.
    if outcome.limit.is_none()
        && end != End::TimedOut
        && (!outcome.succeeded || outcome.failed_fast)
    {
        outcome.limit = limit::detect(&error_text, Local::now(), &chosen.agent.limit_patterns);
    }
    // A refused session did not try the task, so it costs no attempt.
    if outcome.limit.is_none()
        && let Some(task) = task
    {
        let tail = last_chars(
            &format!("{written}\n{}", limit::tail(&errors)),
            FAILURE_TAIL_CHARS,
        );
        let reason = format!(
            "The session ended without a report ({}). Last output:\n{tail}",
            end.describe()
        );
        if shared.count_failure(&task.id, &reason)? {
            outcome.blocked = 1;
        }
    }
    Ok(())
}

/// Asks the server whether what a session reported about Perforce holds. Returns false when the task is
/// not accepted; the failure is then recorded.
fn check_delivery(
    shared: &Shared,
    task: &Task,
    place: &Place,
    prepared: &PerforceTask,
    outcome: &mut Outcome,
) -> Result<bool> {
    let (folder, scratch) = (&place.folder, &shared.job.temp);
    let delivery = shared.job.perforce;
    let checked = match task.changelist {
        Some(number) => perforce::check_changelist(
            &perforce::Delivered {
                folder,
                scratch,
                delivery,
                marker: &prepared.marker,
                given: prepared.number,
                opened_before: &prepared.opened_before,
            },
            number,
        ),
        // "No changes": then the task's changelist must be empty.
        None => perforce::holds_files(folder, scratch, prepared.number).map(|holds| {
            if holds {
                Verdict::Wrong(format!(
                    "The report says no changes, but changelist {} holds files.",
                    prepared.number
                ))
            } else {
                Verdict::Good
            }
        }),
    };
    let problem = match checked {
        Ok(Verdict::Good) => {
            if let Some(number) = task.changelist {
                let state = if delivery == Delivery::Submit {
                    "submitted"
                } else {
                    "pending"
                };
                shared.log(&format!("task {}: changelist {number} is {state}", task.id));
            }
            return Ok(true);
        }
        Ok(Verdict::Foreign(files)) => {
            // Another session cannot repair this, and must not try: the user decides.
            let why = format!(
                "Changelist {} holds files that were open before the session, so they are someone else's work: {}. Check it before anything else happens.",
                task.changelist.unwrap_or(prepared.number),
                files.join(", ")
            );
            shared.dir.queue().update(&task.id, |t| {
                t.status = Status::Blocked;
                t.result = why.clone();
                Ok(())
            })?;
            shared.log(&format!("task {} blocked: {why}", task.id));
            shared.notify(
                Level::Error,
                &format!("task {}: wrong files in a changelist", task.id),
                vec![why],
            );
            outcome.blocked = 1;
            return Ok(false);
        }
        Ok(Verdict::Wrong(why)) => why,
        Err(error) => format!("The changelist could not be checked: {error:#}"),
    };
    if shared.count_failure(&task.id, &problem)? {
        outcome.blocked = 1;
    }
    Ok(false)
}

/// What lets a session of a Perforce job open its files: the variables that `autopilot p4` reads, and
/// for an agent with hooks, the arguments that install them.
struct PerforceHooks {
    environment: Vec<(String, OsString)>,
    arguments: Vec<OsString>,
    heartbeat: PathBuf,
}

impl PerforceHooks {
    /// `None` when the job does not use Perforce.
    fn set_up(
        shared: &Shared,
        chosen: &Chosen,
        folder: &Path,
        change: Option<u32>,
        settings: &Path,
        heartbeat: &Path,
    ) -> Result<Option<Self>> {
        if shared.job.perforce == Delivery::Off {
            return Ok(None);
        }
        remove_if_present(heartbeat)?;
        let environment = hook::Session {
            folder,
            change,
            since: u64::try_from(Local::now().timestamp())?,
            may_submit: shared.job.perforce == Delivery::Submit,
            heartbeat,
        }
        .environment();
        let arguments = chosen.agent.hook_arguments(settings);
        if !arguments.is_empty() {
            store::write_json(settings, &hook::settings(&std::env::current_exe()?))?;
        }
        Ok(Some(Self {
            environment,
            arguments,
            heartbeat: heartbeat.to_path_buf(),
        }))
    }

    /// True for an agent that was given hooks and never ran one.
    fn did_not_run(&self) -> bool {
        !self.arguments.is_empty() && !self.heartbeat.exists()
    }
}

/// What a Perforce task's session was given.
struct PerforceTask {
    number: u32,
    marker: String,
    opened_before: Vec<String>,
}

struct Judged<'a> {
    task: &'a Task,
    place: &'a Place,
    perforce_task: Option<&'a PerforceTask>,
    baselines: Option<&'a Baselines>,
    /// The reviewer when the policy names none: the agent of the review phase, else the worker's.
    reviewer: &'a Chosen,
}

/// Checks a task that a session reported as done.
fn verify_done(shared: &Shared, judged: &Judged, outcome: &mut Outcome) -> Result<()> {
    let Judged {
        task,
        place,
        perforce_task,
        ..
    } = *judged;
    if let Some(verify) = &task.verify {
        // A check that a stop prevented or cut off says nothing about the work: the task opens again
        // without a failed attempt, and is never counted as done unverified.
        let checked = if outcome.interrupted {
            None
        } else {
            Some(shared.run_shell("verify", verify, place, Some(&task.id))?)
        };
        let Some((end, output)) = checked.filter(|(end, _)| *end != End::Interrupted) else {
            outcome.interrupted = true;
            return shared.dir.queue().update(&task.id, |t| {
                t.status = Status::Active;
                t.last_failure =
                    "Reported done, but the worker stopped before verification.".into();
                Ok(())
            });
        };
        if !end.succeeded() {
            let mut reason = format!(
                "The verify command `{verify}` failed ({}). Output:\n{output}",
                end.describe()
            );
            if let Some(number) = task.changelist {
                reason = format!(
                    "The session had reported changelist {number} (see whether it is submitted; a fix then goes into a new changelist).\n{reason}"
                );
            }
            if shared.count_failure(&task.id, &reason)? {
                outcome.blocked = 1;
            }
            return Ok(());
        }
    }
    if let Some(prepared) = perforce_task
        && !check_delivery(shared, task, place, prepared, outcome)?
    {
        return Ok(());
    }
    if !review_and_deliver(shared, judged, outcome)? {
        return Ok(());
    }
    if shared.accept(task, place)? {
        outcome.done = 1;
    }
    Ok(())
}

/// What the task changed since its first session, and what all sessions changed since this one began.
struct Baselines {
    task: guard::Snapshot,
    task_file: PathBuf,
    session: guard::Snapshot,
}

impl Baselines {
    fn take(shared: &Shared, place: &Place, task: Option<&str>) -> Result<Self> {
        let session = {
            let _guard = shared.git.lock();
            guard::snapshot(&place.folder)?
        };
        let name = task.unwrap_or("review");
        let task_file = shared.dir.root().join(format!("baseline-{name}.json"));
        // An earlier session of the task left its start here: its changes belong to the task.
        let first = match task.map(|_| store::read_json(&task_file)).transpose()? {
            Some(Some(found)) => found,
            _ => {
                if task.is_some() {
                    store::write_json(&task_file, &session)?;
                }
                session.clone()
            }
        };
        Ok(Self {
            task: first,
            task_file,
            session,
        })
    }

    fn changes(&self, shared: &Shared, place: &Place) -> Result<(guard::Snapshot, Vec<String>)> {
        let _guard = shared.git.lock();
        let now = guard::snapshot(&place.folder)?;
        let files = guard::changed(&place.folder, &self.task, &now)?;
        Ok((now, files))
    }

    /// Protected files that this session changed, or that the task still holds changed.
    fn protected_changes(&self, shared: &Shared, place: &Place) -> Result<Vec<String>> {
        let (now, of_task) = self.changes(shared, place)?;
        let of_session = {
            let _guard = shared.git.lock();
            guard::changed(&place.folder, &self.session, &now)?
        };
        let globs = &shared.config.policy.protected;
        // A file that the session put back as the task found it is no longer a change of the task.
        let restored: Vec<&String> = of_session
            .iter()
            .filter(|file| !of_task.contains(file))
            .collect();
        let mut touched = guard::matching(&of_task, globs);
        touched.extend(
            guard::matching(&of_session, globs)
                .into_iter()
                .filter(|file| !restored.contains(&file)),
        );
        touched.sort();
        touched.dedup();
        Ok(touched)
    }
}

/// The review gate and the delivery step. Returns false when the task is not accepted; the failure is
/// then recorded.
fn review_and_deliver(shared: &Shared, judged: &Judged, outcome: &mut Outcome) -> Result<bool> {
    let (task, place) = (judged.task, judged.place);
    let Some(baselines) = judged.baselines else {
        return Ok(true);
    };
    let (_, changed) = baselines.changes(shared, place)?;
    let reviewed = match &shared.config.policy.review {
        Some(gate) => guard::matching(&changed, &gate.paths),
        None => Vec::new(),
    };
    let before = guard::fingerprint(&place.folder, &changed)?;
    if !reviewed.is_empty()
        && let Err(why) = review(shared, judged, &baselines.task.head, &changed, &reviewed)?
    {
        if shared.stop_requested() {
            reopen_unchecked(shared, task)?;
            outcome.interrupted = true;
        } else if shared.count_failure(&task.id, &why)? {
            outcome.blocked = 1;
        }
        return Ok(false);
    }
    if guard::fingerprint(&place.folder, &changed)? != before {
        if shared.count_failure(&task.id, "Files changed while they were reviewed.")? {
            outcome.blocked = 1;
        }
        return Ok(false);
    }
    if let Some(deliver) = &shared.config.policy.hooks.deliver
        && !changed.is_empty()
    {
        // The list and the report go in files: their text never becomes part of a command line.
        let data = shared.job.temp.join(format!("deliver-{}", task.id));
        store::write_json(
            &data.with_extension("json"),
            &serde_json::json!({
                "job": shared.job.id,
                "task": task.id,
                "title": task.title,
                "result": task.result,
                "base": baselines.task.head,
                "files": changed,
                "excluded": baselines.task.dirty.keys()
                    .filter(|file| !changed.contains(file))
                    .collect::<Vec<_>>(),
            }),
        )?;
        let (end, output) = shared.run_shell("deliver", deliver, place, Some(&task.id))?;
        if end == End::Interrupted {
            reopen_unchecked(shared, task)?;
            outcome.interrupted = true;
            return Ok(false);
        }
        if !end.succeeded() {
            let why = format!(
                "The delivery failed ({}). Output:\n{output}",
                end.describe()
            );
            if shared.count_failure(&task.id, &why)? {
                outcome.blocked = 1;
            }
            return Ok(false);
        }
    }
    let _ = fs::remove_file(&baselines.task_file);
    Ok(true)
}

fn reopen_unchecked(shared: &Shared, task: &Task) -> Result<()> {
    shared.dir.queue().update(&task.id, |t| {
        t.status = Status::Active;
        t.last_failure = "Reported done, but the worker stopped before verification.".into();
        Ok(())
    })
}

/// Runs a fresh agent on the difference. `Ok(Err(why))` is a change that was not approved.
fn review(
    shared: &Shared,
    judged: &Judged,
    base: &str,
    changed: &[String],
    reviewed: &[String],
) -> Result<std::result::Result<(), String>> {
    let (task, place) = (judged.task, judged.place);
    let gate = shared
        .config
        .policy
        .review
        .clone()
        .context("there is a review gate")?;
    let chosen = judged.reviewer;
    let logs = shared.dir.logs_dir();
    let file = |extension: &str| {
        logs.join(format!(
            "review-{}-{:04}.{extension}",
            task.id, place.number
        ))
    };
    let diff_file = file("diff");
    {
        let _guard = shared.git.lock();
        fs::write(
            &diff_file,
            guard::diff(&place.folder, base, changed, &shared.job.temp)?,
        )?;
    }
    let verdict = file("verdict");
    remove_if_present(&verdict)?;
    let mut text = include_str!("../../templates/gate-review.md")
        .replace("{{diff}}", &diff_file.display().to_string())
        .replace("{{scratch}}", &shared.job.temp.display().to_string())
        .replace("{{files}}", &reviewed.join(", "))
        .replace(
            "{{task}}",
            &format!(
                "{} {}\n{}\n{}",
                task.id, task.title, task.details, task.acceptance
            ),
        );
    if let Some(prompt) = &gate.prompt {
        let path = place.folder.join(prompt);
        let extra = fs::read_to_string(&path)
            .with_context(|| format!("cannot read the review prompt {}", path.display()))?;
        text.push_str("\n## What this project's reviewer checks\n");
        text.push_str(&extra);
    }
    let prompt_file = file("md");
    fs::write(&prompt_file, text)?;
    shared.log(&format!(
        "review of {} with {}: {}",
        task.id,
        chosen.label(),
        reviewed.join(", ")
    ));
    let launch = format!(
        "Read the file {} and follow it exactly.",
        prompt_file.display()
    );
    let mut arguments = chosen.agent.arguments(
        &Placeholders {
            prompt: &launch,
            job_dir: shared.dir.root(),
            temp_dir: &shared.job.temp,
            workdir: &place.folder,
        },
        chosen.model.as_deref(),
    );
    let mut environment = shared.environment(None, &place.lane, place.number)?;
    environment.push(("AUTOPILOT_VERDICT".into(), verdict.clone().into()));
    // A reviewer has no changelist, so it can open nothing.
    let hooks = PerforceHooks::set_up(
        shared,
        chosen,
        &place.folder,
        None,
        &file("hooks.json"),
        &file("p4-hooks"),
    )?;
    if let Some(hooks) = hooks {
        arguments.extend(hooks.arguments);
        environment.extend(hooks.environment);
    }
    let transcript = Arc::new(Mutex::new(Transcript::create(
        &file("log"),
        chosen.agent.stream,
        shared.config.cleanup.max_transcript_mb * 1024 * 1024,
    )?));
    let mut running = process::spawn(
        shared.guarded(process::program_command(&chosen.program, &arguments)),
        &place.folder,
        &environment,
        Output::Pipe,
        &file("err"),
    )?;
    let source = running
        .take_output()
        .context("the reviewer has no output")?;
    let (finished, reading) = mpsc::channel();
    let sink = transcript.clone();
    thread::spawn(move || {
        Transcript::consume(&sink, source);
        let _ = finished.send(());
    });
    let limit = Duration::from_secs(shared.job.limits.session_minutes.saturating_mul(60));
    let end = running.wait(limit, shared.poll(), || shared.stop_requested())?;
    let _ = reading.recv_timeout(READER_TIMEOUT);
    let Some(answer) = read_optional(&verdict)? else {
        return Ok(Err(format!(
            "The reviewer gave no verdict ({}).",
            end.describe()
        )));
    };
    match answer.split_once('\n') {
        Some(("approve", findings)) => {
            shared.log(&format!(
                "review of {} approved: {}",
                task.id,
                crate::ui::clip(findings, 200)
            ));
            Ok(Ok(()))
        }
        Some((_, findings)) => Ok(Err(format!("The review rejected the change:\n{findings}"))),
        None => Ok(Err("The reviewer's verdict could not be read.".into())),
    }
}

pub fn append(path: &Path, line: &str) {
    let result = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| writeln!(file, "{line}"));
    if let Err(error) = result {
        let _ = writeln!(
            anstream::stderr(),
            "cannot write {}: {error}",
            path.display()
        );
    }
}

pub fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(error).with_context(|| format!("cannot remove {}", path.display()))
        }
        _ => Ok(()),
    }
}

fn read_optional(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn last_chars(text: &str, count: usize) -> String {
    let skip = text.chars().count().saturating_sub(count);
    text.chars().skip(skip).collect()
}

pub fn stamp(time: DateTime<Local>) -> String {
    time.format("%Y-%m-%d %H:%M").to_string()
}
