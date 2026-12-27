use super::{Delivery, Home, Policy, Project, normalized, write_atomic};
use crate::agents::AgentOverride;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

/// The settings: the user's `config.toml`, with the project's `.autopilot/config.toml` over it. Webhook
/// URLs are secrets: they belong in the user's file and never go into a job folder.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// The agent for jobs that name none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_agent: Option<String>,
    /// The orchestrator of jobs that name none, as `agent` or `agent/model`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orchestrator: Option<String>,
    /// A job that would stop for your input first asks another model to decide its blocked tasks. Unset:
    /// on. `false` leaves them to you.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_decide: Option<bool>,
    /// Agents that take over, in order, when a job's agent is at its usage limit and the job names no fallback.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub fallback_agents: Vec<String>,
    /// Where the sessions keep temporary files, instead of `.autopilot/temp`. A relative path starts at the
    /// project folder. Each job gets its own folder in it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temp_dir: Option<String>,
    /// Where jobs, notes and logs are, instead of `.autopilot`. A relative path starts at the project
    /// folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state_dir: Option<String>,
    /// What autopilot does with finished tasks in Perforce. Unset: `submit` when the project is in a
    /// Perforce workspace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perforce: Option<Delivery>,
    /// Sessions of a Perforce job go on while the server does not answer or needs a login, and their
    /// files go into changelists when it is back. Unset: on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perforce_offline: Option<bool>,
    /// What the check for unopened changes looks at, as `p4` file arguments from the project folder.
    /// Unset: `./...`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub perforce_scopes: Vec<String>,
    /// How long one preview of that check may take. Unset: 900.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub perforce_check_seconds: Option<u64>,
    /// Where job and lane worktrees are made, instead of the autopilot home.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree_dir: Option<String>,
    /// The session that the startup entry opens. Only your own settings may set it.
    #[serde(skip_serializing_if = "SessionConfig::is_empty")]
    pub session: SessionConfig,
    pub notify: NotifyConfig,
    /// The chat bots, and which one each project uses. Only your own settings may set them.
    #[serde(skip_serializing_if = "BotsConfig::is_empty")]
    pub bots: BotsConfig,
    /// The team board.
    pub team: TeamConfig,
    /// The safeguards. A project's own are used only after `autopilot trust`.
    pub policy: Policy,
    pub cleanup: CleanupConfig,
    pub worker: WorkerTiming,
    /// Install a newer release by itself, at most once a day, before a command runs. Only your own
    /// settings may set it: a project must not change the program.
    pub auto_update: bool,
    /// Run everything that a worker starts at low CPU and GPU priority (Windows).
    pub low_priority: bool,
    /// Only your own settings may set it: it is a secret, and it spends money.
    #[serde(skip_serializing_if = "ClaudeApi::is_empty")]
    pub claude_api: ClaudeApi,
    /// Changes to built-in agents, and user-defined agents.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub agents: BTreeMap<String, AgentOverride>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TeamConfig {
    /// Hours between the lead's summaries for the team. Unset: 4. 0: none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub digest_hours: Option<u64>,
}

/// Set in the sessions of the orchestrator.
pub const ORCHESTRATOR_VARIABLE: &str = "AUTOPILOT_ORCHESTRATOR";
/// The value of that variable in a session that decides blocked tasks: it may open them again.
pub const DECIDER_VALUE: &str = "decide";

pub const CLAUDE: &str = "claude";
/// Claude Code with an API key. It goes ahead of `claude` wherever that agent would run.
pub const CLAUDE_API: &str = "claude-api";

/// The API key that `claude-api` sessions get, such as one that spends a plan's monthly API credit.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ClaudeApi {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// A command whose output is the key.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_command: Option<String>,
}

impl ClaudeApi {
    pub fn is_set(&self) -> bool {
        self.key.is_some() || self.key_command.is_some()
    }

    fn is_empty(&self) -> bool {
        !self.is_set()
    }
}

/// Which permissions a startup session asks for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Permissions {
    /// As the user's own Claude Code settings say.
    #[default]
    Usual,
    /// Claude Code's auto mode, which checks each action itself and stops risky ones.
    Auto,
    /// None.
    Skip,
}

/// The permissions of the startup sessions. Whoever controls a session without them can run any command
/// on the computer, so the choice for one project is kept here too, not in the project's own file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionConfig {
    /// For every project that has no entry of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Permissions>,
    /// By project folder.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub projects: BTreeMap<String, Permissions>,
}

impl SessionConfig {
    fn is_empty(&self) -> bool {
        self.permissions.is_none() && self.projects.is_empty()
    }

    /// What the session of a project folder asks for.
    pub fn for_folder(&self, folder: &Path) -> Permissions {
        let wanted = normalized(folder);
        self.projects
            .iter()
            .find(|(name, _)| normalized(Path::new(name)) == wanted)
            .map(|(_, permissions)| *permissions)
            .or(self.permissions)
            .unwrap_or_default()
    }

    /// Sets or removes the choice for one project folder.
    pub fn set_folder(&mut self, folder: &Path, permissions: Option<Permissions>) {
        let wanted = normalized(folder);
        self.projects
            .retain(|name, _| normalized(Path::new(name)) != wanted);
        if let Some(permissions) = permissions {
            let name = folder.display().to_string().replace('\\', "/");
            self.projects.insert(name, permissions);
        }
    }
}

/// What a secret of a bot may be named in the environment. No session or command gets a variable that
/// starts with it.
pub const BOT_VARIABLES: &str = "AUTOPILOT_BOT_";

/// Stands for "no bot" where a bot is chosen.
pub const NO_BOT: &str = "none";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BotKind {
    /// An Azure Bot that is installed in the team.
    Teams,
    /// A Slack app with a bot token.
    Slack,
}

/// A bot's account. Several projects can share one, each with a channel of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bot {
    pub kind: BotKind,
    /// Where the notes go, when a choice of this bot names no other channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// The client secret (Teams) or the bot token (Slack).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    /// The environment variable that holds the secret instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_env: Option<String>,
    /// A command whose output is the secret, such as `sops decrypt --extract ...`. It goes before the
    /// variable and the setting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_command: Option<String>,
    /// Teams: the directory (tenant) id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<String>,
    /// Teams: the bot's application (client) id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    /// Where messages are sent, instead of the public service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_url: Option<String>,
    /// Teams: where the bot signs in, instead of the public service.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_url: Option<String>,
    /// Teams: where the pictures of notes go. Without it, notes have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<Storage>,
}

/// A private Azure Blob container.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    pub account: String,
    pub container: String,
    /// The account key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// The environment variable that holds the key instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_env: Option<String>,
    /// A command whose output is the key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_command: Option<String>,
    /// The address of the blob service, instead of the account's public one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// How long the link to a picture works.
    #[serde(default = "Storage::usual_link_days")]
    pub link_days: u32,
}

impl Storage {
    pub fn usual_link_days() -> u32 {
        30
    }
}

/// A choice of a bot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BotChoice {
    /// A bot's name, or `none`.
    pub bot: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    /// Teams: where the pictures go, instead of the bot's own storage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<Storage>,
}

/// What the user said about the setup file of a project: the hash of the file, so that a changed file is
/// asked about again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetupRecord {
    pub hash: String,
    pub approved: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BotsConfig {
    /// For every project that has no choice of its own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<BotChoice>,
    /// By project folder.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub projects: BTreeMap<String, BotChoice>,
    /// By name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub list: BTreeMap<String, Bot>,
    /// By project folder: the setup file that the user approved or turned down.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub setups: BTreeMap<String, SetupRecord>,
}

impl BotsConfig {
    fn is_empty(&self) -> bool {
        self.default.is_none()
            && self.projects.is_empty()
            && self.list.is_empty()
            && self.setups.is_empty()
    }

    /// The choice that counts for a project folder.
    pub fn choice(&self, folder: &Path) -> Option<&BotChoice> {
        let wanted = normalized(folder);
        self.projects
            .iter()
            .find(|(name, _)| normalized(Path::new(name)) == wanted)
            .map(|(_, choice)| choice)
            .or(self.default.as_ref())
    }

    /// Sets or removes the choice of one project folder.
    pub fn set_folder(&mut self, folder: &Path, choice: Option<BotChoice>) {
        let wanted = normalized(folder);
        self.projects
            .retain(|name, _| normalized(Path::new(name)) != wanted);
        if let Some(choice) = choice {
            let name = folder.display().to_string().replace('\\', "/");
            self.projects.insert(name, choice);
        }
    }

    /// What the user said about the setup file of a project folder.
    pub fn setup_for(&self, folder: &Path) -> Option<&SetupRecord> {
        let wanted = normalized(folder);
        self.setups
            .iter()
            .find(|(name, _)| normalized(Path::new(name)) == wanted)
            .map(|(_, record)| record)
    }

    pub fn set_setup(&mut self, folder: &Path, record: SetupRecord) {
        let wanted = normalized(folder);
        self.setups
            .retain(|name, _| normalized(Path::new(name)) != wanted);
        let name = folder.display().to_string().replace('\\', "/");
        self.setups.insert(name, record);
    }

    /// Where a bot is chosen.
    pub fn users(&self, name: &str) -> Vec<String> {
        self.default
            .iter()
            .filter(|choice| choice.bot == name)
            .map(|_| "the default".to_string())
            .chain(
                self.projects
                    .iter()
                    .filter(|(_, choice)| choice.bot == name)
                    .map(|(folder, _)| folder.clone()),
            )
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NotifyConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub teams_webhook: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slack_webhook: Option<String>,
    /// An ntfy topic URL, such as https://ntfy.sh/my-secret-topic.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ntfy_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ntfy_token: Option<String>,
    /// Minutes between "still working" notes. 0 turns them off.
    pub heartbeat_minutes: u64,
    /// A command of your own that sends each note. It reads the file that `AUTOPILOT_NOTE_FILE` names.
    /// Only your own settings may set it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    /// Where sessions put proof pictures for the command, from the project folder. Unset: `pictures` in
    /// the job's temp folder.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub picture_dir: Option<String>,
    /// Pictures go out at most this often.
    pub picture_hours: u64,
    pub max_pictures: u32,
    /// A pop-up on this computer when a task is blocked, a job needs you or fails, or an agent reaches a usage limit.
    pub desktop: bool,
}

impl Default for NotifyConfig {
    fn default() -> Self {
        Self {
            teams_webhook: None,
            slack_webhook: None,
            ntfy_url: None,
            ntfy_token: None,
            heartbeat_minutes: 30,
            command: None,
            picture_dir: None,
            picture_hours: 4,
            max_pictures: 2,
            desktop: true,
        }
    }
}

/// How long logs and finished jobs are kept. 0 turns a rule off.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CleanupConfig {
    /// Sessions of one job whose logs are kept.
    pub keep_sessions: usize,
    /// Session logs older than this are deleted.
    pub log_days: u64,
    /// Completed jobs older than this are deleted.
    pub job_days: u64,
    /// The size at which a session transcript starts over. One older part is kept.
    pub max_transcript_mb: u64,
    /// Between sessions, older notes move to `notes.archive.md` when the notes grow past this. 40 is a
    /// good size.
    pub notes_max_kb: u64,
    /// Between sessions, files of a job's temp folder older than this are deleted, unless the notes
    /// name them.
    pub temp_days: u64,
}

impl Default for CleanupConfig {
    fn default() -> Self {
        Self {
            keep_sessions: 30,
            log_days: 14,
            job_days: 30,
            max_transcript_mb: 5,
            notes_max_kb: 0,
            temp_days: 0,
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
    /// The user's own settings.
    pub fn load(home: &Home) -> Result<Self> {
        let path = home.config_file();
        let Some((text, _)) = read_table(&path)? else {
            return Ok(Self::default());
        };
        // Read from the text, so that an error names its line.
        toml::from_str(&text).map_err(|error| invalid(&path, &text, &error))
    }

    /// The user's settings with the project's over them.
    pub fn for_project(home: &Home, project: &Project) -> Result<Self> {
        let user = Self::load(home)?;
        // A project that is the user's home folder shares its folder with the autopilot home.
        if project.is_home(home) {
            return Ok(user);
        }
        let path = project.config_file();
        let Some((text, table)) = read_table(&path)? else {
            return Ok(user);
        };
        refuse_user_only(&path, &table)?;
        // Checks the names and types in the project file by itself, for a clear message.
        toml::from_str::<Self>(&text).map_err(|error| invalid(&path, &text, &error))?;
        let mut merged = toml::Table::try_from(&user)?;
        merge(&mut merged, table);
        merged
            .try_into()
            .map_err(|error: toml::de::Error| anyhow::anyhow!("{}: {error}", path.display()))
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

/// What only the user's own file may set. A project file can arrive with a cloned repository: it must not
/// choose programs to run, or send notes to a stranger.
const USER_ONLY_NOTIFY: [&str; 5] = [
    "teams_webhook",
    "slack_webhook",
    "ntfy_url",
    "ntfy_token",
    "command",
];

fn refuse_user_only(path: &Path, table: &toml::Table) -> Result<()> {
    let secret = table
        .get("notify")
        .and_then(toml::Value::as_table)
        .and_then(|notify| {
            USER_ONLY_NOTIFY
                .iter()
                .find(|key| notify.contains_key(**key))
        });
    // A folder of pictures that a project names stays in the project: pictures leave this computer.
    let pictures = table
        .get("notify")
        .and_then(|notify| notify.get("picture_dir"))
        .and_then(toml::Value::as_str);
    if let Some(folder) = pictures {
        let folder = Path::new(folder);
        let outside = folder.is_absolute()
            || folder
                .components()
                .any(|c| !matches!(c, std::path::Component::Normal(_)));
        if outside {
            bail!(
                "{}: `notify.picture_dir` of a project must be a folder inside it",
                path.display()
            );
        }
    }
    let found = if let Some(key) = ["agents", "claude_api", "session", "bots", "auto_update"]
        .iter()
        .find(|key| table.contains_key(**key))
    {
        Some(key.to_string())
    } else {
        secret.map(|key| format!("notify.{key}"))
    };
    if let Some(key) = found {
        bail!(
            "{}: `{key}` is allowed only in your own config (`autopilot config set` without --project)",
            path.display()
        );
    }
    Ok(())
}

fn merge(into: &mut toml::Table, from: toml::Table) {
    for (key, value) in from {
        match (into.get_mut(&key), value) {
            (Some(toml::Value::Table(old)), toml::Value::Table(new)) => merge(old, new),
            (_, value) => {
                into.insert(key, value);
            }
        }
    }
}

/// `None` when the file does not exist.
fn read_table(path: &Path) -> Result<Option<(String, toml::Table)>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot read {}", path.display()));
        }
    };
    let table = text
        .parse::<toml::Table>()
        .map_err(|error| invalid(path, &text, &error))?;
    Ok(Some((text, table)))
}

// The parser's message quotes the line it failed on, which can hold a webhook URL: report only the position.
fn invalid(path: &Path, text: &str, error: &toml::de::Error) -> anyhow::Error {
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
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_session_permissions_of_a_project_go_over_the_general_ones() {
        let root = tempfile::tempdir().unwrap();
        let (one, two) = (root.path().join("one"), root.path().join("two"));
        let mut session = SessionConfig::default();
        assert_eq!(session.for_folder(&one), Permissions::Usual);
        session.set_folder(&one, Some(Permissions::Skip));
        session.permissions = Some(Permissions::Auto);
        assert_eq!(session.for_folder(&one), Permissions::Skip);
        assert_eq!(session.for_folder(&two), Permissions::Auto);
        let config = Config {
            session: session.clone(),
            ..Default::default()
        };
        let read: Config = toml::from_str(&toml::to_string_pretty(&config).unwrap()).unwrap();
        assert_eq!(read.session.for_folder(&one), Permissions::Skip);
        session.set_folder(&one, None);
        assert_eq!(session.for_folder(&one), Permissions::Auto);
    }

    #[test]
    fn the_bot_of_a_project_goes_over_the_default_one() {
        let root = tempfile::tempdir().unwrap();
        let (one, two) = (root.path().join("one"), root.path().join("two"));
        let choose = |bot: &str| BotChoice {
            bot: bot.into(),
            channel: None,
            storage: None,
        };
        let mut bots = BotsConfig {
            default: Some(choose("shared")),
            ..Default::default()
        };
        bots.set_folder(&one, Some(choose(NO_BOT)));
        assert_eq!(bots.choice(&one).unwrap().bot, NO_BOT);
        assert_eq!(bots.choice(&two).unwrap().bot, "shared");
        let config = Config {
            bots: bots.clone(),
            ..Default::default()
        };
        let read: Config = toml::from_str(&toml::to_string_pretty(&config).unwrap()).unwrap();
        assert_eq!(read.bots.choice(&one).unwrap().bot, NO_BOT);
        bots.set_folder(&one, None);
        assert_eq!(bots.choice(&one).unwrap().bot, "shared");
        assert_eq!(bots.users("shared"), ["the default"]);
    }

    #[test]
    fn an_approved_setup_file_is_remembered_by_folder_and_hash() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("app");
        let mut bots = BotsConfig::default();
        assert!(bots.setup_for(&folder).is_none());
        let record = |hash: &str, approved| SetupRecord {
            hash: hash.into(),
            approved,
        };
        bots.set_setup(&folder, record("aa", true));
        bots.set_setup(&folder, record("bb", false));
        assert_eq!(bots.setups.len(), 1);
        assert_eq!(bots.setup_for(&folder), Some(&record("bb", false)));
        let config = Config {
            bots,
            ..Default::default()
        };
        let read: Config = toml::from_str(&toml::to_string_pretty(&config).unwrap()).unwrap();
        assert_eq!(read.bots.setup_for(&folder), Some(&record("bb", false)));
    }

    #[test]
    fn a_project_file_cannot_set_or_choose_a_bot() {
        let table = "[bots.default]\nbot = \"mine\"\n".parse().unwrap();
        assert!(refuse_user_only(Path::new("config.toml"), &table).is_err());
    }

    #[test]
    fn a_project_file_cannot_turn_permissions_off() {
        let table = "[session]\npermissions = \"skip\"\n".parse().unwrap();
        assert!(refuse_user_only(Path::new("config.toml"), &table).is_err());
    }
}
