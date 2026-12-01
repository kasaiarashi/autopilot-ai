//! Runs a program and everything it starts, so that the whole tree can be ended.

use anyhow::{Context, Result};
use process_wrap::std::{ChildWrapper, CommandWrap};
use std::ffi::OsString;
use std::fs::File;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Markers that a parent agent session sets. A new session must not think that it runs inside another one.
/// Only these names are removed: sign-in variables stay.
const PARENT_SESSION_VARIABLES: [&str; 13] = [
    "AI_AGENT",
    "CLAUDECODE",
    "CLAUDE_CODE_BRIDGE_SESSION_ID",
    "CLAUDE_CODE_CHILD_NOTES_DIR",
    "CLAUDE_CODE_CHILD_SESSION",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_EXECPATH",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CODE_SESSION_ATTENDED",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_EFFORT",
    "CLAUDE_PID",
];

/// Agents have no use for the webhook URLs.
const SECRET_VARIABLES: [&str; 4] = [
    "AUTOPILOT_TEAMS_WEBHOOK",
    "AUTOPILOT_SLACK_WEBHOOK",
    "AUTOPILOT_NTFY_URL",
    "AUTOPILOT_NTFY_TOKEN",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Exited(i32),
    TimedOut,
    /// The caller asked to end it.
    Interrupted,
}

impl End {
    pub fn succeeded(self) -> bool {
        self == End::Exited(0)
    }

    pub fn describe(self) -> String {
        match self {
            End::Exited(code) => format!("exit code {code}"),
            End::TimedOut => "ended after the time limit".into(),
            End::Interrupted => "ended by a stop request".into(),
        }
    }
}

pub fn program_command(program: &Path, arguments: &[OsString]) -> Command {
    let mut command = Command::new(program);
    command.args(arguments);
    command
}

/// A command line for the platform shell, as the user typed it.
pub fn shell_command(line: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new("cmd.exe");
        // With /s, cmd removes the outer quotes and keeps the rest unchanged.
        command.raw_arg(format!("/d /s /c \"{line}\""));
        command
    }
    #[cfg(not(windows))]
    {
        let mut command = Command::new("sh");
        command.arg("-c").arg(line);
        command
    }
}

pub struct Running {
    child: Box<dyn ChildWrapper>,
}

/// Where the standard output goes.
pub enum Output<'a> {
    File(&'a Path),
    /// Read it with `Running::take_output`.
    Pipe,
}

/// Starts the command with no input. Standard error goes to a file.
pub fn spawn(
    command: Command,
    workdir: &Path,
    environment: &[(String, OsString)],
    output: Output,
    errors: &Path,
) -> Result<Running> {
    spawn_with_input(command, workdir, environment, None, output, errors)
}

/// `spawn`, with a file as the standard input.
pub fn spawn_with_input(
    mut command: Command,
    workdir: &Path,
    environment: &[(String, OsString)],
    input: Option<&Path>,
    output: Output,
    errors: &Path,
) -> Result<Running> {
    let create = |path: &Path| {
        File::create(path).with_context(|| format!("cannot write {}", path.display()))
    };
    command
        .current_dir(workdir)
        .stdin(match input {
            Some(path) => Stdio::from(
                File::open(path).with_context(|| format!("cannot read {}", path.display()))?,
            ),
            None => Stdio::null(),
        })
        .stdout(match output {
            Output::File(path) => Stdio::from(create(path)?),
            Output::Pipe => Stdio::piped(),
        })
        .stderr(create(errors)?);
    for name in PARENT_SESSION_VARIABLES.iter().chain(&SECRET_VARIABLES) {
        command.env_remove(name);
    }
    // Nor for the secrets of the bots, whose names the user chooses.
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with(crate::store::BOT_VARIABLES) {
            command.env_remove(name);
        }
    }
    command.envs(environment.iter().map(|(key, value)| (key, value)));
    // Some programs, p4 among them, take the working directory from this variable. A value that a shell
    // left behind would point them at the wrong folder.
    command.env("PWD", workdir);

    let name = command.get_program().to_string_lossy().into_owned();
    let mut wrapped = CommandWrap::from(command);
    #[cfg(windows)]
    wrapped.wrap(process_wrap::std::JobObject);
    #[cfg(unix)]
    wrapped.wrap(process_wrap::std::ProcessGroup::leader());
    let child = wrapped
        .spawn()
        .with_context(|| format!("cannot start {name}"))?;
    Ok(Running { child })
}

impl Running {
    pub fn take_output(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout().take()
    }

    /// Waits for the end. `interrupted` runs on every poll; when it returns true the process tree is ended.
    pub fn wait(
        mut self,
        time_limit: Duration,
        poll: Duration,
        mut interrupted: impl FnMut() -> bool,
    ) -> Result<End> {
        let started = Instant::now();
        loop {
            // The program itself, not its whole tree: the wrapper's own `try_wait` reports an end only
            // when every process of the tree is gone, so a build server that stays would hold this up.
            if let Some(status) = self.child.inner_mut().try_wait()? {
                // Ends helpers that the program left behind (servers, watchers).
                let _ = self.child.start_kill();
                let _ = self.child.wait();
                return Ok(End::Exited(status.code().unwrap_or(-1)));
            }
            let end = if interrupted() {
                Some(End::Interrupted)
            } else if started.elapsed() >= time_limit {
                Some(End::TimedOut)
            } else {
                None
            };
            if let Some(end) = end {
                self.child.start_kill()?;
                let _ = self.child.wait();
                return Ok(end);
            }
            thread::sleep(poll);
        }
    }
}
