//! The git operations behind job and lane worktrees.

use anyhow::{Context, Result, bail};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// A command that talks to a remote hangs for ever on a connection that died without a word.
const NETWORK_LIMIT: Duration = Duration::from_secs(10 * 60);
/// Local commands run hooks and check out large projects: only one that is surely stuck is ended.
const LOCAL_LIMIT: Duration = Duration::from_secs(60 * 60);

/// Runs a git command to its end, or ends it when it takes longer than its kind may.
pub(crate) fn complete(command: Command, arguments: &[&str]) -> Result<Output> {
    let network = arguments
        .iter()
        .any(|a| matches!(*a, "fetch" | "push" | "clone" | "pull" | "ls-remote"));
    let limit = if network { NETWORK_LIMIT } else { LOCAL_LIMIT };
    bounded(command, limit)
}

type Collected = (Arc<Mutex<Vec<u8>>>, mpsc::Receiver<()>);

fn collect(mut pipe: impl Read + Send + 'static) -> Collected {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let (done, ended) = mpsc::channel();
    let into = bytes.clone();
    thread::spawn(move || {
        let mut chunk = [0; 8192];
        while let Ok(read @ 1..) = pipe.read(&mut chunk) {
            if let Ok(mut into) = into.lock() {
                into.extend_from_slice(&chunk[..read]);
            }
        }
        let _ = done.send(());
    });
    (bytes, ended)
}

/// What the pipe held. A helper that git left running keeps it open, so the wait for its end is short.
fn taken((bytes, ended): Collected) -> Vec<u8> {
    let _ = ended.recv_timeout(Duration::from_secs(5));
    bytes
        .lock()
        .map(|mut b| std::mem::take(&mut *b))
        .unwrap_or_default()
}

fn bounded(mut command: Command, limit: Duration) -> Result<Output> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("cannot run git")?;
    let stdout = collect(child.stdout.take().context("cannot read git")?);
    let stderr = collect(child.stderr.take().context("cannot read git")?);
    let started = Instant::now();
    let mut pause = Duration::from_millis(1);
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if started.elapsed() >= limit {
            // Windows ends the helpers, such as ssh, only with the whole tree.
            #[cfg(windows)]
            let _ = Command::new("taskkill")
                .args(["/T", "/F", "/PID", &child.id().to_string()])
                .stdin(Stdio::null())
                .output();
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "git did not finish within {} seconds and was ended",
                limit.as_secs()
            );
        }
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    };
    Ok(Output {
        status,
        stdout: taken(stdout),
        stderr: taken(stderr),
    })
}

pub fn output(folder: &Path, arguments: &[&str]) -> Result<(bool, String)> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(folder)
        .args(arguments)
        // An unattended worker must never wait for a password.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_MERGE_AUTOEDIT", "no");
    let output = complete(command, arguments)?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok((output.status.success(), text.trim().to_string()))
}

pub fn run(folder: &Path, arguments: &[&str]) -> Result<String> {
    let (ok, text) = output(folder, arguments)?;
    if !ok {
        bail!("git {} failed: {text}", arguments.join(" "));
    }
    Ok(text)
}

pub fn succeeds(folder: &Path, arguments: &[&str]) -> bool {
    output(folder, arguments).is_ok_and(|(ok, _)| ok)
}

pub fn branch_exists(repo: &Path, branch: &str) -> bool {
    let name = format!("refs/heads/{branch}");
    succeeds(repo, &["show-ref", "--verify", "--quiet", &name])
}

/// Adds a worktree at `target` on `branch`. A missing branch is created from `start`.
pub fn add_worktree(repo: &Path, target: &Path, branch: &str, start: &str) -> Result<()> {
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Forgets worktrees whose folders were deleted by hand.
    run(repo, &["worktree", "prune"])?;
    let target = target.to_string_lossy();
    if branch_exists(repo, branch) {
        run(repo, &["worktree", "add", &target, branch])?;
    } else {
        run(repo, &["worktree", "add", "-b", branch, &target, start])?;
    }
    Ok(())
}

/// Removes a worktree and the files in it. Call `commit_all` first: only ignored files may be lost.
pub fn remove_worktree(repo: &Path, target: &Path) -> Result<()> {
    if target.exists() {
        run(
            repo,
            &["worktree", "remove", "--force", &target.to_string_lossy()],
        )?;
    }
    run(repo, &["worktree", "prune"])?;
    Ok(())
}

pub fn is_dirty(folder: &Path) -> Result<bool> {
    Ok(!run(folder, &["status", "--porcelain"])?.is_empty())
}

/// Commits every change. Returns false when there is none. Hooks and signing run as configured.
pub fn commit_all(folder: &Path, message: &str) -> Result<bool> {
    if !is_dirty(folder)? {
        return Ok(false);
    }
    run(folder, &["add", "-A"])?;
    run(folder, &["commit", "-m", message])?;
    Ok(true)
}

/// Merges `branch` into the folder's branch. On failure the merge is undone and the output is returned.
pub fn merge(
    folder: &Path,
    branch: &str,
    message: &str,
) -> Result<std::result::Result<(), String>> {
    let (ok, text) = output(folder, &["merge", "--no-ff", "-m", message, branch])?;
    if ok {
        return Ok(Ok(()));
    }
    if succeeds(folder, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]) {
        run(folder, &["merge", "--abort"])?;
    }
    Ok(Err(text))
}

pub fn contains(folder: &Path, branch: &str) -> bool {
    succeeds(folder, &["merge-base", "--is-ancestor", branch, "HEAD"])
}

/// Deletes a branch that is merged into the folder's branch. git refuses when it is not.
pub fn delete_merged_branch(folder: &Path, branch: &str) -> Result<()> {
    run(folder, &["branch", "-d", branch])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_that_hangs_is_ended() {
        let mut command = Command::new("git");
        command.args(["-c", "alias.hang=!sleep 30", "hang"]);
        let started = Instant::now();
        let error = bounded(command, Duration::from_secs(1)).unwrap_err();
        assert!(error.to_string().contains("was ended"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn output_of_a_command_that_ends_is_kept() {
        let mut command = Command::new("git");
        command.arg("--version");
        let output = bounded(command, Duration::from_secs(60)).unwrap();
        assert!(output.status.success() && output.stdout.starts_with(b"git version"));
    }
}
