use super::{Home, write_atomic};
use crate::agents::AgentOverride;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The user's settings (`config.toml`). Webhook URLs are secrets: they stay here and never go into a job folder.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The agent for jobs that name none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_agent: Option<String>,
    pub notify: NotifyConfig,
    pub worker: WorkerTiming,
    /// Changes to built-in agents, and user-defined agents.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, AgentOverride>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teams_webhook: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slack_webhook: Option<String>,
    /// Minutes between "still working" notes. 0 turns them off.
    pub heartbeat_minutes: u64,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            teams_webhook: None,
            slack_webhook: None,
            heartbeat_minutes: 30,
        }
    }
}

/// Timing of the worker loop.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WorkerTiming {
    pub poll_millis: u64,
    /// A session that fails faster than this is retried with a growing delay.
    pub fast_failure_seconds: u64,
    pub backoff_start_seconds: u64,
    pub backoff_max_seconds: u64,
    /// The wait after a usage limit message that names no reset time.
    pub limit_cooldown_seconds: u64,
    pub limit_max_wait_hours: u64,
}

impl Default for WorkerTiming {
    fn default() -> Self {
        Self {
            poll_millis: 2000,
            fast_failure_seconds: 90,
            backoff_start_seconds: 60,
            backoff_max_seconds: 1800,
            limit_cooldown_seconds: 1800,
            limit_max_wait_hours: 8,
        }
    }
}

impl Config {
    pub fn load(home: &Home) -> Result<Self> {
        let path = home.config_file();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", path.display()));
            }
        };
        // The parser's message quotes the line it failed on, which can hold a webhook URL: report only the position.
        toml::from_str(&text).map_err(|error: toml::de::Error| {
            let line = error
                .span()
                .map(|span| text[..span.start.min(text.len())].lines().count().max(1));
            anyhow::anyhow!(
                "{} is not valid{}: {}",
                path.display(),
                line.map(|line| format!(" near line {line}"))
                    .unwrap_or_default(),
                error.message()
            )
        })
    }

    pub fn save(&self, home: &Home) -> Result<()> {
        let path = home.config_file();
        write_atomic(&path, &toml::to_string_pretty(self)?)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }
}
