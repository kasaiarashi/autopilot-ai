//! The safeguards of a project (`[policy]` in a config file). They can run commands and change the
//! environment of every process, so a project's policy counts only after the user trusted it.

use super::{Home, PhaseRules, Project, Rule, lock, normalized, read_json, write_json};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    /// Rules that every session of every job gets.
    pub rules: Vec<Rule>,
    /// Rules for the sessions of one phase.
    pub phase_rules: PhaseRules,
    /// Files that sessions must not change. `*` stays within a folder, `**` crosses folders.
    pub protected: Vec<String>,
    /// Environment variables that no session or command gets. A name may end in `*`.
    pub env_remove: Vec<String>,
    /// Environment variables that every session and command gets.
    pub env: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewGate>,
    pub hooks: PolicyHooks,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perforce: Option<PerforcePolicy>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PerforcePolicy {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_submit: Option<BeforeSubmit>,
}

/// A command that changes some files in each changelist just before it is submitted, such as a version
/// bump. The files are opened only then, so that a delivery that waits does not keep them from others.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeforeSubmit {
    pub command: String,
    /// The files that the command changes, from the project folder. It must change no others.
    pub files: Vec<String>,
}

impl Policy {
    /// True when the worker must watch what the tasks change.
    pub fn guards(&self) -> bool {
        !self.protected.is_empty() || self.review.is_some() || self.hooks.deliver.is_some()
    }
}

/// A second agent, which did not do the work, must approve changes to these files before delivery.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReviewGate {
    /// The files whose change needs a review. `**` means every change.
    pub paths: Vec<String>,
    /// A file of the project that tells the reviewer what to reject.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PolicyHooks {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_session: Option<String>,
    /// Delivers a task that passed its checks, for example by committing and pushing. When it fails,
    /// the task is not done.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deliver: Option<String>,
}

/// The trusted text of each project's policy.
fn trusted(home: &Home) -> Result<BTreeMap<String, serde_json::Value>> {
    Ok(read_json(&home.root().join("trust.json"))?.unwrap_or_default())
}

/// The `[policy]` table of the project's own file, if it has one.
fn project_policy(project: &Project) -> Result<Option<serde_json::Value>> {
    let Ok(text) = std::fs::read_to_string(project.config_file()) else {
        return Ok(None);
    };
    let table: toml::Table = text
        .parse()
        .map_err(|_| anyhow::anyhow!("{} is not valid TOML", project.config_file().display()))?;
    table
        .get("policy")
        .map(|policy| Ok(serde_json::to_value(policy)?))
        .transpose()
}

/// Fails when the project has a policy that the user did not trust in this exact form.
pub fn require_trust(home: &Home, project: &Project) -> Result<()> {
    if project.is_home(home) {
        return Ok(());
    }
    let Some(policy) = project_policy(project)? else {
        return Ok(());
    };
    if trusted(home)?.get(&normalized(project.folder())) != Some(&policy) {
        bail!(
            "{} has a [policy] that is new or changed. It can run commands: read it, then run `autopilot trust` in the project",
            project.config_file().display()
        );
    }
    Ok(())
}

/// Trusts the project's policy as it is now. Returns it as text for the user, or `None`.
pub fn trust(home: &Home, project: &Project) -> Result<Option<String>> {
    let policy = project_policy(project)?;
    let _guard = lock(&home.root().join("trust.lock"))?;
    let mut all = trusted(home)?;
    let key = normalized(project.folder());
    match &policy {
        Some(policy) => all.insert(key, policy.clone()),
        None => all.remove(&key),
    };
    write_json(&home.root().join("trust.json"), &all)?;
    policy
        .map(|policy| Ok(serde_json::to_string_pretty(&policy)?))
        .transpose()
}
