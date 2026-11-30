//! Everything autopilot keeps on disk. State lives in the autopilot home (`~/.autopilot` or
//! `AUTOPILOT_HOME`), never inside the project that the agents edit.

mod config;
mod job;
mod queue;

pub use config::{Config, NotifyConfig, WorkerTiming};
pub use job::{Hooks, Job, JobState, JobStatus, Limits, Role, Roles};
pub use queue::{Kind, NewTask, Queue, Status, Task};

use anyhow::{Context, Result, bail};
use fs4::FileExt;
use serde::{Serialize, de::DeserializeOwned};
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

    pub fn jobs_dir(&self) -> PathBuf {
        self.root.join("jobs")
    }

    /// The lock that allows one running worker per working directory.
    pub fn directory_lock(&self, workdir: &Path) -> PathBuf {
        let key = normalized(workdir);
        self.root
            .join("locks")
            .join(format!("{:016x}.lock", fnv1a(key.as_bytes())))
    }

    pub fn job(&self, id: &str) -> JobDir {
        JobDir {
            id: id.to_string(),
            root: self.jobs_dir().join(id),
        }
    }

    /// Opens an existing job. The id is checked so that it cannot name a path outside the jobs folder.
    pub fn open_job(&self, id: &str) -> Result<JobDir> {
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
            bail!("'{id}' is not a job id");
        }
        let dir = self.job(id);
        if !dir.job_file().is_file() {
            bail!("job '{id}' not found (see `autopilot job list`)");
        }
        Ok(dir)
    }

    /// All jobs, oldest first. Folders that cannot be read are skipped.
    pub fn list_jobs(&self) -> Result<Vec<(JobDir, Job)>> {
        let mut jobs = Vec::new();
        let Ok(entries) = fs::read_dir(self.jobs_dir()) else {
            return Ok(jobs);
        };
        for entry in entries.flatten() {
            let dir = self.job(&entry.file_name().to_string_lossy());
            if let Ok(job) = dir.load_job() {
                jobs.push((dir, job));
            }
        }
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
    pub fn pid_file(&self) -> PathBuf {
        self.root.join("worker.pid")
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

    /// True when a worker process holds the lock of this job.
    pub fn is_running(&self) -> bool {
        match try_lock(&self.worker_lock()) {
            Ok(Some(_guard)) => false,
            Ok(None) => true,
            Err(_) => false,
        }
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
    let full = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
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
