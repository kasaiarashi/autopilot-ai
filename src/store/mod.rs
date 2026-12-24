//! Everything autopilot keeps on disk. A project's jobs, scratch files and settings live in its own
//! `.autopilot` folder. The autopilot home (`~/.autopilot` or `AUTOPILOT_HOME`) holds the user's
//! settings and what all projects share: the list of jobs, usage limits, locks and git worktrees.

mod config;
mod job;
mod limits;
mod policy;
mod project;
mod queue;

pub use config::{
    BOT_VARIABLES, Bot, BotChoice, BotKind, BotsConfig, CLAUDE, CLAUDE_API, ClaudeApi,
    CleanupConfig, Config, DECIDER_VALUE, NO_BOT, NotifyConfig, ORCHESTRATOR_VARIABLE, Permissions,
    SessionConfig, SetupRecord, Storage, TeamConfig, WorkerTiming,
};
pub use job::{
    Delivery, Hooks, Job, JobState, JobStatus, LaneState, Limits, NO_ORCHESTRATOR, OnLimit,
    PhaseRules, Role, Roles, Rule, RuleFile, RunningSession, Standing, Worktree, agent_and_model,
};
pub use limits::{AgentLimit, SharedLimits};
pub use policy::{
    BeforeSubmit, PerforcePolicy, Policy, PolicyHooks, ReviewGate, require_trust, trust,
};
pub use project::{DATA_FOLDER, Project};
pub use queue::{
    Kind, Link, Met, Moved, NewTask, Place, Queue, Status, Task, is_waiting, lane_name, ready,
    settled, waits_on_link,
};

use anyhow::{Context, Result, bail};
use fs4::FileExt;
use serde::{Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

const LOCK_TIMEOUT: Duration = Duration::from_secs(30);

/// The autopilot home folder and the paths inside it.
#[derive(Debug, Clone)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `AUTOPILOT_HOME`, or `.autopilot` in the user's home folder.
    pub fn resolve() -> Result<Self> {
        if let Some(root) = std::env::var_os("AUTOPILOT_HOME").filter(|v| !v.is_empty()) {
            return Ok(Self::new(std::path::absolute(PathBuf::from(root))?));
        }
        Ok(Self::new(user_home()?.join(".autopilot")))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    /// The lock that allows one running worker per working directory.
    pub fn directory_lock(&self, workdir: &Path) -> PathBuf {
        let key = normalized(workdir);
        self.root
            .join("locks")
            .join(format!("{:016x}.lock", fnv1a(key.as_bytes())))
    }

    /// The jobs that were created on this machine, with their folders. A worker runs only these: a job
    /// folder that arrives with a cloned repository could carry any command, so it is never run.
    fn registry(&self) -> Result<BTreeMap<String, PathBuf>> {
        Ok(read_json(&self.root.join("registry.json"))?.unwrap_or_default())
    }

    fn change_registry<T>(
        &self,
        change: impl FnOnce(&mut BTreeMap<String, PathBuf>) -> Result<T>,
    ) -> Result<T> {
        let _guard = lock(&self.root.join("registry.lock"))?;
        let mut registry = self.registry()?;
        let value = change(&mut registry)?;
        write_json(&self.root.join("registry.json"), &registry)?;
        Ok(value)
    }

    /// Makes the folder of a new job in the project and records it. The first free id of `base`,
    /// `base-2`, … is used.
    pub fn new_job(&self, jobs: &Path, base: &str, exact: bool) -> Result<JobDir> {
        self.change_registry(|registry| {
            for number in 1.. {
                let id = if number == 1 {
                    base.to_string()
                } else {
                    format!("{base}-{number}")
                };
                // An id that the caller chose is taken as it is, or not at all.
                if exact && number > 1 {
                    bail!("job '{base}' exists already");
                }
                if registry.contains_key(&id) {
                    continue;
                }
                let root = jobs.join(&id);
                fs::create_dir_all(jobs)?;
                match fs::create_dir(&root) {
                    Ok(()) => {
                        registry.insert(id.clone(), root.clone());
                        return Ok(JobDir { id, root });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(error) => return Err(error.into()),
                }
            }
            unreachable!("the numbers do not run out")
        })
    }

    /// Takes a job off the list. Its files are not touched.
    pub fn forget_job(&self, id: &str) -> Result<()> {
        self.change_registry(|registry| {
            registry.remove(id);
            Ok(())
        })
    }

    /// Forgets jobs whose folder was deleted by hand. A project that is not there at all (a drive that
    /// is not connected) keeps its entries. Returns the forgotten ids.
    pub fn forget_deleted_jobs(&self, dry_run: bool) -> Result<Vec<String>> {
        let gone: Vec<String> = self
            .registry()?
            .into_iter()
            .filter(|(_, root)| {
                // `<project>/.autopilot/jobs/<job>`, or `<state folder>/jobs/<job>`.
                let state = root.ancestors().nth(2);
                let usual = state.is_some_and(|s| s.ends_with(DATA_FOLDER));
                let around = if usual {
                    root.ancestors().nth(3)
                } else {
                    state
                };
                !root.exists() && around.is_some_and(Path::is_dir)
            })
            .map(|(id, _)| id)
            .collect();
        if !dry_run {
            for id in &gone {
                self.forget_job(id)?;
            }
        }
        Ok(gone)
    }

    /// Is this id on the list of jobs, whether or not the job can be read now?
    pub fn has_job(&self, id: &str) -> Result<bool> {
        Ok(self.registry()?.contains_key(id))
    }

    /// Opens a job that was created on this machine.
    pub fn open_job(&self, id: &str) -> Result<JobDir> {
        let found = self
            .registry()?
            .remove(id)
            .map(|root| JobDir {
                id: id.to_string(),
                root,
            })
            .filter(|dir| dir.job_file().is_file());
        found.with_context(|| format!("job '{id}' not found (see `autopilot job list`)"))
    }

    /// All jobs of all projects, oldest first. Folders that cannot be read are skipped.
    pub fn list_jobs(&self) -> Result<Vec<(JobDir, Job)>> {
        let mut jobs: Vec<(JobDir, Job)> = self
            .registry()?
            .into_iter()
            .filter_map(|(id, root)| {
                let dir = JobDir { id, root };
                dir.load_job().ok().map(|job| (dir, job))
            })
            .collect();
        jobs.sort_by(|a, b| (&a.1.created, &a.1.id).cmp(&(&b.1.created, &b.1.id)));
        Ok(jobs)
    }
}

/// The folder of one job.
#[derive(Debug, Clone)]
pub struct JobDir {
    pub id: String,
    root: PathBuf,
}

impl JobDir {
    /// A job folder that is not on the list. For tests.
    pub fn at(id: &str, root: PathBuf) -> Self {
        Self {
            id: id.to_string(),
            root,
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn job_file(&self) -> PathBuf {
        self.root.join("job.json")
    }
    pub fn state_file(&self) -> PathBuf {
        self.root.join("state.json")
    }
    pub fn tasks_file(&self) -> PathBuf {
        self.root.join("tasks.json")
    }
    pub fn notes_file(&self) -> PathBuf {
        self.root.join("notes.md")
    }
    pub fn status_file(&self) -> PathBuf {
        self.root.join("status.md")
    }
    /// Written by `autopilot job complete` in a review session.
    pub fn completion_file(&self) -> PathBuf {
        self.root.join("complete.txt")
    }
    pub fn events_file(&self) -> PathBuf {
        self.root.join("events.jsonl")
    }
    pub fn worker_log(&self) -> PathBuf {
        self.root.join("worker.log")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }
    pub fn stop_file(&self) -> PathBuf {
        self.root.join("STOP")
    }
    pub fn pause_file(&self) -> PathBuf {
        self.root.join("PAUSE")
    }
    pub fn priority_file(&self) -> PathBuf {
        self.root.join("PRIORITY")
    }
    pub fn pid_file(&self) -> PathBuf {
        self.root.join("worker.pid")
    }
    /// Written by a worker that hands its job to a newer program: the new worker waits for the locks.
    pub fn handoff_file(&self) -> PathBuf {
        self.root.join("worker.handoff")
    }
    pub fn worker_lock(&self) -> PathBuf {
        self.root.join("worker.lock")
    }

    pub fn load_job(&self) -> Result<Job> {
        read_json(&self.job_file())?
            .with_context(|| format!("missing {}", self.job_file().display()))
    }

    pub fn load_state(&self) -> Result<JobState> {
        Ok(read_json(&self.state_file())?.unwrap_or_default())
    }

    pub fn save_state(&self, state: &JobState) -> Result<()> {
        write_json(&self.state_file(), state)
    }

    pub fn queue(&self) -> Queue {
        Queue::new(self.tasks_file())
    }

    /// True when a worker process holds the lock of this job. Cleanup holds it too, for a moment, and
    /// writes no process id.
    pub fn is_running(&self) -> bool {
        match try_lock(&self.worker_lock()) {
            Ok(Some(_guard)) => false,
            Ok(None) => self.pid_file().exists(),
            Err(_) => false,
        }
    }

    /// The version of the program that runs the job, written when its worker starts.
    pub fn version_file(&self) -> PathBuf {
        self.root.join("worker.version")
    }

    /// Reads, changes and writes `job.json` under a lock.
    pub fn change_job<T>(&self, change: impl FnOnce(&mut Job) -> Result<T>) -> Result<T> {
        let _guard = lock(&self.root.join("job.lock"))?;
        let mut job = self.load_job()?;
        let value = change(&mut job)?;
        write_json(&self.job_file(), &job)?;
        Ok(value)
    }
}

/// An exclusive file lock. It is released when the value is dropped or the process ends.
#[derive(Debug)]
pub struct Lock {
    _file: File,
}

fn open_lock_file(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("cannot open lock file {}", path.display()))
}

/// Takes the lock without waiting. `None` means another holder has it.
pub fn try_lock(path: &Path) -> Result<Option<Lock>> {
    let file = open_lock_file(path)?;
    match FileExt::try_lock(&file) {
        Ok(()) => Ok(Some(Lock { _file: file })),
        Err(fs4::TryLockError::WouldBlock) => Ok(None),
        Err(fs4::TryLockError::Error(error)) => Err(error.into()),
    }
}

/// Takes the lock, waiting a while for a holder that is about to let go. `None`: it did not.
pub fn try_lock_for(path: &Path, patience: Duration) -> Result<Option<Lock>> {
    let started = Instant::now();
    loop {
        if let Some(lock) = try_lock(path)? {
            return Ok(Some(lock));
        }
        if started.elapsed() > patience {
            return Ok(None);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// How long to wait for a lock that an ending worker, cleanup or a status command holds.
pub const LOCK_PATIENCE: Duration = Duration::from_secs(3);

/// Takes the lock, waiting for other holders.
pub fn lock(path: &Path) -> Result<Lock> {
    let started = Instant::now();
    loop {
        if let Some(lock) = try_lock(path)? {
            return Ok(lock);
        }
        if started.elapsed() > LOCK_TIMEOUT {
            bail!("timed out waiting for {}", path.display());
        }
        thread::sleep(Duration::from_millis(20));
    }
}

/// `None` when the file does not exist. Invalid JSON is an error, never an empty value.
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    let text = match retry_io(|| fs::read_to_string(path)) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot read {}", path.display()));
        }
    };
    serde_json::from_str(&text)
        .map(Some)
        .with_context(|| format!("{} is not valid", path.display()))
}

/// Writes through a temporary file and a rename, so readers never see half a file.
pub fn write_json<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    write_atomic(path, &(serde_json::to_string_pretty(value)? + "\n"))
}

pub fn write_atomic(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&temporary, text)?;
    retry_io(|| fs::rename(&temporary, path))
        .with_context(|| format!("cannot write {}", path.display()))
}

// On Windows a rename or read fails for a moment while another process (or a virus scanner) has the file open.
fn retry_io<T>(mut action: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut attempt = 0;
    loop {
        match action() {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied && attempt < 50 => {
                attempt += 1;
                thread::sleep(Duration::from_millis(20));
            }
            other => return other,
        }
    }
}

pub fn user_home() -> Result<PathBuf> {
    std::env::home_dir()
        .filter(|path| !path.as_os_str().is_empty())
        .context("cannot find the user's home folder")
}

pub fn now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// One spelling for a directory, so that two paths to the same folder compare equal.
pub fn normalized(path: &Path) -> String {
    // A folder that does not exist yet must get the same spelling as later: the nearest folder that
    // exists is resolved, and the rest is added to it.
    let full = path
        .ancestors()
        .find_map(|base| {
            let resolved = fs::canonicalize(base).ok()?;
            let rest = path.strip_prefix(base).ok()?;
            if rest.as_os_str().is_empty() {
                Some(resolved)
            } else {
                Some(resolved.join(rest))
            }
        })
        .unwrap_or_else(|| path.to_path_buf());
    let text = full.to_string_lossy().replace('\\', "/");
    let text = text.trim_end_matches('/');
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text.to_string()
    }
}

// A fixed hash: lock file names must stay the same across builds.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}
