use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// What the user asked for. Written once, when the job is created.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub title: String,
    /// What the user wants, in full.
    pub goal: String,
    /// How a reviewer can tell that the goal is met.
    pub acceptance: String,
    /// Where the sessions of the main lane work: the project folder, or its place in the job's worktree.
    pub workdir: PathBuf,
    /// The folder the user created the job in. Empty in jobs of version 0.1.
    #[serde(default)]
    pub project: PathBuf,
    /// Set when the job works in its own git worktree.
    #[serde(default)]
    pub worktree: Option<Worktree>,
    /// The folder for the sessions' temporary files.
    pub temp: PathBuf,
    /// How finished tasks are delivered to Perforce.
    #[serde(default)]
    pub perforce: Delivery,
    /// What happens to a task when its agent reaches a usage limit.
    #[serde(default)]
    pub on_limit: OnLimit,
    pub created: String,
    #[serde(default)]
    pub roles: Roles,
    /// The orchestrator of this job, as `agent` or `agent/model`, or `off`. Unset: the one of the settings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<String>,
    /// Whether blocked tasks are decided by another model before the job stops for the user. Unset: the
    /// setting of the same name, which is on unless it says otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_decide: Option<bool>,
    /// Agents to use, in order, while the chosen agent is at its usage limit.
    #[serde(default)]
    pub fallback: Vec<Role>,
    /// Extra rules for every session.
    #[serde(default)]
    pub rules: Vec<Rule>,
    /// Extra rules for the sessions of one phase.
    #[serde(default)]
    pub phase_rules: PhaseRules,
    /// Set for a job that waits for new tasks when its queue is empty, and never completes.
    #[serde(default)]
    pub standing: Option<Standing>,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub hooks: Hooks,
    /// A shell command that must pass before the job counts as complete.
    #[serde(default)]
    pub verify: Option<String>,
    /// Set for a board worker's job: each finished task goes to trunk of the project's repository, and the
    /// worktree starts each task from the newest trunk.
    #[serde(default)]
    pub board: Option<crate::board::Link>,
}

/// Turns the orchestrator off for a job, over the settings.
pub const NO_ORCHESTRATOR: &str = "off";

/// Splits `agent` or `agent/model`.
pub fn agent_and_model(value: &str) -> (String, Option<String>) {
    match value.split_once('/') {
        Some((agent, model)) => (agent.to_string(), Some(model.to_string())),
        None => (value.to_string(), None),
    }
}

impl Job {
    /// The agent and model that plan, check each finished task and review. `None`: no orchestrator.
    pub fn orchestrator(&self, config: &super::Config) -> Option<(String, Option<String>)> {
        let value = self
            .orchestrator
            .as_ref()
            .or(config.orchestrator.as_ref())?;
        (value != NO_ORCHESTRATOR).then(|| agent_and_model(value))
    }

    /// Another model decides blocked tasks, so that the job does not stop to ask the user.
    pub fn auto_decide(&self, config: &super::Config) -> bool {
        self.auto_decide.or(config.auto_decide).unwrap_or(true)
    }

    pub fn project(&self) -> &PathBuf {
        if self.project.as_os_str().is_empty() {
            &self.workdir
        } else {
            &self.project
        }
    }
}

/// A rule of the sessions: a sentence, or a file of the project that is read for every session, so that
/// a change to it counts without a new job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Rule {
    Text(String),
    File(RuleFile),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuleFile {
    /// From the project folder.
    pub file: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PhaseRules {
    pub plan: Vec<Rule>,
    pub work: Vec<Rule>,
    pub review: Vec<Rule>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Standing {
    /// Review the goal each time the queue runs empty after finished work. The job goes on whatever the
    /// review says.
    pub review: bool,
}

/// The job's own git worktree. The worker commits there after each task.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Worktree {
    /// The repository that the user works in.
    pub repo: PathBuf,
    pub root: PathBuf,
    pub branch: String,
    /// The path of the project folder inside the repository.
    #[serde(default)]
    pub subdir: PathBuf,
    /// Keep the worktree when the job is complete. The branch is always kept.
    #[serde(default)]
    pub keep: bool,
}

/// What autopilot does in Perforce with the files that a task changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    /// The project is not in Perforce, or the sessions must not use it.
    #[default]
    Off,
    /// A numbered changelist per task, left pending for the user.
    Changelist,
    /// A numbered changelist per task, submitted by the worker once the work is verified.
    Submit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnLimit {
    /// Another agent of the fallback list takes the task over.
    #[default]
    Reassign,
    /// The task waits for its own agent.
    Wait,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Role {
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// How long a session of this phase may take, over `limits.session_minutes`.
    #[serde(default)]
    pub session_minutes: Option<u64>,
}

/// The agent and model of each kind of session. A missing value comes from `default`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Roles {
    pub default: Role,
    pub plan: Role,
    pub work: Role,
    pub review: Role,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Sessions of one start of the worker. "unlimited" for no limit.
    #[serde(with = "unlimited_sessions")]
    pub max_sessions: u32,
    /// Hours of one start of the worker. Waiting counts. "unlimited" for no limit.
    #[serde(with = "unlimited_hours")]
    pub max_hours: f64,
    pub session_minutes: u64,
    /// Sessions that may fail on one task before it is blocked.
    pub max_attempts: u32,
    pub max_review_rounds: u32,
    /// Sessions in a row without a finished task before the worker gives up.
    pub max_no_progress: u32,
    pub verify_minutes: u64,
    /// Sessions that may run at the same time, each in a different lane.
    pub max_parallel: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_sessions: 50,
            max_hours: 24.0,
            session_minutes: 60,
            max_attempts: 3,
            max_review_rounds: 3,
            max_no_progress: 5,
            verify_minutes: 30,
            max_parallel: 4,
        }
    }
}

const UNLIMITED: &str = "unlimited";

#[derive(Deserialize)]
#[serde(untagged)]
enum NumberOrWord<T> {
    Number(T),
    Word(String),
}

fn unlimited<'de, T, D>(deserializer: D, without: T) -> Result<T, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    match NumberOrWord::<T>::deserialize(deserializer)? {
        NumberOrWord::Number(number) => Ok(number),
        NumberOrWord::Word(word) if word == UNLIMITED => Ok(without),
        NumberOrWord::Word(word) => Err(serde::de::Error::custom(format!(
            "give a number or \"{UNLIMITED}\", not \"{word}\""
        ))),
    }
}

mod unlimited_sessions {
    pub fn serialize<S: serde::Serializer>(value: &u32, serializer: S) -> Result<S::Ok, S::Error> {
        if *value == u32::MAX {
            serializer.serialize_str(super::UNLIMITED)
        } else {
            serializer.serialize_u32(*value)
        }
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u32, D::Error> {
        super::unlimited(d, u32::MAX)
    }
}

mod unlimited_hours {
    pub fn serialize<S: serde::Serializer>(value: &f64, serializer: S) -> Result<S::Ok, S::Error> {
        if value.is_infinite() {
            serializer.serialize_str(super::UNLIMITED)
        } else {
            serializer.serialize_f64(*value)
        }
    }

    pub fn deserialize<'de, D: serde::Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        super::unlimited(d, f64::INFINITY)
    }
}

/// Shell commands that run in the working directory. They carry project steps such as version control.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hooks {
    /// Runs in each new worktree, for example to install dependencies.
    pub worktree_setup: Option<String>,
    pub before_session: Option<String>,
    pub after_task: Option<String>,
    pub after_job: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    #[default]
    Created,
    Running,
    Waiting,
    Paused,
    Stopped,
    Completed,
    /// Only the user can move the job on: every remaining task is blocked.
    NeedsInput,
    Failed,
}

impl JobStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Running => "running",
            Self::Waiting => "waiting",
            Self::Paused => "paused",
            Self::Stopped => "stopped",
            Self::Completed => "completed",
            Self::NeedsInput => "needs input",
            Self::Failed => "failed",
        }
    }
}

/// How far the job is. Only the worker writes it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct JobState {
    pub status: JobStatus,
    pub sessions: u32,
    pub review_rounds: u32,
    pub no_progress: u32,
    pub run_seconds: u64,
    pub current: String,
    pub summary: String,
    pub updated: String,
    /// The sessions that run now.
    pub running: Vec<RunningSession>,
    /// The worktrees of the side lanes that exist.
    pub lanes: BTreeMap<String, LaneState>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunningSession {
    pub number: u32,
    /// Empty for the review.
    pub task: String,
    pub lane: String,
    pub agent: String,
    pub model: Option<String>,
    pub label: String,
    /// Unix time in seconds.
    pub started: i64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct LaneState {
    pub root: PathBuf,
    pub branch: String,
    /// The task that resolves a merge conflict of this lane.
    pub conflict_task: Option<String>,
}
