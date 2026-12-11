//! The Claude Code session of a project, which the startup entry opens in a terminal with Remote
//! Control on, so that it can be used from a phone. A project has one session. Its name is made once,
//! and it is resumed by its id: names can look alike, ids cannot.
//!
//! The id changes inside Claude Code (`/clear`, `/resume`), so a hook of the session notes the one in
//! use each time one starts.

use crate::agents;
use crate::say;
use crate::store::{self, Config, Home, Permissions, Project, normalized};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::hash::{BuildHasher, Hasher};
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const LONGEST_NAME: usize = 64;
/// The startup entry of Windows is short, so the key of a session is too.
const LONGEST_SLUG: usize = 20;
/// What Claude Code gives the processes that it starts. A new session must not take itself for a part
/// of the one that opened it.
const OF_ANOTHER_SESSION: [&str; 12] = [
    "CLAUDECODE",
    "CLAUDE_PID",
    "CLAUDE_EFFORT",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// What Claude Code and Remote Control show.
    pub name: String,
    /// The id of the conversation to resume.
    pub id: String,
    /// The project folder that the session works in.
    pub folder: PathBuf,
    /// What an option of `autostart` chose. Without it, the settings decide each time it opens.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<Permissions>,
}

impl Record {
    pub fn permissions(&self, home: &Home) -> Result<Permissions> {
        Ok(match self.permissions {
            Some(chosen) => chosen,
            None => Config::load(home)?.session.for_folder(&self.folder),
        })
    }
}

fn sessions(home: &Home) -> PathBuf {
    home.root().join("sessions")
}

fn record_file(home: &Home, key: &str) -> PathBuf {
    sessions(home).join(format!("{key}.json"))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A word made from the folder's name, for the session's key and its random name.
fn slug(folder: &Path) -> String {
    let name = folder
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let letters: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .take(LONGEST_SLUG)
        .collect();
    let words: Vec<&str> = letters.split('-').filter(|word| !word.is_empty()).collect();
    if words.is_empty() {
        "session".to_string()
    } else {
        words.join("-")
    }
}

/// What the startup entry names the session of a project folder by.
pub fn key(folder: &Path) -> String {
    let digest = Sha256::digest(normalized(folder).as_bytes());
    format!("{}-{}", slug(folder), hex(&digest[..3]))
}

/// A random (version 4) UUID.
fn new_id() -> String {
    // The standard library seeds each `RandomState` from the system's random numbers.
    let mut hasher = Sha256::new();
    for _ in 0..2 {
        let seed = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        hasher.update(seed.to_le_bytes());
    }
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(
        chrono::Utc::now()
            .timestamp_nanos_opt()
            .unwrap_or_default()
            .to_le_bytes(),
    );
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hasher.finalize()[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let text = hex(&bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &text[..8],
        &text[8..12],
        &text[12..16],
        &text[16..20],
        &text[20..]
    )
}

fn is_id(text: &str) -> bool {
    text.len() == 36
        && text.chars().enumerate().all(|(at, c)| {
            if matches!(at, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// The name goes through the command lines of a terminal, so it holds plain characters only.
fn check_name(name: &str) -> Result<()> {
    let plain = name
        .chars()
        .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'));
    if !plain
        || name.trim() != name
        || name.is_empty()
        || name.starts_with('-')
        || name.chars().count() > LONGEST_NAME
    {
        bail!(
            "a session name has up to {LONGEST_NAME} letters, digits, spaces, '-', '_' or '.', and does not start with '-'"
        );
    }
    Ok(())
}

pub fn load(home: &Home, key: &str) -> Result<Option<Record>> {
    let file = record_file(home, key);
    let text = match std::fs::read_to_string(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot read {}", file.display()));
        }
    };
    serde_json::from_str(&text)
        .map(Some)
        .with_context(|| format!("{} is broken", file.display()))
}

fn save(file: &Path, record: &Record) -> Result<()> {
    store::write_atomic(file, &serde_json::to_string_pretty(record)?)
}

/// The session of a project folder: the one that is there, else a new one. `fresh` gives up the one
/// that is there. Without a `name`, it keeps its name, and a new one gets a random name.
pub fn prepare(
    home: &Home,
    folder: &Path,
    name: Option<&str>,
    fresh: bool,
    permissions: Option<Permissions>,
) -> Result<(String, Record)> {
    if let Some(name) = name {
        check_name(name)?;
    }
    let key = key(folder);
    let old = if fresh { None } else { load(home, &key)? };
    let id = old.as_ref().map_or_else(new_id, |old| old.id.clone());
    let name = name
        .map(str::to_string)
        .or_else(|| old.map(|old| old.name))
        .unwrap_or_else(|| format!("{}-{}", slug(folder), &new_id()[..4]));
    let record = Record {
        name,
        id,
        folder: folder.to_path_buf(),
        permissions,
    };
    save(&record_file(home, &key), &record)?;
    Ok((key, record))
}

/// The program of the `claude` agent, which the user's settings may name.
pub fn claude(home: &Home, folder: &Path) -> Result<PathBuf> {
    let config = Config::for_project(home, &Project::new(folder))?;
    agents::find(&config, "claude")?
        .program()
        .context("Claude Code was not found on PATH (run `autopilot doctor`)")
}

/// What a terminal for the session needs on this system.
pub fn check_terminal() -> Result<()> {
    if cfg!(any(windows, target_os = "macos")) || agents::which("tmux").is_some() {
        return Ok(());
    }
    bail!("a session at logon needs tmux on Linux")
}

fn config_folder() -> Result<PathBuf> {
    Ok(
        match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|value| !value.is_empty()) {
            Some(folder) => PathBuf::from(folder),
            None => store::user_home()?.join(".claude"),
        },
    )
}

/// True when Claude Code saved a conversation with this id. It saves none before the first message.
fn saved(config: &Path, id: &str) -> bool {
    let file = format!("{id}.jsonl");
    std::fs::read_dir(config.join("projects"))
        .is_ok_and(|folders| folders.flatten().any(|f| f.path().join(&file).is_file()))
}

fn arguments(
    record: &Record,
    permissions: Permissions,
    resume: bool,
    settings: &Path,
) -> Vec<String> {
    let first = if resume { "--resume" } else { "--session-id" };
    let mut all: Vec<String> = [
        first,
        &record.id,
        "--name",
        &record.name,
        "--remote-control",
        &record.name,
        "--settings",
        &settings.to_string_lossy(),
    ]
    .map(str::to_string)
    .into();
    match permissions {
        Permissions::Usual => {}
        Permissions::Auto => all.extend(["--permission-mode".into(), "auto".into()]),
        Permissions::Skip => all.push("--dangerously-skip-permissions".into()),
    }
    all
}

/// The settings that give the session its hook.
fn settings(program: &Path, record: &Path) -> serde_json::Value {
    // Forward slashes work in the shells that run hooks, on Windows too.
    let word = |path: &Path| path.display().to_string().replace('\\', "/");
    let command = format!("\"{}\" note-session \"{}\"", word(program), word(record));
    json!({ "hooks": {
        "SessionStart": [{ "hooks": [{ "type": "command", "command": command, "timeout": 30 }] }],
    }})
}

/// Answers the hook: the conversation that starts is the one to resume next time. It prints nothing,
/// as Claude Code would give that to the model.
pub fn note(file: &Path) -> Result<()> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    note_call(file, &input)
}

fn note_call(file: &Path, input: &str) -> Result<()> {
    let call: serde_json::Value =
        serde_json::from_str(input).context("the hook input is not JSON")?;
    let id = call["session_id"].as_str().unwrap_or_default();
    if !is_id(id) {
        bail!("the hook input names no session");
    }
    let mut record: Record = serde_json::from_str(&std::fs::read_to_string(file)?)?;
    if record.id != id {
        record.id = id.to_string();
        save(file, &record)?;
    }
    Ok(())
}

/// Runs the session in this terminal, until Claude Code ends.
pub fn run(home: &Home, key: &str) -> Result<()> {
    let result = run_once(home, key);
    // A window that closes at once would take the reason with it.
    if let Err(error) = &result
        && std::io::stdin().is_terminal()
    {
        say!("{error:#}");
        say!("Press Enter to close.");
        let _ = std::io::stdin().read_line(&mut String::new());
    }
    result
}

fn run_once(home: &Home, key: &str) -> Result<()> {
    // Two terminals on one conversation would write over each other.
    let Some(_lock) = store::try_lock(&sessions(home).join(format!("{key}.lock")))? else {
        say!("This session is open already.");
        return Ok(());
    };
    let record = load(home, key)?
        .with_context(|| format!("there is no session '{key}' (run `autopilot autostart`)"))?;
    if !record.folder.is_dir() {
        bail!("the folder {} does not exist", record.folder.display());
    }
    let program = claude(home, &record.folder)?;
    let hooks = sessions(home).join(format!("{key}.settings.json"));
    let me = std::env::current_exe()?;
    store::write_atomic(
        &hooks,
        &serde_json::to_string_pretty(&settings(&me, &record_file(home, key)))?,
    )?;
    let resume = saved(&config_folder()?, &record.id);
    let permissions = record.permissions(home)?;
    let mut command = Command::new(&program);
    command
        .args(arguments(&record, permissions, resume, &hooks))
        .current_dir(&record.folder)
        .env("AUTOPILOT_HOME", home.root());
    for name in OF_ANOTHER_SESSION {
        command.env_remove(name);
    }
    let status = command
        .status()
        .with_context(|| format!("cannot run {}", program.display()))?;
    if !status.success() {
        bail!("Claude Code ended with {status}");
    }
    Ok(())
}

/// A word for `sh`.
fn shell_word(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// Opens a terminal that runs the session: Windows Terminal (or a console window) on Windows, a
/// Terminal window on macOS, and a detached tmux session on Linux, which needs no desktop. Returns what
/// to tell the user.
pub fn open(home: &Home, key: &str) -> Result<String> {
    let record = load(home, key)?
        .with_context(|| format!("there is no session '{key}' (run `autopilot autostart`)"))?;
    let me = std::env::current_exe()?.display().to_string();
    let root = home.root().display().to_string();
    let words = [me.as_str(), "open-session", key, "--home", &root];
    let folder = record.folder.display().to_string();
    let name = &record.name;
    let mut command;

    let told = if cfg!(windows) {
        if let Some(terminal) = agents::which("wt") {
            command = Command::new(terminal);
            command.args(["-d", &folder, "--title", name]);
            if let Some(pwsh) = agents::which("pwsh") {
                // PowerShell 7 with its own profile, so the window has the colours of the user's
                // PowerShell tabs. A quoted word is one word for it, and `''` is a quote in it.
                let quoted: Vec<String> = words
                    .iter()
                    .map(|word| format!("'{}'", word.replace('\'', "''")))
                    .collect();
                command
                    .args(["-p", "PowerShell"])
                    .arg(pwsh)
                    .args(["-NoLogo", "-NoProfile", "-Command"])
                    .arg(format!("& {}", quoted.join(" ")));
            } else {
                command.args(words);
            }
        } else {
            command = Command::new("cmd");
            // The empty word is the window's title: `start` takes the first quoted word for it.
            command
                .args(["/d", "/c", "start", "", "/d", &folder])
                .args(words);
        }
        format!("Opened the session {name} in a new window.")
    } else if cfg!(target_os = "macos") {
        let file = sessions(home).join(format!("{key}.command"));
        let line: Vec<String> = words.iter().map(|word| shell_word(word)).collect();
        let path = std::env::var("PATH").unwrap_or_default();
        store::write_atomic(
            &file,
            &format!(
                "#!/bin/sh\nexport PATH={}\ncd {} && exec {}\n",
                shell_word(&path),
                shell_word(&folder),
                line.join(" ")
            ),
        )?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755))?;
        }
        command = Command::new("open");
        command.arg(file);
        format!("Opened the session {name} in a Terminal window.")
    } else {
        check_terminal()?;
        command = Command::new("tmux");
        command
            .args(["new-session", "-d", "-s", key, "-c", &folder])
            .args(words);
        format!("Started the session {name} in tmux (`tmux attach -t {key}`).")
    };
    // The terminal starts from the project folder too, not from where the logon entry runs (the
    // autopilot home), whatever the terminal does with its own starting-directory option.
    let status = command
        .current_dir(&record.folder)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .context("cannot open a terminal for the session")?;
    if !status.success() {
        bail!("the terminal for the session did not open ({status})");
    }
    Ok(told)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_keeps_its_session_until_a_new_one_is_asked_for() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::new(root.path().join("home"));
        let folder = root.path().join("My Project!");
        let (key, first) = prepare(&home, &folder, None, false, None).unwrap();
        assert!(key.starts_with("my-project-"), "{key}");
        assert!(first.name.starts_with("my-project-"), "{}", first.name);
        assert!(is_id(&first.id), "{}", first.id);
        let (_, again) = prepare(&home, &folder, None, false, Some(Permissions::Skip)).unwrap();
        assert_eq!((&again.id, &again.name), (&first.id, &first.name));
        assert_eq!(again.permissions, Some(Permissions::Skip));
        let (_, renamed) = prepare(&home, &folder, Some("cherry-main"), false, None).unwrap();
        assert_eq!(
            (&renamed.id, renamed.name.as_str()),
            (&first.id, "cherry-main")
        );
        let (_, fresh) = prepare(&home, &folder, None, true, None).unwrap();
        assert_ne!(fresh.id, first.id);
        assert_eq!(load(&home, &key).unwrap(), Some(fresh));
        assert_ne!(super::key(&root.path().join("other")), key);
    }

    #[test]
    fn a_name_that_a_command_line_could_misread_is_refused() {
        for good in ["cherry-main", "Cherry 2.0", "a_b"] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in ["", " a", "-x", "a;b", "a\"b", &"x".repeat(65)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_saved_conversation_is_resumed_and_another_starts_with_its_id() {
        let root = tempfile::tempdir().unwrap();
        let record = Record {
            name: "n".into(),
            id: new_id(),
            folder: root.path().into(),
            permissions: None,
        };
        assert!(!saved(root.path(), &record.id));
        let project = root.path().join("projects").join("W--x");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join(format!("{}.jsonl", record.id)), "{}").unwrap();
        assert!(saved(root.path(), &record.id));
        let with =
            |permissions, resume| arguments(&record, permissions, resume, Path::new("s.json"));
        let new = with(Permissions::Usual, false);
        assert_eq!(new[..2], ["--session-id".to_string(), record.id.clone()]);
        assert!(!new.iter().any(|word| word.contains("permission")));
        let old = with(Permissions::Skip, true);
        assert_eq!(old[0], "--resume");
        assert_eq!(old.last().unwrap(), "--dangerously-skip-permissions");
        assert!(
            with(Permissions::Auto, true).ends_with(&["--permission-mode".into(), "auto".into()])
        );
    }

    #[test]
    fn without_an_option_the_settings_choose_the_permissions() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::new(root.path().join("home"));
        let folder = root.path().join("app");
        let (_, record) = prepare(&home, &folder, None, false, None).unwrap();
        assert_eq!(record.permissions(&home).unwrap(), Permissions::Usual);
        let mut config = Config::default();
        config.session.set_folder(&folder, Some(Permissions::Skip));
        config.save(&home).unwrap();
        assert_eq!(record.permissions(&home).unwrap(), Permissions::Skip);
        let chosen = Record {
            permissions: Some(Permissions::Auto),
            ..record
        };
        assert_eq!(chosen.permissions(&home).unwrap(), Permissions::Auto);
    }

    #[test]
    fn the_hook_notes_the_conversation_in_use() {
        let root = tempfile::tempdir().unwrap();
        let home = Home::new(root.path());
        let (key, first) = prepare(&home, root.path(), None, false, None).unwrap();
        let file = record_file(&home, &key);
        let next = new_id();
        let call = json!({ "session_id": next, "source": "clear" }).to_string();
        note_call(&file, &call).unwrap();
        let noted = load(&home, &key).unwrap().unwrap();
        assert_eq!((noted.id, noted.name), (next.clone(), first.name));
        assert!(note_call(&file, "{\"session_id\":\"../x\"}").is_err());
        assert_eq!(load(&home, &key).unwrap().unwrap().id, next);
    }
}
