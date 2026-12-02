//! The git operations behind job and lane worktrees.

use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::{Command, Stdio};

pub fn output(folder: &Path, arguments: &[&str]) -> Result<(bool, String)> {
    let output = Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(arguments)
        // An unattended worker must never wait for a password.
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_MERGE_AUTOEDIT", "no")
        .stdin(Stdio::null())
        .output()
        .context("cannot run git")?;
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
