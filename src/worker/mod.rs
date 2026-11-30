//! The worker loop: one fresh agent session after another until the job is complete, needs the user, or
//! reaches a limit.

pub mod detach;
pub mod limit;
pub mod process;
mod prompt;

use crate::agents::{self, Agent, Placeholders};
use crate::notify::{Level, Note, Notifier};
use crate::store::{
    self, Config, Home, Job, JobDir, JobState, JobStatus, Kind, NewTask, Role, Status, Task,
};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local};
use limit::Limit;
use process::End;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const FAILURE_TAIL_CHARS: usize = 3000;
/// How long an account without credit is left alone when another agent can take over.
const NO_CREDIT_HOURS: i64 = 24 * 365;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    Plan,
    Work,
    Review,
}

impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Work => "work",
            Self::Review => "review",
        }
    }
}

/// Why the loop ended.
struct Finish {
    status: JobStatus,
    message: String,
}

impl Finish {
    fn new(status: JobStatus, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }
}

struct Chosen {
    agent: Agent,
    program: PathBuf,
    model: Option<String>,
}

/// Runs the job in the foreground until it ends. `autopilot start` runs this in a background process.
pub fn run(home: &Home, dir: &JobDir) -> Result<JobStatus> {
    let job = dir.load_job()?;
    let config = Config::load(home)?;
    let Some(_job_lock) = store::try_lock(&dir.worker_lock())? else {
        bail!("a worker already runs job {}", job.id);
    };
    let Some(_directory_lock) = store::try_lock(&home.directory_lock(&job.workdir))? else {
        bail!(
            "another worker already runs in {} (see `autopilot status --all`)",
            job.workdir.display()
        );
    };
    fs::create_dir_all(dir.logs_dir())?;
    fs::create_dir_all(dir.root().join("tmp"))?;
    remove_if_present(&dir.stop_file())?;
    remove_if_present(&dir.pause_file())?;
    store::write_atomic(&dir.pid_file(), &format!("{}\n", std::process::id()))?;

    let mut worker = Worker {
        notifier: Notifier::from_config(&config),
        state: dir.load_state()?,
        home: home.clone(),
        dir: dir.clone(),
        job,
        config,
        started: Instant::now(),
        previous_run_seconds: 0,
        sessions: 0,
        review_rounds: 0,
        no_progress: 0,
        backoff: 0,
        limited: HashMap::new(),
    };
    worker.previous_run_seconds = worker.state.run_seconds;

    let finish = match worker.main_loop() {
        Ok(finish) => finish,
        Err(error) => Finish::new(JobStatus::Failed, format!("worker error: {error:#}")),
    };
    let status = finish.status;
    worker.end(finish)?;
    remove_if_present(&dir.pid_file())?;
    Ok(status)
}

struct Worker {
    home: Home,
    dir: JobDir,
    job: Job,
    config: Config,
    notifier: Notifier,
    state: JobState,
    started: Instant,
    previous_run_seconds: u64,
    // The limits count from this start, so that a job can be started again after it hit one.
    sessions: u32,
    review_rounds: u32,
    no_progress: u32,
    backoff: u64,
    /// Agents at their usage limit, with the time at which they can be used again.
    limited: HashMap<String, DateTime<Local>>,
}

impl Worker {
    fn main_loop(&mut self) -> Result<Finish> {
        if !self.job.workdir.is_dir() {
            bail!(
                "the working directory {} does not exist",
                self.job.workdir.display()
            );
        }
        let open = self.dir.queue().tasks()?;
        let waiting = open
            .iter()
            .filter(|t| matches!(t.status, Status::Open | Status::Active))
            .count();
        self.set_status(JobStatus::Running, "starting")?;
        self.notify(
            Level::Info,
            "started",
            vec![
                format!("{waiting} tasks waiting in {}", self.job.workdir.display()),
                self.job.goal.clone(),
            ],
        );

        loop {
            if let Some(finish) = self.requested_end() {
                return Ok(finish);
            }
            let limits = self.job.limits.clone();
            if self.sessions >= limits.max_sessions {
                return Ok(Finish::new(
                    JobStatus::Failed,
                    format!("reached the limit of {} sessions", limits.max_sessions),
                ));
            }
            if self.started.elapsed().as_secs_f64() >= limits.max_hours * 3600.0 {
                return Ok(Finish::new(
                    JobStatus::Failed,
                    format!("reached the limit of {} hours", limits.max_hours),
                ));
            }

            let queue = self.dir.queue();
            let tasks = queue.tasks()?;
            let has_waiting = tasks
                .iter()
                .any(|t| matches!(t.status, Status::Open | Status::Active));
            let task = if has_waiting {
                queue.take_next()?
            } else {
                None
            };

            if let Some(task) = task.as_ref().filter(|t| t.kind == Kind::Command) {
                self.run_command_task(task)?;
                continue;
            }
            if task.is_none() && self.review_rounds >= limits.max_review_rounds {
                return self.unfinished(&format!(
                    "the goal was not confirmed after {} review rounds",
                    self.review_rounds
                ));
            }

            let phase = match &task {
                None => Phase::Review,
                Some(task) if task.kind == Kind::Plan => Phase::Plan,
                Some(_) => Phase::Work,
            };
            let chosen = match self.choose_agent(phase)? {
                Ok(chosen) => chosen,
                Err(until) => {
                    self.wait_until(until, "every agent is at its usage limit")?;
                    continue;
                }
            };
            if let Some(finish) = self.session(phase, task, chosen)? {
                return Ok(finish);
            }
        }
    }

    /// One agent session and what follows from it. Returns the reason when the job ends.
    fn session(
        &mut self,
        phase: Phase,
        task: Option<Task>,
        chosen: Chosen,
    ) -> Result<Option<Finish>> {
        if let Some(hook) = self.job.hooks.before_session.clone() {
            let (end, output) = self.run_shell("before_session", &hook, task.as_ref())?;
            if end == End::Interrupted {
                return Ok(self.requested_end());
            }
            if !end.succeeded() {
                return Ok(Some(Finish::new(
                    JobStatus::Failed,
                    format!(
                        "the before_session hook failed ({}): {output}",
                        end.describe()
                    ),
                )));
            }
        }

        self.sessions += 1;
        self.state.sessions += 1;
        let number = self.state.sessions;
        let label = match &task {
            Some(task) => format!("{} {}", task.id, task.title),
            None => "final review".to_string(),
        };
        let tasks = self.dir.queue().tasks()?;
        let prompt_file = self.dir.logs_dir().join(format!("session-{number:04}.md"));
        fs::write(
            &prompt_file,
            prompt::build(&prompt::Session {
                job: &self.job,
                dir: &self.dir,
                task: task.as_ref(),
                tasks: &tasks,
                session_minutes: self.job.limits.session_minutes,
                // The worker puts its own folder first on the session's PATH.
                program: "autopilot",
            }),
        )?;
        remove_if_present(&self.dir.completion_file())?;
        store::write_atomic(&self.dir.status_file(), &format!("Now: starting {label}\n"))?;

        let model = chosen.model.as_deref();
        let who = match model {
            Some(model) => format!("{} ({model})", chosen.agent.name),
            None => chosen.agent.name.clone(),
        };
        self.log(&format!(
            "session {number}: {} with {who}: {label}",
            phase.name()
        ));
        self.set_status(JobStatus::Running, &label)?;

        let launch = format!(
            "Read the file {} and follow it exactly.",
            prompt_file.display()
        );
        let arguments = chosen.agent.arguments(
            &Placeholders {
                prompt: &launch,
                job_dir: self.dir.root(),
                workdir: &self.job.workdir,
            },
            model,
        );
        let output = self.dir.logs_dir().join(format!("session-{number:04}.out"));
        let errors = self.dir.logs_dir().join(format!("session-{number:04}.err"));
        let running = process::spawn(
            process::program_command(&chosen.program, &arguments),
            &self.job.workdir,
            &self.environment(task.as_ref())?,
            &output,
            &errors,
        )?;

        let began = Instant::now();
        let time_limit = Duration::from_secs(self.job.limits.session_minutes.saturating_mul(60));
        let poll = self.poll();
        let heartbeat = self.config.notify.heartbeat_minutes.saturating_mul(60);
        let mut last_note = Instant::now();
        let mut pause_logged = false;
        let end = running.wait(time_limit, poll, || {
            if !pause_logged && self.dir.pause_file().exists() {
                pause_logged = true;
                self.log("pause requested: the worker stops after this session");
            }
            if heartbeat > 0 && last_note.elapsed().as_secs() >= heartbeat {
                last_note = Instant::now();
                self.heartbeat(&label);
            }
            self.dir.stop_file().exists()
        })?;
        let seconds = began.elapsed().as_secs();
        self.log(&format!(
            "session {number} ended after {}: {}",
            duration_text(seconds),
            end.describe()
        ));

        // What the session itself reported. Taken before verification, which can open the task again.
        let claimed = match &task {
            Some(task) => self.dir.queue().get(&task.id)?.status != Status::Active,
            None => false,
        };
        let report = self.apply_reports(&tasks, end == End::Interrupted)?;
        self.save_state()?;
        if end == End::Interrupted {
            return Ok(self.requested_end());
        }

        let completion = match phase {
            Phase::Review => read_optional(&self.dir.completion_file())?,
            _ => None,
        };
        let reported = match &task {
            Some(_) => claimed,
            None => completion.is_some() || report.added > 0,
        };

        // A limit or a startup failure is looked for only when the session failed and reported nothing:
        // a good session may write about rate limits as part of its work.
        let failed_fast = seconds < self.config.worker.fast_failure_seconds;
        if !reported && end != End::TimedOut && (!end.succeeded() || failed_fast) {
            let text = format!("{}\n{}", limit::tail(&output), limit::tail(&errors));
            if let Some(found) = limit::detect(&text, Local::now()) {
                // A refused session did not try the task, so it counts against no limit.
                self.sessions -= 1;
                return self.agent_limited(&chosen.agent.name, found);
            }
        }

        if phase == Phase::Review {
            self.review_rounds += 1;
            self.state.review_rounds += 1;
        }

        let mut blocked = report.blocked;
        if let Some(task) = task.as_ref().filter(|_| !reported) {
            let reason = format!(
                "The session ended without a report ({}). Last output:\n{}",
                end.describe(),
                last_chars(
                    &format!("{}\n{}", limit::tail(&output), limit::tail(&errors)),
                    FAILURE_TAIL_CHARS
                )
            );
            if self.count_failure(&task.id, &reason)? {
                blocked += 1;
            }
        }

        if let Some(summary) = completion {
            if let Some(finish) = self.try_complete(&summary)? {
                return Ok(Some(finish));
            }
        } else if phase == Phase::Review && end.succeeded() && report.added == 0 {
            let stuck = self.blocked_tasks()?;
            if !stuck.is_empty() {
                return Ok(Some(self.unfinished("blocked tasks keep the goal open")?));
            }
        }

        // Progress is a task that is done (and verified) or that now waits for the user.
        if report.done > 0 || blocked > 0 {
            self.no_progress = 0;
        } else {
            self.no_progress += 1;
        }
        self.state.no_progress = self.no_progress;
        self.save_state()?;
        if self.no_progress >= self.job.limits.max_no_progress {
            return Ok(Some(self.unfinished(&format!(
                "{} sessions in a row finished no task",
                self.no_progress
            ))?));
        }

        if !reported && !end.succeeded() && failed_fast {
            let timing = &self.config.worker;
            self.backoff = if self.backoff == 0 {
                timing.backoff_start_seconds
            } else {
                (self.backoff * 2).min(timing.backoff_max_seconds)
            };
            self.log(&format!(
                "the session failed fast: waiting {} (see {})",
                duration_text(self.backoff),
                errors.display()
            ));
            self.sleep(Duration::from_secs(self.backoff));
        } else {
            self.backoff = 0;
        }
        Ok(None)
    }

    /// Checks what the session reported: runs the verify command of each task that is newly done.
    fn apply_reports(&mut self, before: &[Task], interrupted: bool) -> Result<Report> {
        let status_before: HashMap<&str, Status> =
            before.iter().map(|t| (t.id.as_str(), t.status)).collect();
        let after = self.dir.queue().tasks()?;
        let mut report = Report::default();
        for task in &after {
            let old = status_before.get(task.id.as_str()).copied();
            if old.is_none() {
                report.added += 1;
            }
            if old == Some(task.status) {
                continue;
            }
            match task.status {
                Status::Done => {
                    if let Some(verify) = task.verify.clone() {
                        // A check that a stop prevented or cut off says nothing about the work: the task opens
                        // again without a failed attempt, and is never counted as done unverified.
                        let checked = if interrupted {
                            None
                        } else {
                            Some(self.run_shell("verify", &verify, Some(task))?)
                        };
                        let Some((end, output)) =
                            checked.filter(|(end, _)| *end != End::Interrupted)
                        else {
                            self.dir.queue().update(&task.id, |t| {
                                t.status = Status::Active;
                                t.last_failure =
                                    "Reported done, but the worker stopped before verification."
                                        .into();
                                Ok(())
                            })?;
                            continue;
                        };
                        if !end.succeeded() {
                            let reason = format!(
                                "The verify command `{verify}` failed ({}). Output:\n{output}",
                                end.describe()
                            );
                            if self.count_failure(&task.id, &reason)? {
                                report.blocked += 1;
                            }
                            continue;
                        }
                    }
                    report.done += 1;
                    self.log(&format!("task {} done", task.id));
                    self.notify(
                        Level::Good,
                        &format!("task {} done", task.id),
                        vec![task.title.clone(), task.result.clone(), self.progress()?],
                    );
                    self.after_task(task)?;
                }
                Status::Blocked => {
                    report.blocked += 1;
                    self.notify_blocked(task);
                }
                Status::Open | Status::Active => {}
            }
        }
        Ok(report)
    }

    /// Records a failed attempt. Returns true when the task has no attempts left and is now blocked.
    fn count_failure(&mut self, id: &str, reason: &str) -> Result<bool> {
        let max = self.job.limits.max_attempts;
        let task = self.dir.queue().update(id, |task| {
            task.attempts += 1;
            task.last_failure = reason.to_string();
            if task.attempts >= max {
                task.status = Status::Blocked;
                task.result = format!("Failed {} times. Last: {reason}", task.attempts);
            } else {
                // Active: the next session takes it again before new work.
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

    fn run_command_task(&mut self, task: &Task) -> Result<()> {
        let command = task
            .command
            .clone()
            .context("a command task has no command")?;
        self.set_status(JobStatus::Running, &format!("{} {}", task.id, task.title))?;
        self.log(&format!("command task {}: {command}", task.id));
        let (end, output) = self.run_shell("command", &command, Some(task))?;
        if end == End::Interrupted {
            return Ok(());
        }
        if end.succeeded() {
            self.dir.queue().finish(&task.id, Status::Done, &output)?;
            self.no_progress = 0;
            self.notify(
                Level::Good,
                &format!("task {} done", task.id),
                vec![task.title.clone(), self.progress()?],
            );
            return self.after_task(task);
        }
        // An agent takes over, and the command becomes the check of its work.
        self.dir.queue().update(&task.id, |t| {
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
        self.count_failure(&task.id, &reason)?;
        Ok(())
    }

    fn try_complete(&mut self, summary: &str) -> Result<Option<Finish>> {
        let waiting = self
            .dir
            .queue()
            .tasks()?
            .iter()
            .any(|t| matches!(t.status, Status::Open | Status::Active));
        if waiting {
            self.log("the review completed the job but also added tasks: the tasks run first");
            return Ok(None);
        }
        if let Some(verify) = self.job.verify.clone() {
            let (end, output) = self.run_shell("job-verify", &verify, None)?;
            if end == End::Interrupted {
                return Ok(self.requested_end());
            }
            if !end.succeeded() {
                self.log("the job's verify command failed: adding a task to fix it");
                self.dir.queue().add(NewTask {
                    title: "Fix the failing final verification".into(),
                    details: format!("The job's verify command fails. Output:\n{output}"),
                    acceptance: format!("`{verify}` exits with 0."),
                    verify: Some(verify),
                    priority: true,
                    ..Default::default()
                })?;
                return Ok(None);
            }
        }
        Ok(Some(Finish::new(JobStatus::Completed, summary.trim())))
    }

    /// The end of a job that is not complete: it needs the user when tasks are blocked, else it failed.
    fn unfinished(&self, why: &str) -> Result<Finish> {
        let blocked = self.blocked_tasks()?;
        if blocked.is_empty() {
            return Ok(Finish::new(JobStatus::Failed, why));
        }
        let list: Vec<String> = blocked
            .iter()
            .map(|t| format!("{} {}: {}", t.id, t.title, t.result))
            .collect();
        Ok(Finish::new(
            JobStatus::NeedsInput,
            format!("{why}.\n{}", list.join("\n")),
        ))
    }

    fn blocked_tasks(&self) -> Result<Vec<Task>> {
        let mut tasks = self.dir.queue().tasks()?;
        tasks.retain(|t| t.status == Status::Blocked);
        Ok(tasks)
    }

    /// The first usable agent: the one of this phase, then the fallbacks. `Err` holds the earliest time at
    /// which one of them is usable again.
    fn choose_agent(
        &mut self,
        phase: Phase,
    ) -> Result<std::result::Result<Chosen, DateTime<Local>>> {
        let candidates = candidates(&self.job, &self.config, phase);
        let now = Local::now();
        let mut earliest: Option<DateTime<Local>> = None;
        let mut missing = Vec::new();
        for (name, model) in candidates {
            let agent = agents::find(&self.config, &name)?;
            if let Some(until) = self
                .limited
                .get(&name)
                .copied()
                .filter(|until| *until > now)
            {
                earliest = Some(earliest.map_or(until, |e| e.min(until)));
                continue;
            }
            match agent.program() {
                Some(program) => {
                    return Ok(Ok(Chosen {
                        agent,
                        program,
                        model,
                    }));
                }
                None => missing.push(name),
            }
        }
        match earliest {
            Some(until) => Ok(Err(until)),
            None => bail!(
                "agent not found on PATH: {} (run `autopilot doctor`)",
                missing.join(", ")
            ),
        }
    }

    fn agent_limited(&mut self, agent: &str, found: Limit) -> Result<Option<Finish>> {
        let has_other = [Phase::Plan, Phase::Work, Phase::Review]
            .iter()
            .flat_map(|phase| candidates(&self.job, &self.config, *phase))
            .any(|(name, _)| {
                name != agent
                    && self
                        .limited
                        .get(&name)
                        .is_none_or(|until| *until <= Local::now())
            });
        let timing = &self.config.worker;
        let (line, until) = match found {
            Limit::Credit { line } => {
                if !has_other {
                    return Ok(Some(Finish::new(
                        JobStatus::Failed,
                        format!("{agent} has no credit left: {line}"),
                    )));
                }
                (
                    line,
                    Local::now() + chrono::Duration::hours(NO_CREDIT_HOURS),
                )
            }
            Limit::Rate { line, reset } => {
                let wait = chrono::Duration::seconds(timing.limit_cooldown_seconds as i64);
                // A margin after the named time; a minimum wait protects against a time that already passed.
                let until = reset
                    .map(|reset| reset + chrono::Duration::minutes(1))
                    .filter(|until| *until > Local::now())
                    .unwrap_or_else(|| Local::now() + wait);
                let latest =
                    Local::now() + chrono::Duration::hours(timing.limit_max_wait_hours as i64);
                (line, until.min(latest))
            }
        };
        self.limited.insert(agent.to_string(), until);
        self.log(&format!(
            "{agent} is at a limit until {}: {line}",
            stamp(until)
        ));
        self.notify(
            Level::Warning,
            &format!("{agent} reached a usage limit"),
            vec![
                line,
                if has_other {
                    "Another agent of this job takes over.".to_string()
                } else {
                    format!("The worker waits until {}.", stamp(until))
                },
            ],
        );
        self.save_state()?;
        Ok(None)
    }

    fn wait_until(&mut self, until: DateTime<Local>, why: &str) -> Result<()> {
        self.set_status(
            JobStatus::Waiting,
            &format!("{why}; waiting until {}", stamp(until)),
        )?;
        let wait = (until - Local::now()).to_std().unwrap_or_default();
        self.sleep(wait);
        self.set_status(JobStatus::Running, "resuming")
    }

    /// Sleeps, but ends early on a stop or pause request and at the hour limit.
    fn sleep(&self, wait: Duration) {
        let began = Instant::now();
        let max = self.job.limits.max_hours * 3600.0;
        while began.elapsed() < wait
            && self.requested_end().is_none()
            && self.started.elapsed().as_secs_f64() < max
        {
            thread::sleep(self.poll().min(wait.saturating_sub(began.elapsed())));
        }
    }

    fn poll(&self) -> Duration {
        Duration::from_millis(self.config.worker.poll_millis.max(10))
    }

    fn requested_end(&self) -> Option<Finish> {
        if self.dir.stop_file().exists() {
            Some(Finish::new(JobStatus::Stopped, "stopped on request"))
        } else if self.dir.pause_file().exists() {
            Some(Finish::new(
                JobStatus::Paused,
                "paused on request; `autopilot resume` continues",
            ))
        } else {
            None
        }
    }

    fn environment(&self, task: Option<&Task>) -> Result<Vec<(&'static str, OsString)>> {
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
        Ok(vec![
            ("PATH", std::env::join_paths(path)?),
            ("AUTOPILOT_HOME", self.home.root().into()),
            ("AUTOPILOT_JOB", self.job.id.clone().into()),
            ("AUTOPILOT_BIN", executable.into()),
            ("AUTOPILOT_SESSION", "1".into()),
            (
                "AUTOPILOT_TASK",
                task.map(|t| t.id.clone()).unwrap_or_default().into(),
            ),
        ])
    }

    /// Runs a hook, verify or command line. Returns the end of its output.
    fn run_shell(&mut self, name: &str, line: &str, task: Option<&Task>) -> Result<(End, String)> {
        let id = task.map(|t| t.id.as_str()).unwrap_or("job");
        let base = format!("{name}-{id}-{:04}", self.state.sessions);
        let output = self.dir.logs_dir().join(format!("{base}.out"));
        let errors = self.dir.logs_dir().join(format!("{base}.err"));
        let running = process::spawn(
            process::shell_command(line),
            &self.job.workdir,
            &self.environment(task)?,
            &output,
            &errors,
        )?;
        let limit = Duration::from_secs(self.job.limits.verify_minutes.saturating_mul(60));
        let stop = self.dir.stop_file();
        let end = running.wait(limit, self.poll(), || stop.exists())?;
        let text = format!("{}\n{}", limit::tail(&output), limit::tail(&errors));
        self.log(&format!("{name} ({id}): {}", end.describe()));
        Ok((end, last_chars(text.trim(), FAILURE_TAIL_CHARS)))
    }

    fn after_task(&mut self, task: &Task) -> Result<()> {
        let Some(hook) = self.job.hooks.after_task.clone() else {
            return Ok(());
        };
        let (end, output) = self.run_shell("after_task", &hook, Some(task))?;
        if !end.succeeded() && end != End::Interrupted {
            self.notify(
                Level::Warning,
                &format!("the after_task hook failed for {}", task.id),
                vec![end.describe(), output],
            );
        }
        Ok(())
    }

    fn end(&mut self, finish: Finish) -> Result<()> {
        let mut lines = vec![finish.message.clone(), self.progress().unwrap_or_default()];
        if finish.status == JobStatus::Completed
            && let Some(hook) = self.job.hooks.after_job.clone()
        {
            let (end, output) = self.run_shell("after_job", &hook, None)?;
            if !end.succeeded() {
                lines.push(format!(
                    "The after_job hook failed ({}): {output}",
                    end.describe()
                ));
            }
        }
        let level = match finish.status {
            JobStatus::Completed => Level::Good,
            JobStatus::Failed => Level::Error,
            JobStatus::NeedsInput => Level::Warning,
            _ => Level::Info,
        };
        self.state.summary = finish.message.clone();
        self.set_status(finish.status, "")?;
        self.log(&format!("{}: {}", finish.status.label(), finish.message));
        self.notify(level, finish.status.label(), lines);
        Ok(())
    }

    fn progress(&self) -> Result<String> {
        let tasks = self.dir.queue().tasks()?;
        let count = |status| tasks.iter().filter(|t| t.status == status).count();
        Ok(format!(
            "{} of {} tasks done, {} blocked",
            count(Status::Done),
            tasks.len(),
            count(Status::Blocked)
        ))
    }

    fn heartbeat(&self, label: &str) {
        let now = fs::read_to_string(self.dir.status_file())
            .ok()
            .and_then(|text| text.lines().next().map(str::to_string))
            .unwrap_or_default();
        self.notify(
            Level::Info,
            "still working",
            vec![label.to_string(), now, self.progress().unwrap_or_default()],
        );
    }

    fn notify_blocked(&self, task: &Task) {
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

    fn notify(&self, level: Level, event: &str, lines: Vec<String>) {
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

    fn log(&self, message: &str) {
        let line = format!("{} {message}", store::now());
        // A background worker has no console, so a failed write here is not an error.
        let _ = writeln!(std::io::stdout(), "{line}");
        append(&self.dir.worker_log(), &line);
    }

    fn set_status(&mut self, status: JobStatus, current: &str) -> Result<()> {
        self.state.status = status;
        self.state.current = current.to_string();
        self.save_state()
    }

    fn save_state(&mut self) -> Result<()> {
        self.state.run_seconds = self.previous_run_seconds + self.started.elapsed().as_secs();
        self.state.updated = store::now();
        self.dir.save_state(&self.state)
    }
}

#[derive(Default)]
struct Report {
    done: u32,
    blocked: u32,
    added: u32,
}

/// The agents that can run a phase, in order of preference, without repeats.
fn candidates(job: &Job, config: &Config, phase: Phase) -> Vec<(String, Option<String>)> {
    let role: &Role = match phase {
        Phase::Plan => &job.roles.plan,
        Phase::Work => &job.roles.work,
        Phase::Review => &job.roles.review,
    };
    let default = &job.roles.default;
    let base = default
        .agent
        .clone()
        .or_else(|| config.default_agent.clone())
        .unwrap_or_else(|| "claude".to_string());
    let name = role.agent.clone().unwrap_or_else(|| base.clone());
    // The default model belongs to the default agent, so another agent does not get it.
    let model = role
        .model
        .clone()
        .or_else(|| default.model.clone().filter(|_| name == base));
    let mut list = vec![(name, model)];
    for fallback in &job.fallback {
        if let Some(agent) = &fallback.agent {
            list.push((agent.clone(), fallback.model.clone()));
        }
    }
    let mut seen = HashSet::new();
    list.retain(|(name, _)| seen.insert(name.clone()));
    list
}

/// Every agent that the job can use.
pub fn agents_of(job: &Job, config: &Config) -> Vec<String> {
    let mut names: Vec<String> = [Phase::Plan, Phase::Work, Phase::Review]
        .iter()
        .flat_map(|phase| candidates(job, config, *phase))
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names.dedup();
    names
}

fn append(path: &Path, line: &str) {
    let result = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut file| writeln!(file, "{line}"));
    if let Err(error) = result {
        eprintln!("cannot write {}: {error}", path.display());
    }
}

fn remove_if_present(path: &Path) -> Result<()> {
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

fn stamp(time: DateTime<Local>) -> String {
    time.format("%Y-%m-%d %H:%M").to_string()
}

pub fn duration_text(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds} s"),
        60..=3599 => format!("{} min", seconds / 60),
        _ => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
    }
}
