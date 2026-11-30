//! Perforce. The agents run the `p4` commands themselves, following `templates/p4-*.md`: they open their
//! files and submit. The worker does two things around them. It makes each task's empty changelist, because
//! the obvious command for that (`p4 change -o | p4 change -i`) also moves every file of the user's default
//! changelist into the new one. And it checks what a session reports: the state of the changelist, and that
//! no file that was open before the session is in it.

use crate::agents::which;
use crate::store::{Delivery, normalized};
use crate::worker::process::{self, End, Output};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::time::Duration;

/// A server that does not answer must not hang the worker or `job create`.
const TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);
/// The list of open files that a session gets is cut at this length.
const BASELINE_LINES: usize = 2000;

struct Answer {
    succeeded: bool,
    output: String,
    errors: String,
}

/// Runs `p4` in a folder, so that its P4CONFIG file counts.
fn p4(folder: &Path, scratch: &Path, arguments: &[&str]) -> Result<Answer> {
    p4_with_input(folder, scratch, arguments, None)
}

fn p4_with_input(
    folder: &Path,
    scratch: &Path,
    arguments: &[&str],
    input: Option<&str>,
) -> Result<Answer> {
    let program = which("p4").context("p4 is not on PATH")?;
    std::fs::create_dir_all(scratch)?;
    let unique = format!(
        "p4-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    )
    .replace(['(', ')'], "");
    let output = scratch.join(format!("{unique}.out"));
    let errors = scratch.join(format!("{unique}.err"));
    let arguments: Vec<std::ffi::OsString> = arguments.iter().map(Into::into).collect();
    let form = scratch.join(format!("{unique}.in"));
    if let Some(input) = input {
        std::fs::write(&form, input)?;
    }
    let running = process::spawn_with_input(
        process::program_command(&program, &arguments),
        folder,
        &[],
        input.map(|_| form.as_path()),
        Output::File(&output),
        &errors,
    )?;
    let end = running.wait(TIMEOUT, POLL, || false)?;
    let read = |file: &Path| {
        let text = std::fs::read(file).unwrap_or_default();
        let _ = std::fs::remove_file(file);
        String::from_utf8_lossy(&text).into_owned()
    };
    let (output, errors) = (read(&output), read(&errors));
    let _ = std::fs::remove_file(&form);
    if end == End::TimedOut {
        bail!(
            "p4 did not answer within {} s (is the server reachable?)",
            TIMEOUT.as_secs()
        );
    }
    Ok(Answer {
        succeeded: end.succeeded(),
        output,
        errors,
    })
}

/// The value of a `p4 -ztag` field.
fn field<'a>(output: &'a str, name: &str) -> Option<&'a str> {
    output.lines().find_map(|line| {
        let (key, value) = line.strip_prefix("... ")?.split_once(' ')?;
        (key == name).then(|| value.trim())
    })
}

/// True when the folder is in a Perforce workspace and the depot knows files in it. A git repository
/// that merely lies under a client root does not count.
pub fn is_workspace(folder: &Path, scratch: &Path) -> bool {
    if which("p4").is_none() {
        return false;
    }
    let Ok(info) = p4(folder, scratch, &["-ztag", "info"]) else {
        return false;
    };
    let Some(root) = field(&info.output, "clientRoot") else {
        return false;
    };
    let root = normalized(Path::new(root));
    let here = normalized(folder);
    if here != root && !here.starts_with(&format!("{root}/")) {
        return false;
    }
    p4(folder, scratch, &["-ztag", "files", "-m", "1", "./..."])
        .is_ok_and(|files| files.succeeded && field(&files.output, "depotFile").is_some())
}

/// The files that are open in the workspace now: work that a session must not touch.
pub fn opened(folder: &Path, scratch: &Path) -> Result<Vec<String>> {
    let answer = p4(folder, scratch, &["opened"])?;
    if !answer.succeeded {
        bail!("p4 opened failed: {}", answer.errors.trim());
    }
    Ok(answer
        .output
        .lines()
        .take(BASELINE_LINES)
        .map(str::to_string)
        .collect())
}

/// The text that ties a changelist to a task. The colon keeps `T1` from matching `T10`.
pub fn marker(job: &str, task: &str) -> String {
    format!("autopilot {job} {task}:")
}

/// The values of a tagged field that repeats, such as the files of `p4 -ztag opened`.
fn values<'a>(output: &'a str, prefix: &'a str) -> impl Iterator<Item = &'a str> {
    output.lines().filter_map(move |line| {
        let (key, value) = line.strip_prefix("... ")?.split_once(' ')?;
        let number = key.strip_prefix(prefix)?;
        number
            .chars()
            .all(|c| c.is_ascii_digit())
            .then(|| value.trim())
    })
}

fn opened_in(folder: &Path, scratch: &Path, number: u32) -> Result<Vec<String>> {
    let number = number.to_string();
    let answer = p4(folder, scratch, &["-ztag", "opened", "-c", &number])?;
    if !answer.succeeded {
        bail!("p4 opened failed: {}", answer.errors.trim());
    }
    Ok(values(&answer.output, "depotFile")
        .map(str::to_string)
        .collect())
}

/// The pending changelist of a task: the one that an earlier session left, else a new, empty one.
pub fn task_changelist(folder: &Path, scratch: &Path, marker: &str, title: &str) -> Result<u32> {
    let info = p4(folder, scratch, &["-ztag", "info"])?;
    let client = field(&info.output, "clientName")
        .filter(|name| *name != "*unknown*")
        .context("this folder has no Perforce client")?
        .to_string();
    let pending = p4(
        folder,
        scratch,
        &["-ztag", "changes", "-l", "-s", "pending", "-c", &client],
    )?;
    if !pending.succeeded {
        bail!("p4 changes failed: {}", pending.errors.trim());
    }
    let mut number = None;
    for line in pending.output.lines() {
        if let Some(found) = line.strip_prefix("... change ") {
            number = found.trim().parse().ok();
        } else if line.contains(marker)
            && let Some(number) = number
        {
            return Ok(number);
        }
    }
    // A form without a file list makes an empty changelist.
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let form = format!("Change: new\n\nDescription:\n\t{marker} {title}\n");
    let created = p4_with_input(folder, scratch, &["change", "-i"], Some(&form))?;
    // "Change 12 created."
    let number: u32 = created
        .output
        .strip_prefix("Change ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|text| text.parse().ok())
        .filter(|_| created.succeeded)
        .with_context(|| {
            format!(
                "cannot create a changelist: {} {}",
                created.output.trim(),
                created.errors.trim()
            )
        })?;
    let inside = opened_in(folder, scratch, number)?;
    if !inside.is_empty() {
        bail!(
            "the new changelist {number} is not empty ({}): nothing was started. Move these files back with `p4 reopen -c default`",
            inside.join(", ")
        );
    }
    Ok(number)
}

/// Deletes a task's changelist when a session left nothing in it. Returns true when it did.
pub fn delete_if_empty(folder: &Path, scratch: &Path, number: u32) -> bool {
    if !opened_in(folder, scratch, number).is_ok_and(|files| files.is_empty()) {
        return false;
    }
    // The server refuses to delete a changelist that holds files, shelved ones included.
    p4(folder, scratch, &["change", "-d", &number.to_string()]).is_ok_and(|a| a.succeeded)
}

/// The depot files that were open before a session, except those of the task's own changelist.
fn others_files(opened_before: &[String], own: u32) -> Vec<&str> {
    // "//depot/a.txt#1 - edit change 12 (text)"
    let own = format!(" change {own} (");
    opened_before
        .iter()
        .filter(|line| !line.contains(&own))
        .filter_map(|line| line.split_once('#').map(|(file, _)| file))
        .collect()
}

#[derive(Debug)]
pub enum Verdict {
    Good,
    /// The report does not hold.
    Wrong(String),
    /// The changelist holds files that were open before the session: someone else's work.
    Foreign(Vec<String>),
}

/// What a session was given, to judge what it reports.
pub struct Delivered<'a> {
    pub folder: &'a Path,
    pub scratch: &'a Path,
    pub delivery: Delivery,
    pub marker: &'a str,
    /// The changelist that the worker made for the session.
    pub given: u32,
    pub opened_before: &'a [String],
}

/// Checks a reported changelist. `Err` means that the server could not be asked.
pub fn check_changelist(session: &Delivered, number: u32) -> Result<Verdict> {
    let (folder, scratch) = (session.folder, session.scratch);
    let text = number.to_string();
    let change = p4(folder, scratch, &["-ztag", "describe", "-s", &text])?;
    let Some(status) = field(&change.output, "status").filter(|_| change.succeeded) else {
        let why = change.errors.trim();
        // The server's own words for a number that does not exist.
        if why.contains("no such changelist") || why.contains("unknown") {
            return Ok(Verdict::Wrong(format!(
                "Changelist {number} does not exist. A submit can give a changelist a new number: report the final one."
            )));
        }
        bail!("p4 describe failed: {why}");
    };
    if !change.output.contains(session.marker) {
        return Ok(Verdict::Wrong(format!(
            "Changelist {number} is not this task's: its description lacks `{}`.",
            session.marker
        )));
    }
    let inside: Vec<String> = if status == "submitted" {
        values(&change.output, "depotFile")
            .map(str::to_string)
            .collect()
    } else {
        opened_in(folder, scratch, number)?
    };
    let others = others_files(session.opened_before, session.given);
    let foreign: Vec<String> = inside
        .iter()
        .filter(|file| others.contains(&file.as_str()))
        .cloned()
        .collect();
    if !foreign.is_empty() {
        return Ok(Verdict::Foreign(foreign));
    }
    Ok(match (session.delivery, status) {
        (Delivery::Submit, "submitted") => Verdict::Good,
        (Delivery::Submit, _) => {
            Verdict::Wrong(format!("Changelist {number} is {status}, not submitted."))
        }
        (_, "pending") if inside.is_empty() => {
            Verdict::Wrong(format!("Changelist {number} holds no files."))
        }
        (_, "pending") => Verdict::Good,
        _ => Verdict::Wrong(format!(
            "Changelist {number} is {status}; this job must leave it pending, not submit it."
        )),
    })
}

/// True when the task's changelist still holds files, for a report that says "no changes".
pub fn holds_files(folder: &Path, scratch: &Path, number: u32) -> Result<bool> {
    Ok(!opened_in(folder, scratch, number)?.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_tagged_fields() {
        let output = "... Change 12\r\n... Status submitted\r\n... clientRoot C:\\my ws\r\n";
        assert_eq!(field(output, "Status"), Some("submitted"));
        assert_eq!(field(output, "clientRoot"), Some("C:\\my ws"));
        assert_eq!(field(output, "Stat"), None);
        let files = "... depotFile0 //d/a\n... depotFile1 //d/b\n... depotFileX no\n";
        assert_eq!(
            values(files, "depotFile").collect::<Vec<_>>(),
            ["//d/a", "//d/b"]
        );
        let before = [
            "//d/user#1 - edit default change (text)".to_string(),
            "//d/mine#2 - edit change 12 (text)".to_string(),
            "//d/other#2 - edit change 120 (text)".to_string(),
        ];
        assert_eq!(others_files(&before, 12), ["//d/user", "//d/other"]);
    }
}
