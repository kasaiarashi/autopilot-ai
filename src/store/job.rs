use serde::{Deserialize, Serialize};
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
    pub workdir: PathBuf,
    pub created: String,
    #[serde(default)]
    pub roles: Roles,
    /// Agents to use, in order, while the chosen agent is at its usage limit.
    #[serde(default)]
    pub fallback: Vec<Role>,
    /// Extra rules for every session.
    #[serde(default)]
    pub rules: Vec<String>,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default)]
    pub hooks: Hooks,
    /// A shell command that must pass before the job counts as complete.
    #[serde(default)]
    pub verify: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Role {
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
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
    pub max_sessions: u32,
    /// Hours of worker run time, summed over restarts. Waiting for a usage limit counts.
    pub max_hours: f64,
    pub session_minutes: u64,
    /// Sessions that may fail on one task before it is blocked.
    pub max_attempts: u32,
    pub max_review_rounds: u32,
    /// Sessions in a row without a finished task before the worker gives up.
    pub max_no_progress: u32,
    pub verify_minutes: u64,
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
        }
    }
}

/// Shell commands that run in the working directory. They carry project steps such as version control.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hooks {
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
}
