//! The Perforce steps of a delivery. Each works on one numbered changelist and its files only. Nothing here
//! moves a file to another changelist, and nothing uses a forced sync.

use super::{field, p4, p4_timed, p4_with_input, records};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A submit or a sync can move much data.
const LONG: Duration = Duration::from_secs(1800);
/// The number of file arguments of one p4 command: a command line has a limit.
const BATCH: usize = 40;

/// Where `p4` runs and keeps its scratch files.
#[derive(Clone, Copy)]
pub struct At<'a> {
    pub folder: &'a Path,
    pub scratch: &'a Path,
}

/// A file that is open in a changelist.
#[derive(Debug, Clone)]
pub struct Opened {
    pub depot: String,
    pub file: PathBuf,
    /// `edit`, `add`, `delete`, `move/add`, `move/delete` and the like.
    pub action: String,
    pub stale: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Server {
    Ready,
    /// It does not answer.
    Offline(String),
    /// It needs a person to log in.
    Login(String),
}

pub fn server(at: At) -> Result<Server> {
    let answer = p4(at.folder, at.scratch, &["login", "-s"]);
    let answer = match answer {
        Ok(answer) => answer,
        // A timeout is a server that does not answer.
        Err(error) => return Ok(Server::Offline(format!("{error:#}"))),
    };
    if answer.succeeded {
        return Ok(Server::Ready);
    }
    let said = format!("{} {}", answer.output.trim(), answer.errors.trim());
    Ok(if needs_login(&said) {
        Server::Login(said.trim().to_string())
    } else {
        Server::Offline(said.trim().to_string())
    })
}

/// Whether what `p4` said means that a person must log in.
pub(super) fn needs_login(said: &str) -> bool {
    let lower = said.to_ascii_lowercase();
    [
        "ticket",
        "not logged in",
        "password",
        "session has expired",
        "session expired",
    ]
    .iter()
    .any(|words| lower.contains(words))
}

/// The files of a changelist.
pub fn holds(at: At, change: u32) -> Result<Vec<Opened>> {
    let depot = super::opened_in(at.folder, at.scratch, change)?;
    let mut files = Vec::new();
    for batch in depot.chunks(BATCH) {
        let mut arguments = vec![
            "-ztag",
            "fstat",
            "-T",
            "depotFile,clientFile,action,haveRev,headRev",
        ];
        arguments.extend(batch.iter().map(String::as_str));
        let answer = p4(at.folder, at.scratch, &arguments)?;
        for record in records(&answer.output) {
            let (Some(depot), Some(file), Some(action)) = (
                field(&record, "depotFile"),
                field(&record, "clientFile"),
                field(&record, "action"),
            ) else {
                continue;
            };
            let number = |name| field(&record, name).and_then(|text| text.parse::<u32>().ok());
            files.push(Opened {
                depot: depot.to_string(),
                file: PathBuf::from(file),
                action: action.to_string(),
                stale: number("haveRev") < number("headRev") && number("haveRev").is_some(),
            });
        }
    }
    if files.len() != depot.len() {
        bail!("p4 did not describe every file of changelist {change}");
    }
    Ok(files)
}

/// The files of a changelist with their action and content. Two equal seals mean that nothing changed.
pub fn seal(files: &[Opened]) -> BTreeMap<String, String> {
    files
        .iter()
        .map(|file| {
            let mark = crate::worker::guard::mark(&file.file);
            (file.depot.clone(), format!("{} {mark}", file.action))
        })
        .collect()
}

/// What differs between two seals, as text for the user.
pub fn differences(
    sealed: &BTreeMap<String, String>,
    now: &BTreeMap<String, String>,
) -> Vec<String> {
    let files: BTreeSet<&String> = sealed.keys().chain(now.keys()).collect();
    files
        .into_iter()
        .filter(|file| sealed.get(*file) != now.get(*file))
        .map(|file| match (sealed.get(file), now.get(file)) {
            (None, _) => format!("{file} was added to the changelist"),
            (_, None) => format!("{file} left the changelist"),
            _ => format!("{file} changed"),
        })
        .collect()
}

/// The description of a changelist: lines that credit a tool or a model are left out.
pub fn clean_description(text: &str) -> String {
    let attribution = |line: &str| {
        let line = line.trim().to_ascii_lowercase();
        line.starts_with("co-authored-by:")
            || line.starts_with("claude-session:")
            || line.contains("generated with [claude code]")
    };
    let lines: Vec<&str> = text.lines().filter(|line| !attribution(line)).collect();
    lines.join("\n").trim().to_string()
}

/// Writes the description of a pending changelist. The form keeps its list of files: a form without one
/// would move every file to the default changelist.
pub fn describe(at: At, change: u32, description: &str) -> Result<()> {
    let number = change.to_string();
    let before = super::opened_in(at.folder, at.scratch, change)?;
    let form = p4(at.folder, at.scratch, &["change", "-o", &number])?;
    if !form.succeeded {
        bail!("p4 change -o failed: {}", form.errors.trim());
    }
    let mut text = String::new();
    let mut inside = false;
    for line in form.output.lines() {
        if line.starts_with("Description:") {
            inside = true;
            text.push_str("Description:\n");
            for new in description.lines() {
                text.push('\t');
                text.push_str(new);
                text.push('\n');
            }
            continue;
        }
        // The old description is the indented and empty lines after its name.
        if inside && (line.starts_with('\t') || line.trim().is_empty()) {
            continue;
        }
        if inside {
            inside = false;
            text.push('\n');
        }
        text.push_str(line);
        text.push('\n');
    }
    let saved = p4_with_input(at.folder, at.scratch, &["change", "-i"], Some(&text))?;
    if !saved.succeeded {
        bail!("p4 change -i failed: {}", saved.errors.trim());
    }
    let after = super::opened_in(at.folder, at.scratch, change)?;
    if before != after {
        bail!("the files of changelist {change} changed when its description was written");
    }
    Ok(())
}

/// Closes the files of the changelist that are as in the depot.
pub fn revert_unchanged(at: At, change: u32) -> Result<()> {
    let number = change.to_string();
    p4_timed(
        at.folder,
        at.scratch,
        &["revert", "-a", "-c", &number],
        LONG,
    )?;
    Ok(())
}

/// What bringing the files of a changelist up to date did.
#[derive(Debug, Default)]
pub struct Updated {
    /// The content of a file changed: what was checked before is no longer what would be submitted.
    pub changed: bool,
    /// Files with conflicts that p4 could not merge.
    pub unresolved: Vec<String>,
}

/// Brings the changelist's own files up to date and merges. A sync of an open file never replaces it.
pub fn update(at: At, change: u32) -> Result<Updated> {
    let files = holds(at, change)?;
    let before = seal(&files);
    let stale: Vec<&str> = files
        .iter()
        .filter(|file| file.stale)
        .map(|file| file.depot.as_str())
        .collect();
    for batch in stale.chunks(BATCH) {
        let mut arguments = vec!["sync"];
        arguments.extend(batch);
        p4_timed(at.folder, at.scratch, &arguments, LONG)?;
    }
    let number = change.to_string();
    p4_timed(
        at.folder,
        at.scratch,
        &["resolve", "-am", "-c", &number],
        LONG,
    )?;
    // The exit code is 0 with conflicts left too.
    let left = p4(at.folder, at.scratch, &["resolve", "-n", "-c", &number])?;
    let unresolved = left
        .output
        .lines()
        .filter(|line| line.contains(" - merging ") || line.contains(" - resolving "))
        .map(|line| line.split(" - ").next().unwrap_or(line).to_string())
        .collect();
    Ok(Updated {
        changed: seal(&holds(at, change)?) != before,
        unresolved,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Submit {
    /// The number that the changelist has now: a submit can change it.
    Done(u32),
    /// Someone submitted a newer revision of a file.
    OutOfDate(String),
    Refused(String),
    /// Nothing can be said about whether the server took it.
    Unknown(String),
}

pub fn submit(at: At, change: u32) -> Submit {
    let number = change.to_string();
    let answer = match p4_timed(
        at.folder,
        at.scratch,
        &["-ztag", "submit", "-c", &number],
        LONG,
    ) {
        Ok(answer) => answer,
        Err(error) => return Submit::Unknown(format!("{error:#}")),
    };
    let said = format!("{}\n{}", answer.output.trim(), answer.errors.trim());
    if let Some(done) = field(&answer.output, "submittedChange").and_then(|n| n.parse().ok()) {
        return Submit::Done(done);
    }
    let lower = said.to_ascii_lowercase();
    if lower.contains("out of date")
        || lower.contains("must resolve")
        || lower.contains("merges still pending")
    {
        Submit::OutOfDate(said.trim().to_string())
    } else if lower.contains("connect to server failed") || lower.contains("partner exited") {
        Submit::Unknown(said.trim().to_string())
    } else {
        Submit::Refused(said.trim().to_string())
    }
}

/// `pending` or `submitted`. `None`: there is no such changelist.
pub fn status(at: At, change: u32) -> Result<Option<String>> {
    let answer = p4(
        at.folder,
        at.scratch,
        &["-ztag", "describe", "-s", &change.to_string()],
    )?;
    if let Some(status) = field(&answer.output, "status") {
        return Ok(Some(status.to_string()));
    }
    if answer.errors.contains("no such changelist") {
        return Ok(None);
    }
    bail!("p4 describe failed: {}", answer.errors.trim())
}

/// A pending changelist without files is of no use.
pub fn delete_empty(at: At, change: u32) -> bool {
    super::delete_if_empty(at.folder, at.scratch, change)
}

/// The text of a file that tells how to describe a task's work, when its session wrote one.
pub fn description_of(file: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(file) {
        Ok(text) => {
            let text = clean_description(&text);
            Ok((!text.is_empty()).then_some(text))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).context("cannot read the description file"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_credit_nobody() {
        let text = "fix(x): y\n\nWhy.\nCo-Authored-By: A <a@b>\nClaude-Session: https://x\n";
        assert_eq!(clean_description(text), "fix(x): y\n\nWhy.");
    }

    #[test]
    fn seals_name_what_differs() {
        let seal = |of: &[(&str, &str)]| -> BTreeMap<String, String> {
            of.iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect()
        };
        let found = differences(
            &seal(&[("a", "1"), ("b", "1")]),
            &seal(&[("a", "2"), ("c", "1")]),
        );
        assert_eq!(found.len(), 3, "{found:?}");
    }
}
