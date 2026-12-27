//! What one session does from start to end. Sessions of different lanes run at the same time, each on its
//! own thread. They report an `Outcome`; the scheduler alone decides what happens to the job.

use super::deliver::{self, Prepared};
use super::guard;
use super::limit::{self, Limit};
use super::process::{self, End, Output};
use super::prompt;
use super::transcript::Transcript;
use crate::agents::{Agent, Placeholders};
use crate::board;
use crate::git;
use crate::links;
use crate::notify::{Channel, Level, Note, Notifier};
use crate::notify_command;
use crate::perforce::submit::At;
use crate::perforce::{self, hook, submit};
use crate::store::{
    self, AgentLimit, CLAUDE_API, Config, Delivery, Home, Job, JobDir, Kind, ORCHESTRATOR_VARIABLE,
    PhaseRules, Rule, RuleFile, SharedLimits, Status, Task,
};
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
    /// Variables of this agent only, such as its API key.
    pub environment: Vec<(String, OsString)>,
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
    notes: Mutex<()>,
    /// git commands of two lanes must not run at the same moment: they share one repository.
    pub git: Mutex<()>,
}

impl Shared {
    /// What a `claude-api` session gets. `None` when the key cannot be had: `claude` then runs instead.
    pub fn api_environment(&self) -> Option<Vec<(String, OsString)>> {
        let api = &self.config.claude_api;
        let key = match &api.key_command {
            Some(line) => crate::bot::from_command(line, "API key"),
            None => Ok(api.key.clone().unwrap_or_default()),
        };
        match key {
            Ok(key) => Some(vec![("ANTHROPIC_API_KEY".into(), key.into())]),
            Err(error) => {
                self.log(&format!("{CLAUDE_API} is left out: {error:#}"));
                None
            }
        }
    }

    /// Records for every worker that the account of an agent has no credit, when its output says so.
    pub fn note_empty_credit(&self, agent: &Agent, files: &[PathBuf]) -> Result<()> {
        let found = files.iter().find_map(|file| {
            limit::detect(&limit::tail(file), Local::now(), &agent.limit_patterns)
        });
        if let Some(Limit::Credit { line }) = found {
            SharedLimits::new(&self.home).set(
                &agent.name,
                AgentLimit {
                    until: Local::now() + chrono::Duration::hours(super::NO_CREDIT_HOURS),
                    reason: line,
                },
            )?;
        }
        Ok(())
    }

    pub fn new(home: Home, dir: JobDir, job: Job, config: Config) -> Self {
        Self {
            notifier: Notifier::from_config(&config, job.project()),
            home,
            dir,
            job,
            config,
            cancel: AtomicBool::new(false),
            log: Mutex::new(()),
            notes: Mutex::new(()),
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
        if let Err(error) = self.notify_channels(&note) {
            self.log(&format!("note pictures: {error:#}"));
        }
        if let Err(error) = self.notify_by_command(&note) {
            self.log(&format!("note not sent: {error:#}"));
        }
    }

    /// Sends to the webhooks, ntfy and the bot, with the pictures that are due for a bot.
    fn notify_channels(&self, note: &Note) -> Result<()> {
        let takes = self.notifier.takes_pictures();
        // One at a time: two notes must not take the same pictures.
        let _guard = takes.then(|| self.notes.lock());
        let sent = self.dir.root().join("bot-pictures-sent.json");
        let folder = self.picture_dir().filter(|_| takes);
        let due = notify_command::Due::find(&self.config.notify, folder.as_deref(), &sent);
        // A broken record of pictures must not keep the note back.
        let pictures = due.as_ref().map_or(&[][..], |due| &due.chosen);
        let mut bot_failed = false;
        for (channel, result) in self.notifier.send_with(note, pictures) {
            if let Err(error) = result {
                bot_failed |= matches!(channel, Channel::TeamsBot);
                self.log(&format!("{} note not sent: {error}", channel.name()));
            }
        }
        let due = due?;
        // What did not go is offered again.
        if !bot_failed {
            due.record(&sent)?;
        }
        Ok(())
    }

    /// Where sessions put proof pictures. `None` when nothing takes them.
    pub fn picture_dir(&self) -> Option<PathBuf> {
        let notify = &self.config.notify;
        if notify.command.is_none() && !self.notifier.takes_pictures() {
            return None;
        }
        Some(match &notify.picture_dir {
            Some(folder) => self.job.project().join(folder),
            None => self.job.temp.join("pictures"),
        })
    }

    fn notify_by_command(&self, note: &Note) -> Result<()> {
        // One at a time: two sessions can end at the same moment.
        let _guard = self.notes.lock();
        let scratch = self.job.temp.join("notify");
        fs::create_dir_all(&scratch)?;
        let pictures = self.picture_dir();
        notify_command::send(
            &notify_command::Call {
                config: &self.config.notify,
                folder: self.job.project(),
                scratch: &scratch,
                pictures: pictures.as_deref(),
                sent: &self.dir.root().join("pictures-sent.json"),
                who: self.notifier.who(),
            },
            note,
        )?;
        Ok(())
    }

    /// A pop-up on this computer, for what needs the user. Not a note: it goes to no channel.
    pub fn alert(&self, title: &str, body: &str) {
        if crate::desktop::enabled(self.config.notify.desktop) {
            crate::desktop::show(&format!("{}: {title}", self.job.title), body);
        }
    }

    pub fn notify_blocked(&self, task: &Task) {
        self.alert(
            &format!("task {} is blocked", task.id),
            &format!("{}. {}", task.title, task.result),
        );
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
        self.run_shell_with(name, line, place, task, &[])
    }

    fn run_shell_with(
        &self,
        name: &str,
        line: &str,
        place: &Place,
        task: Option<&str>,
        extra: &[(String, OsString)],
    ) -> Result<(End, String)> {
        let id = task.unwrap_or("job");
        let base = format!("{name}-{id}-{:04}", place.number);
        let output = self.dir.logs_dir().join(format!("{base}.out"));
        let errors = self.dir.logs_dir().join(format!("{base}.err"));
        let mut environment = self.environment(task, &place.lane, place.number)?;
        environment.extend(extra.iter().cloned());
        let running = process::spawn(
            self.guarded(process::shell_command(line)),
            &place.folder,
            &environment,
            Output::File(&output),
            &errors,
        )?;
        let limit = Duration::from_secs(self.job.limits.verify_minutes.saturating_mul(60));
        let end = running.wait(limit, self.poll(), || self.stop_requested())?;
        let text = format!("{}\n{}", limit::tail(&output), limit::tail(&errors));
        self.log(&format!("{name} ({id}): {}", end.describe()));
        Ok((end, last_chars(text.trim(), FAILURE_TAIL_CHARS)))
    }

    pub fn at<'a>(&'a self, place: &'a Place) -> At<'a> {
        At {
            folder: &place.folder,
            scratch: &self.job.temp,
        }
    }

    /// Blocks a task for the user.
    pub fn block(&self, id: &str, why: &str, event: &str) -> Result<()> {
        self.dir.queue().update(id, |t| {
            t.status = Status::Blocked;
            t.result = why.to_string();
            Ok(())
        })?;
        self.log(&format!("task {id} blocked: {why}"));
        self.notify(
            Level::Error,
            &format!("task {id}: {event}"),
            vec![why.to_string()],
        );
        self.alert(&format!("task {id} is blocked"), why);
        Ok(())
    }

    /// What follows from a delivery, after the session or on a later try.
    pub fn settle(
        &self,
        task: &Task,
        place: &Place,
        result: deliver::Outcome,
        outcome: &mut Outcome,
    ) -> Result<()> {
        use deliver::Outcome as Delivery;
        let waiting = match result {
            Delivery::Done => {
                let now = self.dir.queue().get(&task.id)?;
                if self.accept(&now, place, outcome)? {
                    outcome.done = 1;
                }
                return Ok(());
            }
            Delivery::Waiting(why) => why,
            Delivery::Behind { first, .. } => format!("{first} is delivered first"),
            Delivery::Failed(why) => {
                if self.count_failure(&task.id, &why)? {
                    outcome.blocked = 1;
                }
                return Ok(());
            }
            Delivery::Blocked(why) => {
                self.block(&task.id, &why, "its delivery needs you")?;
                outcome.blocked = 1;
                return Ok(());
            }
        };
        self.wait_for_delivery(
            task,
            &waiting,
            "Its files stay in its changelist. The worker tries again.",
            outcome,
        )
    }

    /// The task is finished and waits to be delivered: no failure, and no attempt counted.
    fn wait_for_delivery(
        &self,
        task: &Task,
        waiting: &str,
        kept: &str,
        outcome: &mut Outcome,
    ) -> Result<()> {
        outcome.deferred = true;
        // One note when the wait begins, not one for each try.
        if task.status != Status::Delivering {
            self.dir.queue().update(&task.id, |t| {
                t.status = Status::Delivering;
                Ok(())
            })?;
            self.log(&format!(
                "task {} waits to be delivered: {waiting}",
                task.id
            ));
            self.notify(
                Level::Warning,
                &format!("task {} is not delivered yet", task.id),
                vec![task.title.clone(), waiting.to_string(), kept.to_string()],
            );
        }
        Ok(())
    }

    /// How long a session of a phase may take.
    pub fn minutes(&self, phase: Phase) -> u64 {
        let roles = &self.job.roles;
        let role = match phase {
            Phase::Plan => &roles.plan,
            Phase::Work => &roles.work,
            Phase::Review => &roles.review,
        };
        role.session_minutes
            .or(roles.default.session_minutes)
            .unwrap_or(self.job.limits.session_minutes)
    }

    /// The rules of a session: those of every phase, then those of its own, from the policy and the job.
    /// Rule files are read now.
    pub fn rules(&self, phase: Phase) -> Result<prompt::Rules> {
        let policy = &self.config.policy;
        let of = |phases: &'_ PhaseRules| match phase {
            Phase::Plan => phases.plan.clone(),
            Phase::Work => phases.work.clone(),
            Phase::Review => phases.review.clone(),
        };
        let all = policy
            .rules
            .iter()
            .cloned()
            .chain(of(&policy.phase_rules))
            .chain(self.job.rules.iter().cloned())
            .chain(of(&self.job.phase_rules));
        let mut rules = prompt::Rules::default();
        for rule in all {
            match rule {
                Rule::Text(text) => rules.lines.push(text),
                Rule::File(RuleFile { file }) => {
                    let path = self.job.project().join(&file);
                    let content = fs::read_to_string(&path)
                        .with_context(|| format!("cannot read the rule file {}", path.display()))?;
                    rules.files.push((file, content));
                }
            }
        }
        Ok(rules)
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
            "task {id} failed (attempt {} of {max}){}: {}",
            task.attempts,
            if blocked { ", blocked" } else { "" },
            last_chars(reason.trim(), 400).replace('\n', " | ")
        ));
        if blocked {
            self.notify_blocked(&task);
        }
        Ok(blocked)
    }

    /// Puts the committed task on trunk: brings it up to date, checks it again when trunk moved, pushes. A
    /// push that lost a race starts again. `Err` is what the next session must fix.
    fn deliver_to_trunk(&self, task: &Task, place: &Place, link: &board::Link) -> Result<Trunk> {
        Ok(match self.try_trunk(task, place, link)? {
            // No session can mend a remote that does not answer: that is no failure of the task.
            Trunk::Failed(why)
                if !git::succeeds(&place.folder, &["ls-remote", "-q", &link.remote]) =>
            {
                Trunk::Unreachable(why)
            }
            other => other,
        })
    }

    fn try_trunk(&self, task: &Task, place: &Place, link: &board::Link) -> Result<Trunk> {
        const TRIES: u32 = 5;
        let mut refused = false;
        for _ in 0..TRIES {
            let changed = {
                let _guard = self.git.lock();
                match board::integrate(&place.folder, link) {
                    Ok(Ok(changed)) => changed,
                    Ok(Err(conflict)) => return Ok(Trunk::Failed(conflict)),
                    // The fetch: asking afterwards whether the remote answers would blame the task
                    // when it has just come back.
                    Err(error) => {
                        return Ok(Trunk::Unreachable(format!(
                            "Delivery to trunk failed: {error:#}"
                        )));
                    }
                }
            };
            if changed && let Some(verify) = &task.verify {
                let (end, output) = self.run_shell("verify", verify, place, Some(&task.id))?;
                if end == End::Interrupted {
                    return Ok(Trunk::Failed("interrupted".into()));
                }
                if !end.succeeded() {
                    return Ok(Trunk::Failed(format!(
                        "Trunk moved, and the verify command `{verify}` fails on the task together with it ({}). Output:
{output}",
                        end.describe()
                    )));
                }
            }
            let pushed = {
                let _guard = self.git.lock();
                board::push(&place.folder, link)
            };
            match pushed {
                Ok(board::Pushed::Sha(sha)) => {
                    return Ok(Trunk::Delivered(sha.chars().take(10).collect()));
                }
                Ok(board::Pushed::Raced) => continue,
                // Once more, with a fresh fetch: a remote that had gone away refuses too.
                Ok(board::Pushed::Refused(_)) if !refused => refused = true,
                Ok(board::Pushed::Refused(text)) => {
                    return Ok(Trunk::Failed(format!(
                        "The push to trunk was refused: {text}"
                    )));
                }
                Err(error) => {
                    return Ok(Trunk::Failed(format!(
                        "The push to trunk failed: {error:#}"
                    )));
                }
            }
        }
        Ok(Trunk::Failed(
            "Trunk moved on every try; the push will be tried again.".into(),
        ))
    }

    /// Why this computer may not deliver the task: the team board gave it to someone else meanwhile.
    /// A board that cannot be read says nothing.
    fn taken_back(&self, task: &Task) -> Result<Option<String>> {
        let gone = "The board no longer gives this task to you: it is not delivered.";
        if !task.team.is_empty() {
            let holds = crate::team::still_holds(&self.home, &task.team);
            return Ok((!holds).then(|| gone.to_string()));
        }
        let Some(link) = &self.job.board else {
            return Ok(None);
        };
        if link.who.is_empty() {
            return Ok(None);
        }
        let read = board::Hub::open(&self.home, self.job.project(), &link.remote, &link.who)
            .and_then(|hub| hub.read());
        Ok(read
            .ok()
            .filter(|read| !board::still_holds(read, &task.id, &link.who))
            .map(|_| gone.to_string()))
    }

    /// What follows a task that passed its checks: the commit in a job worktree, then the hook.
    /// Returns false when the commit failed, which counts as a failed attempt.
    fn accept(&self, task: &Task, place: &Place, outcome: &mut Outcome) -> Result<bool> {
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
        self.finish_accepted(task, place, outcome)
    }

    /// Tries again to put a committed task on trunk, after the remote did not answer.
    pub fn retry_trunk(&self, task: &Task, place: &Place, outcome: &mut Outcome) -> Result<()> {
        if let Some(why) = self.taken_back(task)? {
            self.log(&format!("task {}: {why}", task.id));
            outcome.blocked = 1;
            return self.dir.queue().update(&task.id, |t| {
                t.status = Status::Blocked;
                t.result = why.clone();
                Ok(())
            });
        }
        if self.finish_accepted(task, place, outcome)? {
            outcome.done = 1;
        }
        Ok(())
    }

    /// The part of `accept` after the commit: trunk, then done. Returns false when the task is not done.
    fn finish_accepted(&self, task: &Task, place: &Place, outcome: &mut Outcome) -> Result<bool> {
        let mut commit = String::new();
        if let Some(link) = &self.job.board {
            match self.deliver_to_trunk(task, place, link)? {
                Trunk::Delivered(sha) => commit = sha,
                _ if self.stop_requested() => return Ok(false),
                Trunk::Unreachable(why) => {
                    let kept = "The task is committed here. The worker tries again.";
                    self.wait_for_delivery(task, &why, kept, outcome)?;
                    return Ok(false);
                }
                Trunk::Failed(why) => {
                    self.count_failure(&task.id, &why)?;
                    return Ok(false);
                }
            }
        }
        self.dir.queue().update(&task.id, |t| {
            t.status = Status::Done;
            if !commit.is_empty() {
                t.result = format!("{} (on trunk: {commit})", t.result.trim());
            }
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

/// What a try to put a task on trunk came to.
enum Trunk {
    Delivered(String),
    /// The next session of the task must mend this.
    Failed(String),
    /// The remote does not answer.
    Unreachable(String),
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

/// Why no session can run now. It is tried again later.
pub struct Held {
    pub title: &'static str,
    pub detail: String,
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
    /// What a session needs is not there, so no agent started.
    pub held: Option<Held>,
    /// An agent session got past everything that can hold one.
    pub hooks_passed: bool,
    /// The task waits for a delivery: no failure, and no standstill either.
    pub deferred: bool,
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
    let place = &spec.place;
    let queue = shared.dir.queue();
    let perforce_task = match shared.job.perforce {
        Delivery::Off => None,
        _ => match deliver::prepare(shared, place, task) {
            Ok(prepared) => Some(prepared),
            Err(error) => {
                hold_for_perforce(shared, spec, outcome, &error)?;
                return Ok(());
            }
        },
    };
    let baselines = if shared.config.policy.guards() {
        Some(Baselines::take(shared, place, Some(&task.id))?)
    } else {
        None
    };
    let mut extra = Vec::new();
    if let Some(prepared) = &perforce_task {
        // So that the command can use `autopilot p4`.
        extra = hook::Session {
            folder: &place.folder,
            change: Some(prepared.change),
            since: u64::try_from(Local::now().timestamp())?,
            journal: Some(&prepared.journal),
            heartbeat: &shared.dir.logs_dir().join("command.p4-hooks"),
            offline_allowed: deliver::offline_allowed(shared),
        }
        .environment();
    }
    shared.log(&format!("command task {}: {command}", task.id));
    let began = Instant::now();
    let (end, output) =
        shared.run_shell_with("command", &command, place, Some(&task.id), &extra)?;
    queue.update(&task.id, |t| {
        t.seconds += began.elapsed().as_secs();
        Ok(())
    })?;
    outcome.reported = true;
    outcome.succeeded = true;
    let missed = match &perforce_task {
        Some(prepared) => match deliver::after_session(shared, place, &task.id, prepared.since) {
            Ok(left) => left.missed,
            Err(error) => Some(format!(
                "What the command changed could not be checked: {error:#}"
            )),
        },
        None => None,
    };
    if end == End::Interrupted {
        outcome.interrupted = true;
        return Ok(());
    }
    let problem = if !end.succeeded() {
        Some(format!(
            "The command `{command}` failed ({}). Output:\n{output}",
            end.describe()
        ))
    } else if missed.is_some() {
        missed.clone()
    } else {
        protected(shared, place, Some(&task.id), baselines.as_ref())?
    };
    let Some(reason) = problem else {
        let holds = match &perforce_task {
            Some(prepared) if !is_offline(shared, &task.id)? => {
                !submit::holds(shared.at(place), prepared.change)?.is_empty()
            }
            _ => false,
        };
        queue.update(&task.id, |t| {
            t.changelist = perforce_task.as_ref().filter(|_| holds).map(|p| p.change);
            Ok(())
        })?;
        queue.finish(&task.id, Status::Reported, &output)?;
        let now = queue.get(&task.id)?;
        let judged = Judged {
            task: &now,
            place,
            perforce_task: perforce_task.as_ref(),
            baselines: baselines.as_ref(),
            reviewer: spec.reviewer.as_ref(),
        };
        return verify_done(shared, &judged, outcome);
    };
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
    if shared.count_failure(&task.id, &reason)? {
        outcome.blocked = 1;
    }
    Ok(())
}

/// Perforce is not ready for a session: nothing was tried, and the worker tries again later.
fn hold_for_perforce(
    shared: &Shared,
    spec: &Spec,
    outcome: &mut Outcome,
    error: &anyhow::Error,
) -> Result<()> {
    if let Some(task) = spec.task.as_ref().filter(|_| spec.was_open) {
        shared.dir.queue().update(&task.id, |t| {
            t.status = Status::Open;
            Ok(())
        })?;
    }
    outcome.hooks_passed = false;
    outcome.held = Some(Held {
        title: "Perforce is not ready",
        detail: format!("{error:#}"),
    });
    Ok(())
}

/// Why a session cannot be accepted because of protected files. Sends the warning.
fn protected(
    shared: &Shared,
    place: &Place,
    task: Option<&str>,
    baselines: Option<&Baselines>,
) -> Result<Option<String>> {
    let Some(baselines) = baselines else {
        return Ok(None);
    };
    let touched = baselines.protected_changes(shared, place, task)?;
    if touched.is_empty() {
        return Ok(None);
    }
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
    Ok(Some(why))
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

    // A board job starts each task from the newest trunk. Offline, the task starts from what is there.
    if let Some(link) = &shared.job.board
        && spec.phase == Phase::Work
        && let Err(error) = board::refresh(&place.folder, link)
    {
        shared.log(&format!("could not update from trunk: {error:#}"));
    }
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
            outcome.held = Some(Held {
                title: "the before_session hook failed",
                detail: format!("{}\n{output}", end.describe()),
            });
            return Ok(());
        }
    }
    // A session without its rules must not run.
    let rules = match shared.rules(spec.phase) {
        Ok(rules) => rules,
        Err(error) => {
            if let Some(task) = task.filter(|_| spec.was_open) {
                queue.update(&task.id, |t| {
                    t.status = Status::Open;
                    Ok(())
                })?;
            }
            outcome.held = Some(Held {
                title: "a rule file is missing",
                detail: format!("{error:#}"),
            });
            return Ok(());
        }
    };
    outcome.hooks_passed = true;

    let logs = shared.dir.logs_dir();
    let file = |extension: &str| logs.join(format!("session-{number:04}.{extension}"));
    let leads = spec.phase != Phase::Work && shared.job.orchestrator(&shared.config).is_some();
    let prompt_file = file("md");
    let status_file = file("status.md");
    let before = queue.tasks()?;
    let p4_baseline = file("p4-opened.txt");
    let mut perforce_task = None;
    if let Some(task) = task.filter(|t| {
        shared.job.perforce != Delivery::Off && spec.phase == Phase::Work && t.kind == Kind::Work
    }) {
        match deliver::prepare(shared, place, task) {
            Ok(prepared) => {
                fs::write(&p4_baseline, prepared.opened_before.join("\n") + "\n")?;
                shared.log(&match prepared.offline {
                    true => format!(
                        "task {}: its changelist is made when Perforce is back",
                        task.id
                    ),
                    false => format!(
                        "task {}: its Perforce changelist is {}",
                        task.id, prepared.change
                    ),
                });
                perforce_task = Some(prepared);
            }
            Err(error) => return hold_for_perforce(shared, spec, outcome, &error),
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
            p4_changelist: perforce_task.as_ref().map(|p| p.change),
            p4_offline: perforce_task.as_ref().is_some_and(|p| p.offline),
            p4_description: &task_id
                .map(|id| deliver::description_file(shared, id))
                .unwrap_or_default(),
            policy: &shared.config.policy,
            rules: &rules,
            pictures: shared.picture_dir().as_deref(),
            minutes: shared.minutes(spec.phase),
            orchestrator: leads,
            ask: &links::open_to_requests(&shared.home, shared.job.project()),
        }),
    )?;
    if spec.phase == Phase::Review {
        remove_if_present(&shared.dir.completion_file())?;
    }
    // A request of an earlier session that the worker never saw does not count now.
    if let Some(task) = task {
        links::drop_requests(&shared.dir, &task.id);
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
    environment.extend(chosen.environment.iter().cloned());
    if task.is_some_and(|t| t.kind == Kind::Decide) {
        // Lets it open blocked tasks again, with its decision.
        environment.push((ORCHESTRATOR_VARIABLE.into(), store::DECIDER_VALUE.into()));
    } else if leads {
        // Lets it change the tasks that wait.
        environment.push((ORCHESTRATOR_VARIABLE.into(), "1".into()));
    }
    let hooks = PerforceHooks::set_up(
        shared,
        chosen,
        &place.folder,
        perforce_task.as_ref(),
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
    let time_limit = Duration::from_secs(shared.minutes(spec.phase).saturating_mul(60));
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

    // After every session, however it ended: what it changed and did not open is noted now, so that it
    // can never pass for the user's.
    let mut missed = None;
    if let (Some(prepared), Some(task)) = (&perforce_task, task) {
        match deliver::after_session(shared, place, &task.id, prepared.since) {
            Ok(left) => missed = left.missed,
            Err(error) => {
                // Without the check nothing is delivered. The next session of the task looks again.
                if queue.get(&task.id)?.status == Status::Reported {
                    reopen_unchecked(shared, task)?;
                }
                outcome.held = Some(Held {
                    title: "Perforce is not ready",
                    detail: format!(
                        "the changes of task {} could not be checked: {error:#}",
                        task.id
                    ),
                });
                return Ok(());
            }
        }
    }

    // Before anything is accepted: did the session touch what only a person changes?
    if let Some(why) = protected(shared, place, task_id, baselines.as_ref())? {
        match task {
            Some(task) => {
                outcome.reported = true;
                if shared.count_failure(&task.id, &why)? {
                    outcome.blocked = 1;
                }
            }
            None => outcome.fatal = Some(why),
        }
        return Ok(());
    }

    // The session asked another queue for work: the task waits for it, whatever else it said.
    if let Some(task) = task {
        match links::fulfil(&shared.home, &shared.dir, &task.id) {
            Ok(false) => {}
            Ok(true) => {
                shared.log(&format!("task {} waits for work of another queue", task.id));
                outcome.reported = true;
                outcome.deferred = true;
                return Ok(());
            }
            Err(error) => {
                outcome.reported = true;
                let why = format!("The request to another queue failed: {error:#}");
                if shared.count_failure(&task.id, &why)? {
                    outcome.blocked = 1;
                }
                return Ok(());
            }
        }
    }

    if let Some(task) = task {
        let status = queue.get(&task.id)?.status;
        // A task that needs a file of a delivery that waits, waits with it.
        if matches!(status, Status::Active | Status::Blocked)
            && perforce_task.is_some()
            && let Some(first) = deliver::holder_of_refused(shared, &task.id)?
        {
            queue.update(&task.id, |t| {
                t.status = Status::Open;
                t.result.clear();
                t.waits_for = vec![first.clone()];
                t.handoff = missed.clone().unwrap_or_default();
                Ok(())
            })?;
            shared.log(&format!(
                "task {} waits: it needs a file of {first}, which waits to be delivered",
                task.id
            ));
            outcome.reported = true;
            outcome.deferred = true;
            return Ok(());
        }
        if let Some(why) = &missed {
            if status == Status::Reported {
                outcome.reported = true;
                shared.notify(
                    Level::Warning,
                    &format!("task {}: files changed without being opened", task.id),
                    vec![why.clone()],
                );
                if shared.count_failure(&task.id, why)? {
                    outcome.blocked = 1;
                }
                return Ok(());
            }
            queue.update(&task.id, |t| {
                t.handoff = why.clone();
                Ok(())
            })?;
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
                        reviewer: Some(spec.reviewer.as_ref().unwrap_or(chosen)),
                    };
                    verify_done(shared, &judged, outcome)?
                }
                Status::Blocked => {
                    outcome.blocked = 1;
                    shared.notify_blocked(&now);
                }
                Status::Open | Status::Active | Status::Delivering | Status::Cancelled => {}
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
        && task_id.is_some_and(|id| {
            queue
                .get(id)
                .is_ok_and(|t| !matches!(t.status, Status::Delivering | Status::Done))
        })
        && prepared.change != 0
        && perforce::delete_if_empty(&place.folder, &shared.job.temp, prepared.change)
    {
        shared.log(&format!("removed the empty changelist {}", prepared.change));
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

/// Does what a session reported about Perforce hold? Returns false when the task is not accepted; the
/// failure is then recorded.
fn check_report(
    shared: &Shared,
    task: &Task,
    place: &Place,
    prepared: &Prepared,
    outcome: &mut Outcome,
) -> Result<bool> {
    // Without a changelist there is nothing to compare yet.
    if is_offline(shared, &task.id)? {
        return Ok(true);
    }
    let held = submit::holds(shared.at(place), prepared.change)?;
    let others = perforce::others_files(&prepared.opened_before, prepared.change);
    let foreign: Vec<&str> = held
        .iter()
        .map(|file| file.depot.as_str())
        .filter(|file| others.contains(file))
        .collect();
    if !foreign.is_empty() {
        // Another session cannot repair this, and must not try: the user decides.
        let why = format!(
            "Changelist {} holds files that were open before the session, so they are someone else's work: {}. Check it before anything else happens.",
            prepared.change,
            foreign.join(", ")
        );
        shared.block(&task.id, &why, "wrong files in a changelist")?;
        outcome.blocked = 1;
        return Ok(false);
    }
    let problem = match task.changelist {
        Some(number) if number != prepared.change => Some(format!(
            "Changelist {number} is not this task's: report changelist {}.",
            prepared.change
        )),
        None if !held.is_empty() => Some(format!(
            "The report says no changes, but changelist {} holds files.",
            prepared.change
        )),
        _ => None,
    };
    let Some(problem) = problem else {
        return Ok(true);
    };
    if shared.count_failure(&task.id, &problem)? {
        outcome.blocked = 1;
    }
    Ok(false)
}

/// True while the files of the task wait for Perforce.
fn is_offline(shared: &Shared, task: &str) -> Result<bool> {
    let journal = crate::perforce::check::Journal::load(&deliver::journal_file(shared, task))?;
    Ok(journal.offline.is_some())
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
        task: Option<&Prepared>,
        settings: &Path,
        heartbeat: &Path,
    ) -> Result<Option<Self>> {
        if shared.job.perforce == Delivery::Off {
            return Ok(None);
        }
        remove_if_present(heartbeat)?;
        let environment = hook::Session {
            folder,
            change: task.map(|t| t.change),
            since: u64::try_from(Local::now().timestamp())?,
            journal: task.map(|t| t.journal.as_path()),
            heartbeat,
            offline_allowed: deliver::offline_allowed(shared),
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

struct Judged<'a> {
    task: &'a Task,
    place: &'a Place,
    perforce_task: Option<&'a Prepared>,
    baselines: Option<&'a Baselines>,
    /// The reviewer when the policy names none: the agent of the review phase, else the worker's.
    reviewer: Option<&'a Chosen>,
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
    if let Some(why) = shared.taken_back(task)? {
        shared.log(&format!("task {}: {why}", task.id));
        outcome.blocked = 1;
        return shared.dir.queue().update(&task.id, |t| {
            t.status = Status::Blocked;
            t.result = why.clone();
            Ok(())
        });
    }
    if let Some(prepared) = perforce_task
        && !check_report(shared, task, place, prepared, outcome)?
    {
        return Ok(());
    }
    if !review_and_deliver(shared, judged, outcome)? {
        return Ok(());
    }
    if perforce_task.is_some() {
        let result = deliver::deliver(shared, place, task)?;
        return shared.settle(task, place, result, outcome);
    }
    if shared.accept(task, place, outcome)? {
        outcome.done = 1;
    }
    Ok(())
}

/// What the safeguards judge. In a Perforce job that is the task's changelist; elsewhere git tells which
/// files changed since the task's first session, and since this one began.
enum Baselines {
    Git {
        task: guard::Snapshot,
        task_file: PathBuf,
        session: guard::Snapshot,
    },
    /// What was not open before the session. Only the review needs it: it has no changelist.
    Perforce(Option<crate::perforce::check::Changes>),
}

impl Baselines {
    fn take(shared: &Shared, place: &Place, task: Option<&str>) -> Result<Self> {
        if shared.job.perforce != Delivery::Off {
            let before = match task {
                Some(_) => None,
                // Without the server a review has nothing to compare with.
                None => match deliver::unopened(shared, place) {
                    Ok(changes) => Some(changes),
                    Err(error) if deliver::offline_allowed(shared) => {
                        shared.log(&format!("unopened changes are not looked for: {error:#}"));
                        None
                    }
                    Err(error) => return Err(error),
                },
            };
            return Ok(Self::Perforce(before));
        }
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
        Ok(Self::Git {
            task: first,
            task_file,
            session,
        })
    }

    /// The files that the task changed, from the project folder (git: from the repository root).
    fn changes(&self, shared: &Shared, place: &Place, id: &str) -> Result<Vec<String>> {
        match self {
            Self::Git { task, .. } => {
                let _guard = shared.git.lock();
                let now = guard::snapshot(&place.folder)?;
                guard::changed(&place.folder, task, &now)
            }
            Self::Perforce(_) => Ok(deliver::changed_files(shared, place, id)?),
        }
    }

    /// A mark of the content of the task's files: it changes when any of them does.
    fn fingerprint(
        &self,
        shared: &Shared,
        place: &Place,
        id: &str,
        files: &[String],
    ) -> Result<String> {
        match self {
            Self::Git { .. } => guard::fingerprint(&place.folder, files),
            Self::Perforce(_) => deliver::fingerprint(shared, place, id),
        }
    }

    /// Protected files that this session changed, or that the task still holds changed.
    fn protected_changes(
        &self,
        shared: &Shared,
        place: &Place,
        id: Option<&str>,
    ) -> Result<Vec<String>> {
        let globs = &shared.config.policy.protected;
        if globs.is_empty() {
            return Ok(Vec::new());
        }
        let mut touched = match self {
            Self::Git { task, session, .. } => {
                let _guard = shared.git.lock();
                let now = guard::snapshot(&place.folder)?;
                let of_task = guard::changed(&place.folder, task, &now)?;
                let of_session = guard::changed(&place.folder, session, &now)?;
                // A file that the session put back as the task found it is no longer a change of the
                // task.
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
                touched
            }
            Self::Perforce(before) => {
                let files = match (id, before) {
                    (Some(id), _) => deliver::touched_files(shared, place, id)?,
                    (None, Some(before)) => deliver::newly_unopened(shared, place, before)?,
                    (None, None) => Vec::new(),
                };
                guard::matching(&files, globs)
            }
        };
        touched.sort();
        touched.dedup();
        Ok(touched)
    }
}

/// The review gate and the `deliver` hook of the policy. Returns false when the task is not accepted; the
/// failure is then recorded.
fn review_and_deliver(shared: &Shared, judged: &Judged, outcome: &mut Outcome) -> Result<bool> {
    let (task, place) = (judged.task, judged.place);
    let Some(baselines) = judged.baselines else {
        return Ok(true);
    };
    let changed = baselines.changes(shared, place, &task.id)?;
    let reviewed = match &shared.config.policy.review {
        Some(gate) => guard::matching(&changed, &gate.paths),
        None => Vec::new(),
    };
    let before = baselines.fingerprint(shared, place, &task.id, &changed)?;
    if !reviewed.is_empty()
        && let Err(why) = review(shared, judged, baselines, &changed, &reviewed)?
    {
        if shared.stop_requested() {
            reopen_unchecked(shared, task)?;
            outcome.interrupted = true;
        } else if shared.count_failure(&task.id, &why)? {
            outcome.blocked = 1;
        }
        return Ok(false);
    }
    if baselines.fingerprint(shared, place, &task.id, &changed)? != before {
        if shared.count_failure(&task.id, "Files changed while they were reviewed.")? {
            outcome.blocked = 1;
        }
        return Ok(false);
    }
    if let Some(deliver) = &shared.config.policy.hooks.deliver
        && !changed.is_empty()
    {
        let (base, excluded) = match baselines {
            Baselines::Git { task, .. } => (
                task.head.clone(),
                task.dirty
                    .keys()
                    .filter(|file| !changed.contains(file))
                    .cloned()
                    .collect(),
            ),
            Baselines::Perforce(_) => (String::new(), Vec::new()),
        };
        // The list and the report go in files: their text never becomes part of a command line.
        let data = shared.job.temp.join(format!("deliver-{}", task.id));
        store::write_json(
            &data.with_extension("json"),
            &serde_json::json!({
                "job": shared.job.id,
                "task": task.id,
                "title": task.title,
                "result": task.result,
                "base": base,
                "files": changed,
                "excluded": excluded,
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
    if let Baselines::Git { task_file, .. } = baselines {
        let _ = fs::remove_file(task_file);
    }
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
    baselines: &Baselines,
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
    let Some(chosen) = judged.reviewer else {
        return Ok(Err("No agent can review the change now.".into()));
    };
    let logs = shared.dir.logs_dir();
    let file = |extension: &str| {
        logs.join(format!(
            "review-{}-{:04}.{extension}",
            task.id, place.number
        ))
    };
    let diff_file = file("diff");
    let difference = match baselines {
        Baselines::Git { task, .. } => {
            let _guard = shared.git.lock();
            guard::diff(&place.folder, &task.head, changed, &shared.job.temp)?
        }
        Baselines::Perforce(_) => deliver::difference(shared, place, &task.id)?,
    };
    fs::write(&diff_file, difference)?;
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
    // The gate's reviewer follows the rules of reviews too.
    let rules = shared.rules(Phase::Review)?;
    if !rules.lines.is_empty() || !rules.files.is_empty() {
        text.push_str("\n## Rules for reviews\n");
        for rule in &rules.lines {
            text.push_str(&format!("- {rule}\n"));
        }
        for (name, content) in &rules.files {
            text.push_str(&format!("\n### From {name}\n{}\n", content.trim()));
        }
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
    environment.extend(chosen.environment.iter().cloned());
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
    let limit = Duration::from_secs(shared.minutes(Phase::Review).saturating_mul(60));
    let end = running.wait(limit, shared.poll(), || shared.stop_requested())?;
    let _ = reading.recv_timeout(READER_TIMEOUT);
    let Some(answer) = read_optional(&verdict)? else {
        // Without this, an empty API credit would fail one review after another.
        if chosen.agent.name == CLAUDE_API {
            shared.note_empty_credit(&chosen.agent, &[file("log"), file("err")])?;
        }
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
