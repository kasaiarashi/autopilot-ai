//! The worker: it schedules fresh agent sessions until the job is complete, needs the user, or reaches a
//! limit. Tasks of one lane run one after another; different lanes run at the same time.

mod deliver;
pub mod detach;
pub mod guard;
mod lanes;
pub mod limit;
pub mod priority;
pub mod process;
mod prompt;
pub mod reconnect;
mod session;
pub mod transcript;

use crate::agents;
use crate::cleanup;
use crate::git;
use crate::links;
use crate::notify::Level;
use crate::perforce;
use crate::store::ReviewGate;
use crate::store::{
    self, AgentLimit, CLAUDE, CLAUDE_API, Config, Home, Job, JobDir, JobState, JobStatus, Kind,
    Link, NewTask, OnLimit, Project, Role, RunningSession, SharedLimits, Status, Task, is_waiting,
    ready,
};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local};
use limit::Limit;
use session::{Chosen, Held, Outcome, Phase, Place, Shared, Spec, remove_if_present, stamp};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

/// How long an account without credit is left alone when another agent can take over.
const NO_CREDIT_HOURS: i64 = 24;
/// The longest wait before Perforce is asked again.
const PERFORCE_RETRY_SECONDS: u64 = 60;
const LOGIN_LOOK: Duration = Duration::from_secs(15 * 60);

/// Why the job ended.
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

/// Something that a session needs is not there: a `before_session` hook fails, or Perforce does not
/// answer. No agent session starts before the next try is due.
struct HookOutage {
    title: &'static str,
    /// The session number of the latest failed try.
    session: u32,
    delay_seconds: u64,
    next_try: Instant,
    next_try_at: DateTime<Local>,
}

/// A delivery that waits is tried again after a growing delay.
#[derive(Default)]
struct DeliveryRetry {
    delay_seconds: u64,
    next_try: Option<Instant>,
    /// The first delivery stands behind a blocked task, so only the user can move it.
    stuck: Option<String>,
}

/// How long a worker that takes over waits for the old one to let go of its locks.
const HANDOFF_WAIT: Duration = Duration::from_secs(60);

const TEMP_SWEEP_EVERY: Duration = Duration::from_secs(3600);

/// How often an idle worker looks whether another queue waits for it.
const LINK_LOOK_EVERY: Duration = Duration::from_secs(2);

/// How much of a hook's output goes into the note. Its end says what went wrong.
const HOOK_NOTE_CHARS: usize = 500;

/// Whether an agent can run a task now.
enum Choice {
    Ready(Box<Chosen>),
    /// Every candidate is at its limit; the earliest becomes usable then.
    Limited(DateTime<Local>),
}

/// Runs the job in the foreground until it ends. `autopilot start` runs this in a background process.
pub fn run(home: &Home, dir: &JobDir) -> Result<JobStatus> {
    let job = dir.load_job()?;
    let project = Project::new(job.project());
    store::require_trust(home, &project)?;
    let config = Config::for_project(home, &project)?;
    // A worker that was started by the one before it, for a newer program, waits until that one lets go.
    let handed_over = dir.handoff_file().exists();
    // Cleanup and a look at whether a worker runs hold a lock for a moment: that is no other worker.
    let patience = if handed_over {
        HANDOFF_WAIT
    } else {
        store::LOCK_PATIENCE
    };
    let lock = |path: &std::path::Path| store::try_lock_for(path, patience);
    let Some(_job_lock) = lock(&dir.worker_lock())? else {
        bail!("a worker already runs job {}", job.id);
    };
    // A linked queue takes turns in its folder with the queues it works with, so another worker there
    // is not in its way.
    let folder = lock(&home.directory_lock(&job.workdir))?;
    if folder.is_none() && !links::is_linked(home, dir)? {
        bail!(
            "another worker already runs in {} (see `autopilot status --all`)",
            job.workdir.display()
        );
    }
    // What the worker before this one had counted of the job's limits. Older ones say nothing.
    let carried: Handoff = store::read_json(&dir.handoff_file())
        .ok()
        .flatten()
        .unwrap_or_default();
    remove_if_present(&dir.handoff_file())?;
    check_patterns(&job, &config)?;
    // The same for a worker that the user runs from inside a worktree. A missing project folder is
    // reported later, by the check of the working directory.
    let _ = std::env::set_current_dir(job.project());
    fs::create_dir_all(dir.logs_dir())?;
    // A job whose state is elsewhere writes nothing in `.autopilot`.
    if dir.root().starts_with(project.data()) {
        project.ensure(home)?;
    }
    fs::create_dir_all(&job.temp)
        .with_context(|| format!("cannot create the temp folder {}", job.temp.display()))?;
    // A request that came while one worker handed the job to the next holds for the next.
    if !handed_over {
        remove_if_present(&dir.stop_file())?;
        remove_if_present(&dir.pause_file())?;
    }
    store::write_atomic(
        &dir.version_file(),
        &format!("{}\n", env!("CARGO_PKG_VERSION")),
    )?;
    store::write_atomic(&dir.pid_file(), &format!("{}\n", std::process::id()))?;

    let mut state = dir.load_state()?;
    state.running.clear();
    reopen_unverified(dir)?;
    let shared = Arc::new(Shared::new(home.clone(), dir.clone(), job, config));
    let (sender, receiver) = mpsc::channel();
    let mut worker = Worker {
        previous_run_seconds: state.run_seconds,
        shared,
        state,
        started: Instant::now(),
        carried_seconds: carried.seconds,
        sessions: carried.sessions,
        review_rounds: carried.review_rounds,
        no_progress: carried.no_progress,
        backoff: HashMap::new(),
        decided: carried.decided,
        restart: None,
        retry_at: HashMap::new(),
        hook_outage: None,
        delivery: DeliveryRetry::default(),
        temp_swept: None,
        unreviewed: false,
        idle_noted: false,
        sender,
        receiver,
        waiting_note: false,
        last_heartbeat: Instant::now(),
        folder,
        woken: HashSet::new(),
        links_looked: None,
        login_looked: None,
    };
    match cleanup::sweep(home, false) {
        Ok(lines) => {
            for line in lines {
                worker.shared.log(&format!("cleanup: {line}"));
            }
        }
        // Old files that cannot be removed must not keep new work from running.
        Err(error) => worker.shared.log(&format!("cleanup failed: {error:#}")),
    }

    // Ends with this function, after the last session.
    let _priority =
        priority::Watcher::start(dir.priority_file(), worker.shared.config.low_priority);
    let finish = match worker.main_loop() {
        Ok(finish) => finish,
        Err(error) => Finish::new(JobStatus::Failed, format!("worker error: {error:#}")),
    };
    // After an error, sessions can still run. They end before the worker does.
    worker.drain();
    if let Some(program) = worker.restart.take() {
        return worker.hand_over(&program);
    }
    let status = finish.status;
    worker.end(finish)?;
    remove_if_present(&dir.pid_file())?;
    Ok(status)
}

/// A worker that was killed can leave a report that it never checked. The task runs again.
fn reopen_unverified(dir: &JobDir) -> Result<()> {
    let queue = dir.queue();
    for task in queue.tasks()? {
        if task.status == Status::Reported {
            queue.update(&task.id, |t| {
                t.status = Status::Active;
                t.last_failure =
                    "Reported done, but the worker stopped before verification.".into();
                Ok(())
            })?;
        }
    }
    Ok(())
}

fn check_patterns(job: &Job, config: &Config) -> Result<()> {
    for name in agents_of(job, &[], config) {
        if let Ok(agent) = agents::find(config, &name) {
            for pattern in &agent.limit_patterns {
                regex::Regex::new(pattern)
                    .with_context(|| format!("a limit pattern of {name} is not valid"))?;
            }
        }
    }
    Ok(())
}

struct Worker {
    shared: Arc<Shared>,
    state: JobState,
    started: Instant,
    previous_run_seconds: u64,
    // The limits count from this start, so that a job can be started again after it hit one. A worker
    // that took over from an older program counts on from where that one was.
    carried_seconds: u64,
    sessions: u32,
    review_rounds: u32,
    no_progress: u32,
    /// The growing delay of a lane whose sessions fail fast.
    backoff: HashMap<String, u64>,
    /// How often another model has decided a blocked task.
    decided: HashMap<String, u32>,
    /// A newer program was installed: the worker hands the job to it.
    restart: Option<std::path::PathBuf>,
    retry_at: HashMap<String, Instant>,
    /// Set while a `before_session` hook fails or Perforce is not ready.
    hook_outage: Option<HookOutage>,
    delivery: DeliveryRetry,
    /// When old temp files were looked for last.
    temp_swept: Option<Instant>,
    /// A standing job: work was finished since its last review.
    unreviewed: bool,
    idle_noted: bool,
    sender: Sender<Outcome>,
    receiver: Receiver<Outcome>,
    waiting_note: bool,
    last_heartbeat: Instant,
    /// The lock of the working directory. A linked queue lets go of it while it has nothing to do there.
    folder: Option<store::Lock>,
    /// The jobs of other queues that this worker started, so that it starts each only once.
    woken: HashSet<String>,
    /// When the worker last looked whether another queue works with this one.
    links_looked: Option<Instant>,
    /// When the Perforce login was last looked at.
    login_looked: Option<Instant>,
}

/// What one worker hands to the next, beside the job's files.
#[derive(Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Handoff {
    seconds: u64,
    sessions: u32,
    review_rounds: u32,
    no_progress: u32,
    decided: HashMap<String, u32>,
}

/// How often a blocked task goes to another model before it is left to the user.
const MAX_DECISIONS: u32 = 2;

impl Worker {
    fn main_loop(&mut self) -> Result<Finish> {
        let shared = self.shared.clone();
        lanes::ensure_base(&shared, self.state.sessions)?;
        if !shared.job.workdir.is_dir() {
            bail!(
                "the working directory {} does not exist",
                shared.job.workdir.display()
            );
        }
        let waiting = shared
            .dir
            .queue()
            .tasks()?
            .iter()
            .filter(|t| is_waiting(t))
            .count();
        self.set_status(JobStatus::Running, "starting")?;
        shared.notify(
            Level::Info,
            "started",
            vec![
                format!(
                    "{waiting} tasks waiting in {}",
                    shared.job.project().display()
                ),
                shared.job.goal.clone(),
            ],
        );

        let mut pause_logged = false;
        loop {
            self.watch_login();
            let paused = shared.dir.pause_file().exists();
            if paused && !pause_logged && !self.state.running.is_empty() {
                pause_logged = true;
                shared.log("pause requested: the worker stops after the running sessions");
            }
            if self.state.running.is_empty()
                && let Some(finish) = self.requested_end()
            {
                return Ok(finish);
            }
            // Between sessions, so that no task is interrupted.
            if self.state.running.is_empty()
                && !paused
                && let Some(program) = crate::cli::update::newer_installed(&shared.home)
            {
                self.restart = Some(program);
                return Ok(Finish::new(self.state.status, "handed over"));
            }
            if !shared.stop_requested() && !paused {
                match self.limit_reached() {
                    None => {
                        if let Some(finish) = self.schedule()? {
                            return Ok(finish);
                        }
                    }
                    Some(reason) if self.state.running.is_empty() => {
                        return Ok(Finish::new(JobStatus::Failed, reason));
                    }
                    Some(_) => {}
                }
            }
            match self.receiver.recv_timeout(shared.poll()) {
                Ok(outcome) => {
                    if let Some(finish) = self.apply(outcome)? {
                        return Ok(finish);
                    }
                }
                Err(_) => self.heartbeat(),
            }
        }
    }

    /// Starts the newer program as the job's worker and ends this one without a word: the job goes on, and
    /// no task is touched, because no session runs.
    fn hand_over(&mut self, program: &std::path::Path) -> Result<JobStatus> {
        let shared = self.shared.clone();
        shared.log(&format!(
            "a newer autopilot is installed: handing the job over to {}",
            program.display()
        ));
        self.save_state()?;
        store::write_json(
            &shared.dir.handoff_file(),
            &Handoff {
                seconds: self.counted_seconds(),
                sessions: self.sessions,
                review_rounds: self.review_rounds,
                no_progress: self.no_progress,
                decided: self.decided.clone(),
            },
        )?;
        // The new worker waits for the locks that this one drops when it returns.
        if let Err(error) = detach::start(program, &["run", &shared.job.id], shared.job.project()) {
            remove_if_present(&shared.dir.handoff_file())?;
            return Err(error).context("cannot start the newer program; the worker ends here");
        }
        remove_if_present(&shared.dir.pid_file())?;
        Ok(self.state.status)
    }

    /// How long this run of the job has gone on, over every handover.
    fn counted_seconds(&self) -> u64 {
        self.carried_seconds + self.started.elapsed().as_secs()
    }

    /// Sends a note a day before the Perforce login ends, while there is still time to renew it.
    fn watch_login(&mut self) {
        let shared = self.shared.clone();
        if shared.job.perforce == crate::store::Delivery::Off
            || self
                .login_looked
                .is_some_and(|at| at.elapsed() < LOGIN_LOOK)
        {
            return;
        }
        self.login_looked = Some(Instant::now());
        let scratch = shared.job.temp.join("p4-login");
        match perforce::login::due_note(&shared.home, &shared.job.workdir, &scratch) {
            Ok(Some(warning)) => {
                shared.log(&warning);
                shared.alert("Perforce login expires soon", &warning);
                shared.notify(Level::Warning, "Perforce login expires soon", vec![warning]);
            }
            Ok(None) => {}
            Err(error) => shared.log(&format!("cannot watch the Perforce login: {error:#}")),
        }
    }

    fn limit_reached(&self) -> Option<String> {
        let limits = &self.shared.job.limits;
        if self.sessions >= limits.max_sessions {
            Some(format!(
                "reached the limit of {} sessions",
                limits.max_sessions
            ))
        } else if self.counted_seconds() as f64 >= limits.max_hours * 3600.0 {
            Some(format!("reached the limit of {} hours", limits.max_hours))
        } else {
            None
        }
    }

    /// Merges finished lanes and starts every session that can start now. Returns the reason when the job
    /// ends.
    fn schedule(&mut self) -> Result<Option<Finish>> {
        let shared = self.shared.clone();
        let busy: Vec<String> = self.state.running.iter().map(|r| r.lane.clone()).collect();
        // The review runs alone.
        if self.state.running.iter().any(|r| r.task.is_empty()) {
            return Ok(None);
        }
        let link_waits = links::refresh(&shared.home, &shared.dir)?;
        self.add_checks()?;
        if self.state.running.is_empty() && !self.take_turn()? {
            return Ok(None);
        }
        // Merging changes the main lane's folder, so no session may work there.
        if !busy.iter().any(String::is_empty)
            && lanes::integrate(&shared, &mut self.state, &busy)? > 0
        {
            self.save_state()?;
        }

        // Between sessions, so that no session works in the folder during a sync or a submit.
        if self.state.running.is_empty() {
            self.deliver_waiting()?;
            self.tidy();
        } else if cleanup::notes_too_long(&shared.dir, &shared.config) {
            // The notes can only be cut while no session writes them: start nothing more until then.
            return Ok(None);
        }

        // A delivery just now may have finished a task.
        self.add_checks()?;
        let queue = shared.dir.queue();
        let tasks = queue.tasks()?;
        let candidates: Vec<Task> = ready(&tasks, |lane| self.state.lanes.contains_key(lane))
            .into_iter()
            .filter(|t| !busy.contains(&t.lane))
            .cloned()
            .collect();
        let mut earliest: Option<DateTime<Local>> = None;
        let mut started = 0;
        let mut delayed = false;
        let held_by_hook = self
            .hook_outage
            .as_ref()
            .is_some_and(|outage| outage.next_try > Instant::now());
        for task in candidates {
            let parallel = shared.job.limits.max_parallel.max(1) as usize;
            if self.state.running.len() >= parallel || self.limit_reached().is_some() {
                break;
            }
            if self
                .retry_at
                .get(&task.lane)
                .is_some_and(|at| *at > Instant::now())
            {
                delayed = true;
                continue;
            }
            // A command task has no hook to pass.
            if held_by_hook && task.kind != Kind::Command {
                delayed = true;
                continue;
            }
            // A check changes no files, like planning.
            let phase = if matches!(
                task.kind,
                Kind::Plan | Kind::Check | Kind::Decide | Kind::Lead
            ) {
                Phase::Plan
            } else {
                Phase::Work
            };
            let agent = if task.kind == Kind::Command {
                None
            } else {
                match self.choose_agent(phase, Some(&task))? {
                    Choice::Ready(chosen) => Some(*chosen),
                    Choice::Limited(until) => {
                        earliest = Some(earliest.map_or(until, |e| e.min(until)));
                        continue;
                    }
                }
            };
            let was_open = task.status == Status::Open;
            self.start(phase, Some(queue.claim(&task.id)?), agent, was_open)?;
            started += 1;
        }
        if started > 0 || !self.state.running.is_empty() {
            self.idle_noted = false;
            self.waiting_note = false;
            return Ok(None);
        }

        // Nothing runs and nothing started.
        if let Some(until) = earliest {
            return self.wait_for_limit(until).map(|()| None);
        }
        // Before the review too: it is an agent session like any other.
        if held_by_hook {
            return self.wait_for_hook().map(|()| None);
        }
        if delayed {
            return Ok(None);
        }
        let tasks = queue.tasks()?;
        if tasks.iter().any(|t| t.status == Status::Delivering) {
            if let Some(first) = &self.delivery.stuck {
                return self.end_or_decide(&format!(
                    "finished tasks cannot be delivered before the blocked task {first}"
                ));
            }
            // A delivery that just succeeded has freed other tasks: the next round sees them.
            if self.delivery.next_try.is_some() {
                let current = "waiting to deliver finished tasks".to_string();
                if self.state.status != JobStatus::Waiting || self.state.current != current {
                    self.set_status(JobStatus::Waiting, &current)?;
                }
            }
            return Ok(None);
        }
        if !link_waits.is_empty() {
            // Blocked tasks are decided meanwhile.
            if self.add_decision()? {
                return Ok(None);
            }
            return self.wait_for_links(&link_waits).map(|()| None);
        }
        // A standing job never ends because there is nothing to do: it waits for the next task. The queue
        // is read again at every round, so a task that is added or ordered wakes it.
        if let Some(standing) = &shared.job.standing {
            let stuck = tasks.iter().any(is_waiting);
            if stuck || !(standing.review && self.unreviewed) {
                return self.idle(stuck).map(|()| None);
            }
        }
        if tasks.iter().any(is_waiting) {
            return self
                .end_or_decide("the remaining tasks wait for work that is blocked or not merged");
        }
        if shared.job.standing.is_none()
            && self.review_rounds >= shared.job.limits.max_review_rounds
        {
            return self.end_or_decide(&format!(
                "the goal was not confirmed after {} review rounds",
                self.review_rounds
            ));
        }
        match self.choose_agent(Phase::Review, None)? {
            Choice::Ready(chosen) => self.start(Phase::Review, None, Some(*chosen), false)?,
            Choice::Limited(until) => self.wait_for_limit(until)?,
        }
        Ok(None)
    }

    /// Holds the working directory when there is something to do in it. A linked queue with nothing to
    /// do there lets go, so that the queue it waits for can work. `false`: another queue has the folder.
    fn take_turn(&mut self) -> Result<bool> {
        let shared = self.shared.clone();
        let tasks = shared.dir.queue().tasks()?;
        let standing = shared.job.standing.as_ref();
        let review_due = !tasks.iter().any(is_waiting)
            && standing.is_none_or(|standing| standing.review && self.unreviewed);
        let busy = !ready(&tasks, |lane| self.state.lanes.contains_key(lane)).is_empty()
            || tasks
                .iter()
                .any(|t| matches!(t.status, Status::Delivering | Status::Active))
            || review_due;
        if !busy {
            // Looking reads every queue of the computer, so not at every round.
            let due = self
                .links_looked
                .is_none_or(|at| at.elapsed() >= LINK_LOOK_EVERY);
            if self.folder.is_some() && due {
                self.links_looked = Some(Instant::now());
                if links::is_linked(&shared.home, &shared.dir)? {
                    self.folder = None;
                }
            }
            return Ok(true);
        }
        if self.folder.is_none() {
            self.folder = store::try_lock(&shared.home.directory_lock(&shared.job.workdir))?;
        }
        if self.folder.is_some() {
            return Ok(true);
        }
        self.no_progress = 0;
        self.state.no_progress = 0;
        let current = "waiting for the folder: another queue works in it";
        if self.state.status != JobStatus::Waiting || self.state.current != current {
            shared.log(current);
            self.set_status(JobStatus::Waiting, current)?;
        }
        Ok(false)
    }

    /// Nothing can start until another queue has done its part. Its worker is started when it does not
    /// run, unless the user paused or stopped it.
    fn wait_for_links(&mut self, waits: &[Link]) -> Result<()> {
        let shared = self.shared.clone();
        for link in waits.iter().filter(|link| !link.job.is_empty()) {
            if self.woken.contains(&link.job) {
                continue;
            }
            let Ok(other) = shared.home.open_job(&link.job) else {
                continue;
            };
            let status = other.load_state()?.status;
            let to_do = other.queue().tasks()?.iter().any(|t| {
                t.id.eq_ignore_ascii_case(&link.task)
                    && matches!(t.status, Status::Open | Status::Active)
            });
            if other.is_running()
                || !to_do
                || !matches!(
                    status,
                    JobStatus::Created
                        | JobStatus::Running
                        | JobStatus::Waiting
                        | JobStatus::Completed
                )
            {
                continue;
            }
            self.woken.insert(link.job.clone());
            let job = other.load_job()?;
            shared.log(&format!(
                "starting the worker of job {}: {} is waited for",
                job.id, link.name
            ));
            let program = std::env::current_exe()?;
            if let Err(error) = detach::start(&program, &["run", &job.id], job.project()) {
                shared.log(&format!("job {} did not start: {error:#}", job.id));
            }
        }
        if waits.iter().any(|link| link.job.is_empty()) && !self.woken.contains(links::TEAM) {
            self.woken.insert(links::TEAM.to_string());
            if let Err(error) = crate::team::keep_working(&shared.home) {
                shared.log(&format!("the team worker did not start: {error:#}"));
            }
        }
        let mut names: Vec<&str> = waits.iter().map(|link| link.name.as_str()).collect();
        names.sort_unstable();
        names.dedup();
        let current = format!("waiting for {}", names.join(", "));
        self.no_progress = 0;
        self.state.no_progress = 0;
        if self.state.status != JobStatus::Waiting || self.state.current != current {
            shared.log(&current);
            self.set_status(JobStatus::Waiting, &current)?;
        }
        Ok(())
    }

    /// Puts the orchestrator's check right behind each task that it has still to look at.
    fn add_checks(&mut self) -> Result<()> {
        let queue = self.shared.dir.queue();
        for task in queue.tasks()? {
            if !task.needs_check || task.status != Status::Done {
                continue;
            }
            let orchestrated = self.shared.job.orchestrator(&self.shared.config).is_some();
            let check = orchestrated.then(|| NewTask {
                title: format!("Check {}: {}", task.id, task.title),
                kind: Kind::Check,
                details: format!(
                    "Done by {}.\n\nTask: {}\n{}\n\nIt was to meet: {}\n\nIts report: {}",
                    task.ran_by, task.title, task.details, task.acceptance, task.result
                ),
                lane: task.lane.clone(),
                depends_on: vec![task.id.clone()],
                ..Default::default()
            });
            queue.add_check(&task.id, check)?;
        }
        Ok(())
    }

    /// Keeps the notes short and the temp folder small. A failure is logged and stops nothing.
    fn tidy(&mut self) {
        let shared = self.shared.clone();
        match cleanup::trim_notes(&shared.dir, &shared.config) {
            Ok(true) => shared.log("older notes moved to notes.archive.md"),
            Ok(false) => {}
            Err(error) => shared.log(&format!("the notes stay long: {error:#}")),
        }
        if self
            .temp_swept
            .is_some_and(|at| at.elapsed() < TEMP_SWEEP_EVERY)
        {
            return;
        }
        self.temp_swept = Some(Instant::now());
        match cleanup::old_temp_files(&shared.dir, &shared.job, &shared.config) {
            Ok((0, _)) => {}
            Ok((files, bytes)) => shared.log(&format!(
                "removed {files} old temp files, {} MB",
                bytes / (1024 * 1024)
            )),
            Err(error) => shared.log(&format!("old temp files stay: {error:#}")),
        }
    }

    /// Tries the first delivery that waits, when its try is due.
    fn deliver_waiting(&mut self) -> Result<()> {
        let shared = self.shared.clone();
        if shared.stop_requested() || self.delivery.next_try.is_some_and(|at| at > Instant::now()) {
            return Ok(());
        }
        if shared.job.board.is_some() {
            return self.deliver_to_trunk_again();
        }
        if shared.job.perforce != crate::store::Delivery::Off
            && self.state.running.is_empty()
            && reconnect::pending(&shared)?
        {
            let place = lanes::main_place(&shared.job, self.state.sessions);
            let ready = crate::perforce::submit::server(shared.at(&place))?
                == crate::perforce::submit::Server::Ready;
            if ready && let Err(error) = reconnect::run(&shared, &place) {
                shared.log(&format!(
                    "the offline work is not in a changelist yet: {error:#}"
                ));
            }
        }
        let mut first: Option<(u64, Task)> = None;
        let tasks = shared.dir.queue().tasks()?;
        for task in tasks.iter().filter(|t| t.status == Status::Delivering) {
            let file = deliver::journal_file(&shared, &task.id);
            let journal = crate::perforce::check::Journal::load(&file)?;
            // It goes with the task that holds its files.
            let waits = tasks.iter().any(|other| {
                other.id == journal.joined
                    && !matches!(other.status, Status::Done | Status::Blocked)
            });
            if waits {
                continue;
            }
            let task = task.clone();
            let place = journal.queued;
            if first.as_ref().is_none_or(|(found, _)| place < *found) {
                first = Some((place, task));
            }
        }
        let Some((_, task)) = first else {
            self.delivery = DeliveryRetry::default();
            return Ok(());
        };
        let place = lanes::main_place(&shared.job, self.state.sessions);
        let result = deliver::deliver(&shared, &place, &task)?;
        self.delivery.stuck = match &result {
            deliver::Outcome::Behind { first, stuck: true } => Some(first.clone()),
            _ => None,
        };
        let mut outcome = Outcome::default();
        shared.settle(&task, &place, result, &mut outcome)?;
        self.after_delivery(outcome.deferred)
    }

    /// The git side of `deliver_waiting`: a committed task whose trunk could not be reached.
    fn deliver_to_trunk_again(&mut self) -> Result<()> {
        let shared = self.shared.clone();
        let tasks = shared.dir.queue().tasks()?;
        let Some(task) = tasks.iter().find(|t| t.status == Status::Delivering) else {
            self.delivery = DeliveryRetry::default();
            return Ok(());
        };
        let number = self.state.sessions;
        let folder = match self.state.lanes.contains_key(&task.lane) {
            true => lanes::folder(&shared, &mut self.state, &task.lane, number)?.0,
            false => shared.job.workdir.clone(),
        };
        // Files of a task that is still in work are in the way of a rebase: its session comes first.
        if tasks
            .iter()
            .any(|t| t.status == Status::Active && t.lane == task.lane)
            && git::is_dirty(&folder)?
        {
            return Ok(());
        }
        let place = Place {
            number: self.state.sessions,
            lane: task.lane.clone(),
            folder,
        };
        let mut outcome = Outcome::default();
        shared.retry_trunk(task, &place, &mut outcome)?;
        self.after_delivery(outcome.deferred)
    }

    /// Sets when a delivery that still waits is tried next.
    fn after_delivery(&mut self, deferred: bool) -> Result<()> {
        let shared = self.shared.clone();
        if deferred {
            let timing = &shared.config.worker;
            let delay = match self.delivery.delay_seconds {
                0 => timing.backoff_start_seconds,
                previous => (previous * 2).min(timing.backoff_max_seconds),
            };
            // Asking Perforce costs little, and work goes on soon after a login.
            let delay = match shared.job.perforce {
                crate::store::Delivery::Off => delay,
                _ => delay.min(PERFORCE_RETRY_SECONDS),
            };
            self.delivery.delay_seconds = delay;
            self.delivery.next_try = Some(Instant::now() + Duration::from_secs(delay));
        } else {
            self.delivery = DeliveryRetry::default();
            self.no_progress = 0;
            self.state.no_progress = 0;
        }
        self.save_state()
    }

    fn start(
        &mut self,
        phase: Phase,
        task: Option<Task>,
        agent: Option<Chosen>,
        was_open: bool,
    ) -> Result<()> {
        let shared = self.shared.clone();
        self.sessions += 1;
        self.state.sessions += 1;
        let number = self.state.sessions;
        let lane = task.as_ref().map(|t| t.lane.clone()).unwrap_or_default();
        let (folder, mut note) = lanes::folder(&shared, &mut self.state, &lane, number)?;
        if phase == Phase::Review {
            note = lanes::unmerged(&self.state).join("\n");
        }
        if let Some(task) = &task {
            let check =
                task.kind == Kind::Work && shared.job.orchestrator(&shared.config).is_some();
            shared.dir.queue().update(&task.id, |t| {
                t.session = number;
                t.needs_check = check;
                if let Some(chosen) = &agent {
                    t.ran_by = chosen.label();
                }
                Ok(())
            })?;
        }
        let label = match &task {
            Some(task) => format!("{} {}", task.id, task.title),
            None => "final review".to_string(),
        };
        self.state.running.push(RunningSession {
            number,
            task: task.as_ref().map(|t| t.id.clone()).unwrap_or_default(),
            lane: lane.clone(),
            agent: agent
                .as_ref()
                .map(|c| c.agent.name.clone())
                .unwrap_or_else(|| "command".to_string()),
            model: agent.as_ref().and_then(|c| c.model.clone()),
            label,
            started: Local::now().timestamp(),
        });
        let current = self.current();
        self.set_status(JobStatus::Running, &current)?;
        let reviewer = match (&shared.config.policy.review, &task) {
            (Some(gate), Some(_)) => self.reviewer(gate)?,
            _ => None,
        };
        let spec = Spec {
            reviewer,
            was_open,
            place: Place {
                number,
                lane,
                folder,
            },
            phase,
            task,
            agent,
            note,
        };
        let sender = self.sender.clone();
        thread::spawn(move || {
            // A thread that panics must still report, or the scheduler would wait for it forever.
            let number = spec.place.number;
            let lane = spec.place.lane.clone();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                session::run(&shared, spec)
            }))
            .unwrap_or_else(|_| Outcome {
                number,
                lane,
                fatal: Some("a session thread crashed (see the worker log)".into()),
                ..Default::default()
            });
            let _ = sender.send(outcome);
        });
        Ok(())
    }

    /// The agent that reviews changes: the one of the policy, else the one of the review phase.
    fn reviewer(&self, gate: &ReviewGate) -> Result<Option<Chosen>> {
        let Some(name) = &gate.agent else {
            return Ok(match self.choose_agent(Phase::Review, None)? {
                Choice::Ready(chosen) => Some(*chosen),
                Choice::Limited(_) => None,
            });
        };
        let agent = agents::find(&self.shared.config, name)?;
        let program = agent
            .program()
            .with_context(|| format!("the review agent {name} is not on PATH"))?;
        let mut chosen = Chosen {
            agent,
            program,
            model: gate.model.clone(),
            environment: Vec::new(),
        };
        let shared = &self.shared;
        if name == CLAUDE
            && shared.config.claude_api.is_set()
            && !SharedLimits::new(&shared.home)
                .active()?
                .contains_key(CLAUDE_API)
            && let Some(environment) = shared.api_environment()
        {
            chosen.agent = agents::find(&shared.config, CLAUDE_API)?;
            chosen.environment = environment;
        }
        Ok(Some(chosen))
    }

    fn current(&self) -> String {
        self.state
            .running
            .iter()
            .map(|r| r.label.clone())
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// What follows from a finished session. Returns the reason when the job ends.
    fn apply(&mut self, outcome: Outcome) -> Result<Option<Finish>> {
        let shared = self.shared.clone();
        self.state.running.retain(|r| r.number != outcome.number);
        let current = self.current();
        self.state.current = current;
        self.save_state()?;
        if let Some(reason) = &outcome.fatal {
            return Ok(Some(Finish::new(JobStatus::Failed, reason.clone())));
        }
        if let Some(held) = &outcome.held {
            self.session_held(outcome.number, held)?;
            return Ok(None);
        }
        // An older session of another lane says nothing about the hook after its latest failure.
        if outcome.hooks_passed
            && self
                .hook_outage
                .as_ref()
                .is_some_and(|outage| outcome.number >= outage.session)
        {
            self.hook_outage = None;
        }
        if let Some(found) = outcome.limit.clone() {
            if let Some(finish) = self.agent_limited(&outcome, found)? {
                return Ok(Some(finish));
            }
            if !outcome.reported {
                // A refused session did not try its task: it counts against no limit.
                self.sessions = self.sessions.saturating_sub(1);
                return Ok(None);
            }
        }
        if outcome.interrupted {
            return Ok(None);
        }
        self.unreviewed |= outcome.done > 0;
        if outcome.review && shared.job.standing.is_some() {
            self.state.review_rounds += 1;
            // A review that ends with an error is tried again; one that ran has looked at the work.
            if outcome.succeeded {
                self.unreviewed = false;
            }
            if let Some(summary) = &outcome.completion {
                shared.notify(
                    Level::Good,
                    "review passed",
                    vec![summary.trim().to_string()],
                );
            }
        } else if outcome.review {
            self.review_rounds += 1;
            self.state.review_rounds += 1;
            if let Some(summary) = &outcome.completion {
                if let Some(finish) = self.try_complete(summary, outcome.number)? {
                    return Ok(Some(finish));
                }
            } else if outcome.succeeded && outcome.added == 0 && !self.blocked_tasks()?.is_empty() {
                return self.end_or_decide("blocked tasks keep the goal open");
            }
        }

        // Progress is a task that is done (and verified) or that now waits for the user.
        let passed_review = outcome.review && shared.job.standing.is_some() && outcome.succeeded;
        if outcome.done > 0 || outcome.blocked > 0 || outcome.deferred || passed_review {
            self.no_progress = 0;
        } else {
            self.no_progress += 1;
        }
        self.state.no_progress = self.no_progress;
        self.save_state()?;
        if self.no_progress >= shared.job.limits.max_no_progress {
            self.drain();
            return self.end_or_decide(&format!(
                "{} sessions in a row finished no task",
                self.no_progress
            ));
        }

        if !outcome.reported && !outcome.succeeded && outcome.failed_fast {
            let timing = &shared.config.worker;
            let previous = self.backoff.get(&outcome.lane).copied().unwrap_or(0);
            let delay = if previous == 0 {
                timing.backoff_start_seconds
            } else {
                (previous * 2).min(timing.backoff_max_seconds)
            };
            shared.log(&format!(
                "session {} failed fast: waiting {} (see logs/session-{:04}.log and .err)",
                outcome.number,
                crate::ui::duration(delay),
                outcome.number
            ));
            self.backoff.insert(outcome.lane.clone(), delay);
            self.retry_at.insert(
                outcome.lane.clone(),
                Instant::now() + Duration::from_secs(delay),
            );
        } else {
            self.backoff.remove(&outcome.lane);
        }
        if let Err(error) = cleanup::job_logs(&shared.dir, &shared.config, &self.state, false) {
            shared.log(&format!("cleanup failed: {error:#}"));
        }
        Ok(None)
    }

    /// A try that could not start a session costs no session, attempt or number. The first one of an
    /// outage sends a note; the delay before the next try grows.
    fn session_held(&mut self, number: u32, held: &Held) -> Result<()> {
        let failure = held.detail.as_str();
        let shared = self.shared.clone();
        self.sessions = self.sessions.saturating_sub(1);
        if number == self.state.sessions {
            self.state.sessions -= 1;
        }
        let timing = &shared.config.worker;
        let now = Instant::now();
        let previous = self.hook_outage.as_ref();
        let first = previous.is_none();
        // Lanes that were tried together count as one try.
        let (delay, next_try) = match previous.filter(|outage| outage.next_try > now) {
            Some(pending) => (pending.delay_seconds, pending.next_try),
            None => {
                let delay = previous.map_or(timing.backoff_start_seconds, |outage| {
                    (outage.delay_seconds * 2).min(timing.backoff_max_seconds)
                });
                let delay = match shared.job.perforce {
                    crate::store::Delivery::Off => delay,
                    _ => delay.min(PERFORCE_RETRY_SECONDS),
                };
                (delay, now + Duration::from_secs(delay))
            }
        };
        let wait = chrono::Duration::from_std(next_try.saturating_duration_since(now))?;
        self.hook_outage = Some(HookOutage {
            title: held.title,
            session: number,
            delay_seconds: delay,
            next_try,
            next_try_at: Local::now() + wait,
        });
        shared.log(&format!(
            "{}: no agent started. Next try in {}",
            held.title,
            crate::ui::duration(delay)
        ));
        if first {
            let skip = failure.chars().count().saturating_sub(HOOK_NOTE_CHARS);
            shared.notify(
                Level::Error,
                held.title,
                vec![
                    "No agent session starts until it succeeds. The worker keeps trying, with a growing delay."
                        .to_string(),
                    failure.chars().skip(skip).collect(),
                ],
            );
        }
        self.save_state()
    }

    fn idle(&mut self, stuck: bool) -> Result<()> {
        let current = if stuck {
            "waiting: the open tasks need work that is blocked"
        } else {
            "waiting for tasks"
        };
        if !self.idle_noted {
            self.idle_noted = true;
            self.shared.log(current);
        }
        // A long wait is no standstill.
        self.no_progress = 0;
        self.state.no_progress = 0;
        if self.state.status != JobStatus::Waiting || self.state.current != current {
            self.set_status(JobStatus::Waiting, current)?;
        }
        Ok(())
    }

    fn wait_for_hook(&mut self) -> Result<()> {
        let Some(outage) = &self.hook_outage else {
            return Ok(());
        };
        let current = format!(
            "{}; trying again at {}",
            outage.title,
            outage.next_try_at.format("%H:%M:%S")
        );
        if self.state.status != JobStatus::Waiting || self.state.current != current {
            self.set_status(JobStatus::Waiting, &current)?;
        }
        Ok(())
    }

    fn try_complete(&mut self, summary: &str, number: u32) -> Result<Option<Finish>> {
        let shared = self.shared.clone();
        if shared.dir.queue().tasks()?.iter().any(is_waiting) {
            shared.log("the review completed the job but tasks wait: they run first");
            return Ok(None);
        }
        if let Some(verify) = &shared.job.verify {
            let place = lanes::main_place(&shared.job, number);
            let (end, output) = shared.run_shell("job-verify", verify, &place, None)?;
            if end == process::End::Interrupted {
                return Ok(None);
            }
            if !end.succeeded() {
                shared.log("the job's verify command failed: adding a task to fix it");
                shared.dir.queue().add(NewTask {
                    title: "Fix the failing final verification".into(),
                    details: format!("The job's verify command fails. Output:\n{output}"),
                    acceptance: format!("`{verify}` exits with 0."),
                    verify: Some(verify.clone()),
                    priority: true,
                    ..Default::default()
                })?;
                return Ok(None);
            }
        }
        Ok(Some(Finish::new(JobStatus::Completed, summary.trim())))
    }

    /// The end of a job that is not complete, unless another model can still decide what blocks it.
    fn end_or_decide(&mut self, why: &str) -> Result<Option<Finish>> {
        if self.add_decision()? {
            return Ok(None);
        }
        Ok(Some(self.unfinished(why)?))
    }

    /// Adds a task for another model to decide the blocked tasks, so that the job does not stop to ask
    /// the user. A task is decided at most `MAX_DECISIONS` times. Returns whether it added one.
    fn add_decision(&mut self) -> Result<bool> {
        let shared = self.shared.clone();
        if !shared.job.auto_decide(&shared.config) || shared.stop_requested() {
            return Ok(false);
        }
        let blocked: Vec<Task> = self
            .blocked_tasks()?
            .into_iter()
            .filter(|t| t.kind != Kind::Decide)
            .filter(|t| self.decided.get(&t.id).copied().unwrap_or(0) < MAX_DECISIONS)
            .collect();
        if blocked.is_empty() {
            return Ok(false);
        }
        let mut details = String::new();
        for task in &blocked {
            *self.decided.entry(task.id.clone()).or_default() += 1;
            let _ = write!(
                details,
                "### {} — {}\nBlocked because: {}\n",
                task.id,
                task.title,
                task.result.trim()
            );
            for (name, value) in [("Details", &task.details), ("Acceptance", &task.acceptance)] {
                if !value.trim().is_empty() {
                    let _ = writeln!(details, "{name}: {}", value.trim());
                }
            }
            details.push('\n');
        }
        shared.log(&format!(
            "{} blocked tasks: another model decides them instead of waiting for the user",
            blocked.len()
        ));
        shared.dir.queue().add(NewTask {
            title: format!("Decide {} blocked tasks", blocked.len()),
            kind: Kind::Decide,
            details,
            priority: true,
            ..Default::default()
        })?;
        Ok(true)
    }

    /// The end of a job that is not complete: it needs the user when tasks are blocked, else it failed.
    fn unfinished(&self, why: &str) -> Result<Finish> {
        let blocked = self.blocked_tasks()?;
        if blocked.is_empty() {
            return Ok(Finish::new(JobStatus::Failed, why));
        }
        let mut list: Vec<String> = blocked
            .iter()
            .map(|t| format!("{} {}: {}", t.id, t.title, t.result))
            .collect();
        list.extend(lanes::unmerged(&self.state));
        Ok(Finish::new(
            JobStatus::NeedsInput,
            format!("{why}.\n{}", list.join("\n")),
        ))
    }

    fn blocked_tasks(&self) -> Result<Vec<Task>> {
        let mut tasks = self.shared.dir.queue().tasks()?;
        tasks.retain(|t| t.status == Status::Blocked);
        Ok(tasks)
    }

    /// The first usable agent of a task: its own or the one of the phase, then the fallbacks.
    fn choose_agent(&self, phase: Phase, task: Option<&Task>) -> Result<Choice> {
        let shared = &self.shared;
        let limits = SharedLimits::new(&shared.home).active()?;
        let mut earliest: Option<DateTime<Local>> = None;
        let mut missing = Vec::new();
        for (name, model) in candidates(&shared.job, &shared.config, phase, task) {
            let agent = agents::find(&shared.config, &name)?;
            let Some(program) = agent.program() else {
                missing.push(name);
                continue;
            };
            if let Some(limit) = limits.get(&name) {
                earliest = Some(earliest.map_or(limit.until, |e| e.min(limit.until)));
                // With "wait", the task stays with its own agent. The API key is only the first way to
                // pay for `claude`, so its limit never holds the work.
                if shared.job.on_limit == OnLimit::Wait && name != CLAUDE_API {
                    break;
                }
                continue;
            }
            let environment = if name == CLAUDE_API && shared.config.claude_api.is_set() {
                match shared.api_environment() {
                    Some(environment) => environment,
                    None => continue,
                }
            } else {
                Vec::new()
            };
            return Ok(Choice::Ready(Box::new(Chosen {
                agent,
                program,
                model,
                environment,
            })));
        }
        match earliest {
            Some(until) => Ok(Choice::Limited(until)),
            None => bail!(
                "agent not found on PATH: {} (run `autopilot doctor`)",
                missing.join(", ")
            ),
        }
    }

    /// Records a limit for every worker and says who takes the work over.
    fn agent_limited(&mut self, outcome: &Outcome, found: Limit) -> Result<Option<Finish>> {
        let shared = self.shared.clone();
        let agent = &outcome.agent;
        let timing = &shared.config.worker;
        let limits = SharedLimits::new(&shared.home);
        let active = limits.active()?;
        let task = match &outcome.task {
            Some(id) => Some(shared.dir.queue().get(id)?),
            None => None,
        };
        let phase = match &task {
            None => Phase::Review,
            Some(task)
                if matches!(
                    task.kind,
                    Kind::Plan | Kind::Check | Kind::Decide | Kind::Lead
                ) =>
            {
                Phase::Plan
            }
            Some(_) => Phase::Work,
        };
        let successor = (shared.job.on_limit == OnLimit::Reassign || agent == CLAUDE_API)
            .then(|| {
                candidates(&shared.job, &shared.config, phase, task.as_ref())
                    .into_iter()
                    .map(|(name, _)| name)
                    .find(|name| {
                        name != agent
                            && !active.contains_key(name)
                            && agents::find(&shared.config, name)
                                .is_ok_and(|a| a.program().is_some())
                    })
            })
            .flatten();

        let (line, until) = match found {
            Limit::Credit { line } => {
                if successor.is_none() {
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
                let cooldown = chrono::Duration::seconds(timing.limit_cooldown_seconds as i64);
                // A margin after the named time. A time that already passed gives the cooldown.
                let until = reset
                    .map(|reset| reset + chrono::Duration::minutes(1))
                    .filter(|until| *until > Local::now())
                    .unwrap_or_else(|| Local::now() + cooldown);
                let latest =
                    Local::now() + chrono::Duration::hours(timing.limit_max_wait_hours as i64);
                (line, until.min(latest))
            }
        };
        limits.set(
            agent,
            AgentLimit {
                until,
                reason: line.clone(),
            },
        )?;
        shared.log(&format!(
            "{agent} is at a limit until {}: {line}",
            stamp(until)
        ));
        let next = match (&successor, &task) {
            (Some(next), Some(task)) => {
                if !outcome.reported {
                    shared.dir.queue().update(&task.id, |t| {
                        t.handoff = format!(
                            "{agent} reached its usage limit while it worked on this task. {next} takes over. Check what is already changed before you go on."
                        );
                        Ok(())
                    })?;
                }
                format!("{next} takes over {}.", task.id)
            }
            (Some(next), None) => format!("{next} takes over."),
            (None, _) => format!("The work waits until {}.", stamp(until)),
        };
        shared.log(&next);
        shared.notify(
            Level::Warning,
            &format!("{agent} reached a usage limit"),
            vec![line.clone(), next.clone()],
        );
        shared.alert(
            &format!("{agent} reached a usage limit"),
            &format!("{line} {next}"),
        );
        Ok(None)
    }

    /// The scheduler keeps looking, so a limit that is cleared by hand takes effect at once.
    fn wait_for_limit(&mut self, until: DateTime<Local>) -> Result<()> {
        let current = format!(
            "every usable agent is at its limit; waiting until {}",
            stamp(until)
        );
        if !self.waiting_note {
            self.waiting_note = true;
            self.shared.log(&current);
        }
        if self.state.status != JobStatus::Waiting || self.state.current != current {
            self.set_status(JobStatus::Waiting, &current)?;
        }
        Ok(())
    }

    fn heartbeat(&mut self) {
        let minutes = self.shared.config.notify.heartbeat_minutes;
        if minutes == 0
            || self.state.running.is_empty()
            || self.last_heartbeat.elapsed().as_secs() < minutes.saturating_mul(60)
        {
            return;
        }
        self.last_heartbeat = Instant::now();
        let mut lines: Vec<String> = self
            .state
            .running
            .iter()
            .map(|running| {
                let file = self
                    .shared
                    .dir
                    .logs_dir()
                    .join(format!("session-{:04}.status.md", running.number));
                let now = fs::read_to_string(file)
                    .ok()
                    .and_then(|text| text.lines().next().map(str::to_string))
                    .unwrap_or_default();
                format!("{} ({}) — {now}", running.label, running.agent)
            })
            .collect();
        lines.push(self.shared.progress().unwrap_or_default());
        self.shared.notify(Level::Info, "still working", lines);
    }

    /// Ends the sessions that still run and waits for them.
    fn drain(&mut self) {
        if self.state.running.is_empty() {
            return;
        }
        self.shared.cancel.store(true, Ordering::Relaxed);
        while !self.state.running.is_empty() {
            // The sender lives in `self`, so this cannot fail while a session runs.
            let Ok(outcome) = self.receiver.recv() else {
                break;
            };
            self.state.running.retain(|r| r.number != outcome.number);
        }
        self.shared.cancel.store(false, Ordering::Relaxed);
    }

    fn requested_end(&self) -> Option<Finish> {
        if self.shared.dir.stop_file().exists() {
            Some(Finish::new(JobStatus::Stopped, "stopped on request"))
        } else if self.shared.dir.pause_file().exists() {
            Some(Finish::new(
                JobStatus::Paused,
                "paused on request; `autopilot resume` continues",
            ))
        } else {
            None
        }
    }

    fn end(&mut self, finish: Finish) -> Result<()> {
        let shared = self.shared.clone();
        let mut lines = vec![
            finish.message.clone(),
            shared.progress().unwrap_or_default(),
        ];
        let mut summary = finish.message.clone();
        if finish.status == JobStatus::Completed {
            let place = lanes::main_place(&shared.job, self.state.sessions);
            if let Some(hook) = &shared.job.hooks.after_job {
                let (end, output) = shared.run_shell("after_job", hook, &place, None)?;
                if !end.succeeded() {
                    lines.push(format!(
                        "The after_job hook failed ({}): {output}",
                        end.describe()
                    ));
                }
            }
            let closing = match lanes::close(&shared, &mut self.state) {
                Ok(closing) => closing,
                Err(error) => vec![format!("The worktree was not cleaned up: {error:#}")],
            };
            for line in &closing {
                summary.push('\n');
                summary.push_str(line);
            }
            lines.extend(closing);
        }
        let level = match finish.status {
            JobStatus::Completed => Level::Good,
            JobStatus::Failed => Level::Error,
            JobStatus::NeedsInput => Level::Warning,
            _ => Level::Info,
        };
        self.state.running.clear();
        self.state.summary = summary;
        self.set_status(finish.status, "")?;
        shared.log(&format!("{}: {}", finish.status.label(), finish.message));
        shared.notify(level, finish.status.label(), lines);
        match finish.status {
            JobStatus::NeedsInput => shared.alert("needs your input", &finish.message),
            JobStatus::Failed => shared.alert("failed", &finish.message),
            _ => {}
        }
        // After the last note, which may still need files from it.
        if finish.status == JobStatus::Completed
            && let Err(error) = cleanup::remove_temp(&shared.job)
        {
            shared.log(&format!("the temp folder stays: {error:#}"));
        }
        Ok(())
    }

    fn set_status(&mut self, status: JobStatus, current: &str) -> Result<()> {
        self.state.status = status;
        self.state.current = current.to_string();
        self.save_state()
    }

    fn save_state(&mut self) -> Result<()> {
        self.state.run_seconds = self.previous_run_seconds + self.started.elapsed().as_secs();
        self.state.updated = store::now();
        self.shared.dir.save_state(&self.state)
    }
}

/// The agents that can run a task or a phase, in order of preference, without repeats.
fn candidates(
    job: &Job,
    config: &Config,
    phase: Phase,
    task: Option<&Task>,
) -> Vec<(String, Option<String>)> {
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
        .unwrap_or_else(|| CLAUDE.to_string());
    let role_agent = role.agent.clone().unwrap_or_else(|| base.clone());
    // The default model belongs to the default agent, so another agent does not get it.
    let role_model = role
        .model
        .clone()
        .or_else(|| default.model.clone().filter(|_| role_agent == base));
    let own_agent = task.and_then(|t| t.agent.clone());
    let own_model = task.and_then(|t| t.model.clone());
    // The orchestrator does everything but the work itself.
    let lead = job.orchestrator(config).filter(|_| phase != Phase::Work);
    let first = match own_agent {
        Some(agent) => {
            let model = own_model.or_else(|| role_model.filter(|_| agent == role_agent));
            (agent, model)
        }
        None => match lead {
            Some((agent, model)) => (agent, own_model.or(model)),
            None => (role_agent, own_model.or(role_model)),
        },
    };
    let mut list = vec![first];
    if job.fallback.is_empty() {
        list.extend(config.fallback_agents.iter().map(|a| (a.clone(), None)));
    } else {
        list.extend(job.fallback.iter().filter_map(|fallback| {
            fallback
                .agent
                .clone()
                .map(|agent| (agent, fallback.model.clone()))
        }));
    }
    if config.claude_api.is_set() {
        list = list
            .into_iter()
            .flat_map(|(name, model)| {
                let api = (name == CLAUDE).then(|| (CLAUDE_API.to_string(), model.clone()));
                api.into_iter().chain([(name, model)])
            })
            .collect();
    }
    let mut seen = HashSet::new();
    list.retain(|(name, _)| seen.insert(name.clone()));
    list
}

/// Every agent that the job and these tasks can use.
pub fn agents_of(job: &Job, tasks: &[Task], config: &Config) -> Vec<String> {
    let phases = [Phase::Plan, Phase::Work, Phase::Review];
    let mut names: Vec<String> = phases
        .iter()
        .flat_map(|phase| candidates(job, config, *phase, None))
        .chain(
            tasks
                .iter()
                .flat_map(|task| candidates(job, config, Phase::Work, Some(task))),
        )
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names.dedup();
    names
}
