//! What a task changed, and what it may not change. This needs a git repository: git tells which files
//! differ.

use crate::git;
use anyhow::{Context, Result, bail};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};

/// The state of the files that differ from the last commit, at one moment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Snapshot {
    pub head: String,
    /// Each differing path (from the repository root) with a mark of its content.
    pub dirty: BTreeMap<String, String>,
}

fn raw(folder: &Path, arguments: &[&str], index: Option<&Path>) -> Result<Vec<u8>> {
    let mut command = Command::new("git");
    command
        .args(["-c", "core.quotepath=false"])
        .arg("-C")
        .arg(folder)
        .args(arguments)
        .stdin(Stdio::null());
    if let Some(index) = index {
        command.env("GIT_INDEX_FILE", index);
    }
    let output = command.output().context("cannot run git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn text(folder: &Path, arguments: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&raw(folder, arguments, None)?)
        .trim()
        .to_string())
}

pub fn root(folder: &Path) -> Result<std::path::PathBuf> {
    Ok(text(folder, &["rev-parse", "--show-toplevel"])
        .context("safeguards need a git repository")?
        .into())
}

/// A mark of a file's content: it changes when the content does.
pub(crate) fn mark(path: &Path) -> String {
    match std::fs::read(path) {
        Ok(bytes) => {
            // FNV-1a over the content. It only has to notice change, not resist an attack.
            let hash = bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
                (hash ^ u64::from(*byte)).wrapping_mul(0x0000_0100_0000_01b3)
            });
            format!("{}:{hash:016x}", bytes.len())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "gone".into(),
        Err(_) => "unreadable".into(),
    }
}

pub fn snapshot(folder: &Path) -> Result<Snapshot> {
    let root = root(folder)?;
    let status = raw(
        &root,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--no-renames",
            "--untracked-files=all",
        ],
        None,
    )?;
    let dirty = String::from_utf8_lossy(&status)
        .split('\0')
        .filter_map(|entry| entry.get(3..))
        // autopilot's own folder is not part of any task.
        .filter(|path| !path.starts_with(".autopilot/"))
        .map(|path| (path.to_string(), mark(&root.join(path))))
        .collect();
    Ok(Snapshot {
        head: text(&root, &["rev-parse", "HEAD"])?,
        dirty,
    })
}

/// The files that changed between two moments: edited, added, removed, restored or committed.
pub fn changed(folder: &Path, before: &Snapshot, after: &Snapshot) -> Result<Vec<String>> {
    let mut files: Vec<String> = before
        .dirty
        .keys()
        .chain(after.dirty.keys())
        .filter(|path| before.dirty.get(*path) != after.dirty.get(*path))
        .cloned()
        .collect();
    if before.head != after.head {
        let committed = text(
            &root(folder)?,
            &[
                "diff",
                "--name-only",
                "--no-renames",
                &before.head,
                &after.head,
            ],
        )?;
        files.extend(committed.lines().map(str::to_string));
    }
    files.sort();
    files.dedup();
    Ok(files)
}

/// A mark of the content of these files now: it changes when any of them does.
pub fn fingerprint(folder: &Path, files: &[String]) -> Result<String> {
    let root = root(folder)?;
    Ok(files
        .iter()
        .map(|file| format!("{file}={}\n", mark(&root.join(file))))
        .collect())
}

/// The difference of these files from `base`, new files included. The user's index is not touched.
pub fn diff(folder: &Path, base: &str, files: &[String], scratch: &Path) -> Result<Vec<u8>> {
    let root = root(folder)?;
    std::fs::create_dir_all(scratch)?;
    let index = scratch.join(format!("review-index-{}", std::process::id()));
    let _ = std::fs::remove_file(&index);
    raw(&root, &["read-tree", base], Some(&index))?;
    let mut add = vec!["--literal-pathspecs", "add", "-A", "--force", "--"];
    // A file that is gone and was never in the base is no part of the difference.
    let present: Vec<&str> = files
        .iter()
        .filter(|file| {
            root.join(file).exists()
                || git::succeeds(&root, &["cat-file", "-e", &format!("{base}:{file}")])
        })
        .map(String::as_str)
        .collect();
    if !present.is_empty() {
        add.extend(&present);
        raw(&root, &add, Some(&index))?;
    }
    let output = raw(&root, &["diff", "--cached", base], Some(&index));
    let _ = std::fs::remove_file(&index);
    output
}

fn pattern(glob: &str) -> Regex {
    let mut expression = String::from("(?i)^");
    let mut rest = glob;
    while let Some(next) = rest.chars().next() {
        if let Some(after) = rest.strip_prefix("**/") {
            expression.push_str("(?:.*/)?");
            rest = after;
        } else if let Some(after) = rest.strip_prefix("**") {
            expression.push_str(".*");
            rest = after;
        } else {
            match next {
                '*' => expression.push_str("[^/]*"),
                '?' => expression.push_str("[^/]"),
                other => expression.push_str(&regex::escape(&other.to_string())),
            }
            rest = &rest[next.len_utf8()..];
        }
    }
    expression.push('$');
    Regex::new(&expression).expect("an escaped pattern is valid")
}

/// The files that one of the patterns names.
pub fn matching(files: &[String], globs: &[String]) -> Vec<String> {
    let patterns: Vec<Regex> = globs.iter().map(|glob| pattern(glob)).collect();
    files
        .iter()
        .filter(|file| patterns.iter().any(|p| p.is_match(file)))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn globs_stay_in_their_folder_unless_they_say_otherwise() {
        let files: Vec<String> = [
            "AGENTS.md",
            "docs/adr/1.md",
            "docs/adr/old/2.md",
            "a/clippy.toml",
            "clippy.toml",
            "src/main.rs",
        ]
        .map(String::from)
        .to_vec();
        let found = |glob: &str| matching(&files, &[glob.to_string()]);
        assert_eq!(found("agents.md"), ["AGENTS.md"]);
        assert_eq!(found("docs/adr/*"), ["docs/adr/1.md"]);
        assert_eq!(found("docs/adr/**"), ["docs/adr/1.md", "docs/adr/old/2.md"]);
        assert_eq!(found("**/clippy.toml"), ["a/clippy.toml", "clippy.toml"]);
        assert_eq!(found("**").len(), files.len());
        assert!(found("main.rs").is_empty());
    }
}
