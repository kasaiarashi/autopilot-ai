//! The hooks of an agent that has them (Claude Code), and the settings file that installs them. Before
//! a tool writes a file, the file is opened in the task's changelist; a new file is added after.
//!
//! An agent runs the tool when its hook fails or times out. So the command ends with `|| exit 2`, which
//! turns a crash or a missing program into a refusal, and the time limit is far above what p4 may take
//! (each p4 command has its own, shorter one). The check of shell commands only catches mistakes: a
//! script can still run anything.

use super::open::{Answer, Workspace};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const FOLDER: &str = "AUTOPILOT_P4_FOLDER";
const CHANGE: &str = "AUTOPILOT_P4_CHANGE";
const SINCE: &str = "AUTOPILOT_P4_SINCE";
const HEARTBEAT: &str = "AUTOPILOT_P4_HEARTBEAT";
const JOURNAL: &str = "AUTOPILOT_P4_JOURNAL";
const OFFLINE: &str = "AUTOPILOT_P4_OFFLINE";

/// Far above the time that the p4 commands of one call may take together.
const TIMEOUT_SECONDS: u64 = 600;
const WRITE_TOOLS: [&str; 4] = ["Write", "Edit", "MultiEdit", "NotebookEdit"];
const SHELL_TOOLS: [&str; 2] = ["Bash", "PowerShell"];

/// What the worker tells the hooks and the `autopilot p4` commands of one session.
pub struct Session<'a> {
    pub folder: &'a Path,
    pub change: Option<u32>,
    /// The start, in seconds since 1970.
    pub since: u64,
    /// The task's journal. `None` for a session without a changelist.
    pub journal: Option<&'a Path>,
    /// A file that the first hook writes, which shows that the hooks are in use.
    pub heartbeat: &'a Path,
    /// The session goes on when the server cannot be asked.
    pub offline_allowed: bool,
}

impl Session<'_> {
    pub fn environment(&self) -> Vec<(String, std::ffi::OsString)> {
        [
            (FOLDER, self.folder.as_os_str().to_os_string()),
            (
                CHANGE,
                self.change
                    .map(|n| n.to_string())
                    .unwrap_or_default()
                    .into(),
            ),
            (SINCE, self.since.to_string().into()),
            (
                JOURNAL,
                self.journal
                    .map(|p| p.as_os_str().to_os_string())
                    .unwrap_or_default(),
            ),
            (HEARTBEAT, self.heartbeat.as_os_str().to_os_string()),
            (OFFLINE, if self.offline_allowed { "1" } else { "" }.into()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect()
    }
}

/// The session that this process belongs to.
pub fn current() -> Result<Workspace> {
    let read = |name: &str| {
        std::env::var(name).with_context(|| {
            format!("{name} is not set: only a session of a Perforce job may run this")
        })
    };
    let change = read(CHANGE)?;
    let since = read(SINCE)?
        .parse()
        .context("the session start is broken")?;
    Ok(Workspace {
        folder: PathBuf::from(read(FOLDER)?),
        scratch: PathBuf::from(read("AUTOPILOT_TEMP")?),
        change: match change.as_str() {
            "" => None,
            number => Some(number.parse().context("the changelist number is broken")?),
        },
        since: UNIX_EPOCH + Duration::from_secs(since),
        journal: journal_file(),
        offline_allowed: std::env::var(OFFLINE).is_ok_and(|value| value == "1"),
    })
}

/// The journal of the session's task.
pub fn journal_file() -> Option<PathBuf> {
    std::env::var_os(JOURNAL)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// The settings file of a session: which hooks run, and when.
pub fn settings(program: &Path) -> Value {
    // Forward slashes work in the shells that run hooks, on Windows too.
    let program = program.display().to_string().replace('\\', "/");
    let hook = json!([{
        "type": "command",
        "command": format!("\"{program}\" p4 hook || exit 2"),
        "timeout": TIMEOUT_SECONDS,
    }]);
    let writes = WRITE_TOOLS.join("|");
    let before = format!("{writes}|{}", SHELL_TOOLS.join("|"));
    json!({ "hooks": {
        "SessionStart": [{ "hooks": hook }],
        "PreToolUse": [{ "matcher": before, "hooks": hook }],
        "PostToolUse": [{ "matcher": writes, "hooks": hook }],
    }})
}

/// What the agent is told.
#[derive(Debug, PartialEq)]
pub enum Reply {
    Allow,
    /// Before a tool: it does not run.
    Deny(String),
    /// After a tool: the agent is told what is wrong.
    Complain(String),
}

/// Answers one hook call. An error means that nothing could be checked, which refuses the tool.
pub fn answer(input: &str) -> Result<Reply> {
    let call: Value = serde_json::from_str(input).context("the hook input is not JSON")?;
    let text = |value: &Value| value.as_str().unwrap_or_default().to_string();
    let event = text(&call["hook_event_name"]);
    if event == "SessionStart" {
        let file = std::env::var(HEARTBEAT).context("not a session of a Perforce job")?;
        std::fs::write(&file, "the hooks are in use\n")?;
        return Ok(Reply::Allow);
    }
    let tool = text(&call["tool_name"]);
    if SHELL_TOOLS.contains(&tool.as_str()) {
        if event != "PreToolUse" {
            return Ok(Reply::Allow);
        }
        let workspace = current()?;
        let line = text(&call["tool_input"]["command"]);
        return Ok(match forbidden(&line, workspace.change) {
            Some(why) => Reply::Deny(why),
            None => Reply::Allow,
        });
    }
    if !WRITE_TOOLS.contains(&tool.as_str()) {
        return Ok(Reply::Allow);
    }
    let input = &call["tool_input"];
    let path = ["file_path", "notebook_path"]
        .iter()
        .find_map(|key| input[*key].as_str())
        .with_context(|| format!("{tool} names no file"))?;
    let path = Path::new(&text(&call["cwd"])).join(path);
    let workspace = current()?;
    Ok(match event.as_str() {
        "PreToolUse" => match workspace.before_write(&path)? {
            Answer::Done => Reply::Allow,
            Answer::Refused(why) => Reply::Deny(why),
        },
        "PostToolUse" => match workspace.after_write(&path)? {
            Answer::Done => Reply::Allow,
            Answer::Refused(why) => Reply::Complain(why),
        },
        _ => Reply::Allow,
    })
}

/// The words of each command in a shell line. Quotes keep words together.
fn commands(line: &str) -> Vec<Vec<String>> {
    let mut all = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut quoted = false;
    for c in line.chars().chain([';']) {
        match quote {
            Some(open) if c == open => quote = None,
            Some(_) => word.push(c),
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                quoted = true;
            }
            None if c.is_whitespace() || ";&|()".contains(c) => {
                if quoted || !word.is_empty() {
                    words.push(std::mem::take(&mut word));
                }
                quoted = false;
                if (c == '\n' || ";&|()".contains(c)) && !words.is_empty() {
                    all.push(std::mem::take(&mut words));
                }
            }
            None => word.push(c),
        }
    }
    // A quote that never closes leaves its words here.
    if !word.is_empty() {
        words.push(word);
    }
    if !words.is_empty() {
        all.push(words);
    }
    all
}

/// The name of a program without its folder and extension.
fn program_name(word: &str) -> String {
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    let name = name.to_ascii_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_string()
}

/// Global options of p4 that take a value as the next word.
const P4_VALUE_OPTIONS: [&str; 14] = [
    "-b", "-c", "-C", "-d", "-H", "-p", "-P", "-u", "-x", "-Q", "-L", "-r", "-v", "--field",
];

/// Why a shell line must not run: it would lose work, put files in the default changelist, or deliver
/// what only the worker may.
pub fn forbidden(line: &str, change: Option<u32>) -> Option<String> {
    commands(line).iter().find_map(|words| {
        let at = words
            .iter()
            .position(|word| matches!(program_name(word).as_str(), "p4" | "cbt"))?;
        // `autopilot p4 …` is the safe way, not p4 itself.
        if at > 0 && program_name(&words[at - 1]) == "autopilot" {
            return None;
        }
        let rest = &words[at + 1..];
        if program_name(&words[at]) == "cbt" {
            return rest.iter().any(|word| word == "submit").then(|| {
                "`cbt submit` moves the files of every pending changelist to the default changelist and syncs the whole workspace. This job delivers by its own rules: do not run it.".to_string()
            });
        }
        let mut index = 0;
        while let Some(word) = rest.get(index).filter(|word| word.starts_with('-')) {
            index += if P4_VALUE_OPTIONS.contains(&word.as_str()) {
                2
            } else {
                1
            };
        }
        let command = rest.get(index)?.to_ascii_lowercase();
        forbidden_p4(&command, &rest[index + 1..], change)
    })
}

fn forbidden_p4(command: &str, arguments: &[String], change: Option<u32>) -> Option<String> {
    let has = |flag: &str| arguments.iter().any(|a| a == flag);
    let own = change.map(|number| number.to_string());
    let in_own = own.is_some()
        && arguments
            .windows(2)
            .any(|pair| pair[0] == "-c" && Some(&pair[1]) == own.as_ref());
    let files: Vec<&String> = arguments.iter().filter(|a| !a.starts_with('-')).collect();
    let refuse = |why: &str| Some(format!("`p4 {command}` is not allowed here: {why}"));
    let how = "use `autopilot p4 edit`, `add`, `delete` or `move`, which use the task's changelist";
    match command {
        "clean" | "obliterate" => refuse("it destroys work."),
        // A plain sync silently replaces unopened changes of files that are always writable.
        "sync" | "update" | "flush" => {
            let preview = has("-n");
            let wide =
                files.is_empty() || files.iter().any(|f| f.ends_with("...") || f.contains('*'));
            if preview || (has("-s") && !has("-f")) {
                None
            } else if has("-f") || has("-k") || command == "flush" {
                refuse("a forced or false sync can destroy or hide local changes.")
            } else if wide {
                refuse(
                    "a plain sync silently overwrites changes that nobody opened. Use `p4 sync -s`.",
                )
            } else {
                None
            }
        }
        "edit" | "add" | "delete" | "move" | "rename" if !has("-n") => {
            if in_own {
                None
            } else {
                refuse(&format!(
                    "without the task's changelist it puts files in the default changelist; {how}."
                ))
            }
        }
        "reconcile" | "rec" if !has("-n") => {
            if in_own {
                None
            } else {
                refuse("without the task's changelist it puts files in the default changelist.")
            }
        }
        "reopen" => {
            if in_own {
                None
            } else {
                refuse("files must not move out of or into another changelist.")
            }
        }
        "revert" if !has("-n") => {
            if in_own {
                None
            } else {
                refuse("it could throw away work that is not this task's.")
            }
        }
        "submit" => refuse("the worker delivers after it has checked the task."),
        "shelve" | "unshelve" if !in_own => refuse("only the task's changelist may be shelved."),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dangerous_commands_are_refused() {
        for line in [
            "p4 sync",
            "p4 sync //...",
            "p4 -p host:1666 sync ./...",
            "p4 sync -f a.cpp",
            "p4 flush a.cpp",
            "cd x && p4 clean",
            "p4 edit a.cpp",
            "p4 edit -c 13 a.cpp",
            "p4 add a.cpp",
            "p4 delete -c default a.cpp",
            "p4 reconcile ./...",
            "p4 reopen -c default a.cpp",
            "p4 revert //...",
            "p4 submit -d msg",
            "p4 submit -c 12",
            "\"C:/Program Files/Perforce/p4.exe\" sync",
            "echo ok; p4 sync",
            "cbt submit --no-submit",
            "C:/work/tools/cbt.exe --repo C:/work submit",
        ] {
            assert!(forbidden(line, Some(12)).is_some(), "{line}");
        }
    }

    #[test]
    fn harmless_commands_pass() {
        for line in [
            "p4 opened -c 12",
            "p4 diff -du a.cpp",
            "p4 diff -se a.cpp",
            "p4 sync -n",
            "p4 sync -s",
            "p4 sync a.cpp b.cpp",
            "p4 edit -c 12 a.cpp",
            "p4 reconcile -n ./...",
            "p4 reconcile -c 12 a.cpp",
            "p4 revert -k -c 12 a.cpp",
            "p4 resolve -am a.cpp",
            "p4 --field \"Description=autopilot j T1: x; y\" change -o 12 | p4 change -i",
            "autopilot p4 delete a.cpp",
            "cbt build App",
            "echo \"p4 sync\"",
            "git status",
        ] {
            assert_eq!(forbidden(line, Some(12)), None, "{line}");
        }
        // A session without a changelist opens nothing.
        assert!(forbidden("p4 edit -c 12 a.cpp", None).is_some());
    }

    #[test]
    fn the_settings_turn_a_broken_hook_into_a_refusal() {
        let settings = settings(Path::new(r"C:\Program Files\autopilot.exe"));
        for event in ["SessionStart", "PreToolUse", "PostToolUse"] {
            let hook = &settings["hooks"][event][0]["hooks"][0];
            assert_eq!(
                hook["command"],
                "\"C:/Program Files/autopilot.exe\" p4 hook || exit 2"
            );
            assert_eq!(hook["timeout"], TIMEOUT_SECONDS);
        }
        let matcher = &settings["hooks"]["PreToolUse"][0]["matcher"];
        assert_eq!(matcher, "Write|Edit|MultiEdit|NotebookEdit|Bash|PowerShell");
    }
}
