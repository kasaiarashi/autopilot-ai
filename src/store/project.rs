//! The `.autopilot` folder of a project: its settings, its jobs and the agents' temporary files.

use super::{Config, Home, normalized, write_atomic};
use anyhow::{Context, Result};
use std::fs;
use std::path::{Path, PathBuf};

pub const DATA_FOLDER: &str = ".autopilot";

/// Everything in the folder is kept out of git. Jobs hold logs and output of agents, and a job that is
/// committed would travel to other people.
const GITIGNORE: &str =
    "# Written by autopilot. To share the settings: git add -f .autopilot/config.toml\n*\n";

const CONFIG_TEMPLATE: &str = r#"# Settings of this project for autopilot. They go over your own settings (`autopilot config show`).
# `agents`, `session`, `bots` and the Teams, Slack and ntfy addresses are allowed only in your own
# settings.

# default_agent = "claude"
# Agents that take over, in order, at a usage limit.
# fallback_agents = ["agy", "cursor"]

# In a Perforce workspace: "submit" (the default), "changelist" (leave it pending) or "off".
# perforce = "changelist"
# Sessions go on while the server is down or the login has expired (default true).
# perforce_offline = false
# What the check for unopened changes looks at (default ["./..."]), and how long one preview may take.
# perforce_scopes = ["Source/..."]
# perforce_check_seconds = 900

# Where the agents keep temporary files. Default: .autopilot/temp
# temp_dir = ".autopilot/temp"
# Where jobs, notes and logs are, instead of .autopilot. With it, a job writes nothing in .autopilot.
# state_dir = "Build/autopilot"
# Where git worktrees are made. Default: your autopilot home.
# worktree_dir = "../worktrees"

# [notify]
# heartbeat_minutes = 30
# desktop = true

# Safeguards for every job. They can run commands, so they count only after `autopilot trust`.
# [policy]
# rules = ["Do not commit."]
# protected = ["AGENTS.md", "docs/rules/**"]
# env_remove = ["AWS_*"]
# [policy.env]
# NO_NETWORK = "1"
# [policy.review]
# paths = ["server/**"]
# prompt = "tools/review.md"
# [policy.hooks]
# before_session = "..."
# deliver = "..."
# A step before each Perforce submit; its files are opened only then.
# [policy.perforce.before_submit]
# command = "..."
# files = ["version.txt"]

# [cleanup]
# keep_sessions = 30
# log_days = 14
# job_days = 30
# max_transcript_mb = 5
# notes_max_kb = 40   # older notes move to notes.archive.md
# temp_days = 3       # older temp files go, unless the notes name them
"#;

#[derive(Debug, Clone)]
pub struct Project {
    folder: PathBuf,
}

impl Project {
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
        }
    }

    /// The nearest folder, from `start` up, that has project data. An autopilot home does not count.
    pub fn find(home: &Home, start: &Path) -> Option<Self> {
        let usual = super::user_home()
            .ok()
            .map(|folder| folder.join(DATA_FOLDER));
        Self::search(home, usual.as_deref(), start)
    }

    /// `usual` is the `.autopilot` of the user's home folder. It is no project even when
    /// `AUTOPILOT_HOME` names another folder: temporary folders, among others, lie below it. A folder
    /// that holds a list of jobs is somebody's autopilot home too. This only reads.
    fn search(home: &Home, usual: Option<&Path>, start: &Path) -> Option<Self> {
        let usual = usual.map(normalized);
        start.ancestors().map(Self::new).find(|project| {
            let data = project.data();
            data.is_dir()
                && !project.is_home(home)
                && !data.join("registry.json").is_file()
                && usual.as_deref() != Some(normalized(&data).as_str())
        })
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    pub fn data(&self) -> PathBuf {
        self.folder.join(DATA_FOLDER)
    }

    pub fn config_file(&self) -> PathBuf {
        self.data().join("config.toml")
    }

    pub fn jobs_dir(&self) -> PathBuf {
        self.data().join("jobs")
    }

    pub fn temp_dir(&self) -> PathBuf {
        self.data().join("temp")
    }

    /// True when this project's data folder is the autopilot home itself (the project is the user's home
    /// folder).
    pub fn is_home(&self, home: &Home) -> bool {
        normalized(&self.data()) == normalized(home.root())
    }

    /// A path from the settings: relative paths start at the project folder.
    pub fn resolve(&self, path: &Path) -> PathBuf {
        let joined = self.folder.join(path);
        std::path::absolute(&joined).unwrap_or(joined)
    }

    /// Makes a state folder that takes the place of `.autopilot` for jobs, notes and logs.
    pub fn ensure_state(state: &Path) -> Result<()> {
        fs::create_dir_all(state.join("jobs"))
            .with_context(|| format!("cannot create {}", state.display()))?;
        for (name, content) in [(".gitignore", GITIGNORE), (".p4ignore", "*\n")] {
            let file = state.join(name);
            if !file.exists() {
                write_atomic(&file, content)?;
            }
        }
        Ok(())
    }

    /// Creates the folder with its settings file. Files that exist are not changed.
    pub fn ensure(&self, home: &Home) -> Result<()> {
        fs::create_dir_all(self.temp_dir())
            .with_context(|| format!("cannot create {}", self.temp_dir().display()))?;
        fs::create_dir_all(self.jobs_dir())?;
        if self.is_home(home) {
            return Ok(());
        }
        for (file, content) in [
            (self.data().join(".gitignore"), GITIGNORE),
            // Counts where the workspace's P4IGNORE names this file.
            (self.data().join(".p4ignore"), "*\n"),
            (self.config_file(), CONFIG_TEMPLATE),
        ] {
            if !file.exists() {
                write_atomic(&file, content)?;
            }
        }
        Ok(())
    }

    /// Sets one setting in the project's file, taking its value from `source`, or removes it. Only this
    /// key changes. Comments in the file are not kept.
    pub fn write_setting(&self, key: &str, source: Option<&Config>) -> Result<()> {
        let path = self.config_file();
        let text = fs::read_to_string(&path).unwrap_or_default();
        let mut table: toml::Table = text
            .parse()
            .map_err(|_| anyhow::anyhow!("{} is not valid TOML", path.display()))?;
        let name = match key {
            "notify-command" => "command".to_string(),
            _ => key.replace('-', "_"),
        };
        let section = match key {
            "heartbeat-minutes"
            | "desktop-notifications"
            | "teams-webhook"
            | "slack-webhook"
            | "ntfy-url"
            | "ntfy-token"
            | "notify-command"
            | "picture-dir" => Some("notify"),
            "keep-sessions" | "log-days" | "job-days" | "max-transcript-mb" | "notes-max-kb"
            | "temp-days" => Some("cleanup"),
            _ => None,
        };
        let value = match source {
            Some(config) => {
                let all = toml::Table::try_from(config)?;
                let from = match section {
                    Some(section) => all.get(section).and_then(toml::Value::as_table),
                    None => Some(&all),
                };
                from.and_then(|t| t.get(&name)).cloned()
            }
            None => None,
        };
        let target = match section {
            Some(section) => table
                .entry(section)
                .or_insert_with(|| toml::Value::Table(Default::default()))
                .as_table_mut()
                .with_context(|| format!("`{section}` is not a table in {}", path.display()))?,
            None => &mut table,
        };
        match value {
            Some(value) => target.insert(name, value),
            None => target.remove(&name),
        };
        write_atomic(&path, &toml::to_string_pretty(&table)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_autopilot_home_is_not_a_project() {
        let root = tempfile::tempdir().unwrap();
        let user = root.path().join("user");
        let usual = user.join(DATA_FOLDER);
        let other = user.join("second");
        let project = other.join("app");
        let start = project.join("src");
        for folder in [&usual, &other.join(DATA_FOLDER), &start] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::write(other.join(DATA_FOLDER).join("registry.json"), "{}").unwrap();
        let home = Home::new(root.path().join("elsewhere"));
        let find = || Project::search(&home, Some(&usual), &start);
        // Neither the user's usual folder nor another home is found. What lies above the test's own
        // folder is not this test's business.
        assert!(find().is_none_or(|found| !found.folder().starts_with(root.path())));
        fs::create_dir_all(project.join(DATA_FOLDER)).unwrap();
        assert_eq!(find().unwrap().folder(), project);
    }
}
