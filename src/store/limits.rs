//! Usage limits of the agents (`limits.json`). All workers share them: when one job runs into a limit, the
//! others do not try the same agent.

use super::{Home, lock, read_json, write_json};
use anyhow::Result;
use chrono::{DateTime, Local};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentLimit {
    pub until: DateTime<Local>,
    pub reason: String,
}

pub struct SharedLimits {
    path: PathBuf,
}

impl SharedLimits {
    pub fn new(home: &Home) -> Self {
        Self {
            path: home.root().join("limits.json"),
        }
    }

    /// The limits that still hold.
    pub fn active(&self) -> Result<BTreeMap<String, AgentLimit>> {
        let mut limits: BTreeMap<String, AgentLimit> = read_json(&self.path)?.unwrap_or_default();
        let now = Local::now();
        limits.retain(|_, limit| limit.until > now);
        Ok(limits)
    }

    pub fn set(&self, agent: &str, limit: AgentLimit) -> Result<()> {
        self.change(|limits| {
            limits.insert(agent.to_string(), limit);
        })
    }

    /// Forgets one agent's limit, or all limits.
    pub fn clear(&self, agent: Option<&str>) -> Result<()> {
        self.change(|limits| match agent {
            Some(agent) => {
                limits.remove(agent);
            }
            None => limits.clear(),
        })
    }

    fn change(&self, change: impl FnOnce(&mut BTreeMap<String, AgentLimit>)) -> Result<()> {
        let _guard = lock(&self.path.with_extension("lock"))?;
        let mut limits = self.active()?;
        change(&mut limits);
        write_json(&self.path, &limits)
    }
}
