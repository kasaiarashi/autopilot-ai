//! Perforce. The worker makes each task's empty changelist, because the obvious command for that
//! (`p4 change -o | p4 change -i`) also moves every file of the user's default changelist into the new one.
//! Sessions open their files in it as they change them (`open`, `hook`). The worker then looks for changes
//! that nobody opened (`check`), and delivers the changelist itself (`submit`).

pub mod check;
pub mod hook;
pub mod login;
pub mod offline;
pub mod open;
pub mod submit;

use crate::agents::which;
use crate::store::normalized;
use crate::worker::process::{self, End, Output};
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::time::Duration;

/// A server that does not answer must not hang the worker or `job create`.
const TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);

struct Answer {
    succeeded: bool,
    output: String,
    errors: String,
}

/// Runs `p4` in a folder, so that its P4CONFIG file counts.
fn p4(folder: &Path, scratch: &Path, arguments: &[&str]) -> Result<Answer> {
    run(folder, scratch, arguments, None, TIMEOUT)
}

/// `p4` for a command that can take long, such as a scan of the workspace or a submit.
fn p4_timed(folder: &Path, scratch: &Path, arguments: &[&str], limit: Duration) -> Result<Answer> {
    run(folder, scratch, arguments, None, limit)
}

fn p4_with_input(
    folder: &Path,
    scratch: &Path,
    arguments: &[&str],
    input: Option<&str>,
) -> Result<Answer> {
    run(folder, scratch, arguments, input, TIMEOUT)
}

fn run(
    folder: &Path,
    scratch: &Path,
    arguments: &[&str],
    input: Option<&str>,
    limit: Duration,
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
    let end = running.wait(limit, POLL, || false)?;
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
            limit.as_secs()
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

/// The records of `p4 -ztag` output that describes several files. Each starts with its `depotFile`.
fn records(output: &str) -> Vec<String> {
    let mut all: Vec<String> = Vec::new();
    for line in output.lines() {
        if line.starts_with("... depotFile ") || all.is_empty() {
            all.push(String::new());
        }
        let record = all.last_mut().expect("just added");
        record.push_str(line);
        record.push('\n');
    }
    all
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
    Ok(answer.output.lines().map(str::to_string).collect())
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

/// The change of one open file, as `p4 diff` shows it.
pub fn difference_of(folder: &Path, scratch: &Path, depot: &str) -> Result<Vec<u8>> {
    let answer = p4(folder, scratch, &["diff", "-du", depot])?;
    if !answer.succeeded {
        bail!("p4 diff failed: {}", answer.errors.trim());
    }
    Ok(answer.output.into_bytes())
}

/// Closes one file of a changelist: it gets the depot's content again.
pub fn revert(folder: &Path, scratch: &Path, change: &str, file: &Path) -> Result<()> {
    let file = open::spec(file);
    let answer = p4(folder, scratch, &["revert", "-c", change, &file])?;
    if !answer.succeeded {
        bail!("p4 revert of {file} failed: {}", answer.errors.trim());
    }
    Ok(())
}

/// A local path as p4 takes it in a file argument.
pub fn file_spec(path: &Path) -> String {
    open::spec(path)
}

/// Writes one revision of a depot file to `target`.
pub fn print_to(folder: &Path, scratch: &Path, revision: &str, target: &Path) -> Result<()> {
    let target = target.to_string_lossy();
    let answer = p4(folder, scratch, &["print", "-q", "-o", &target, revision])?;
    if !answer.succeeded {
        bail!("p4 print of {revision} failed: {}", answer.errors.trim());
    }
    Ok(())
}

/// Moves every file of one changelist into another, and deletes the empty one.
pub fn move_all(folder: &Path, scratch: &Path, from: u32, to: u32) -> Result<()> {
    let target = to.to_string();
    for file in opened_in(folder, scratch, from)? {
        let answer = p4(folder, scratch, &["reopen", "-c", &target, &file])?;
        if !answer.succeeded {
            bail!("p4 reopen of {file} failed: {}", answer.errors.trim());
        }
    }
    delete_if_empty(folder, scratch, from);
    Ok(())
}

/// The local paths of every file that is open in this client.
pub fn opened_locally(folder: &Path, scratch: &Path) -> Result<Vec<std::path::PathBuf>> {
    let answer = p4(
        folder,
        scratch,
        &["-ztag", "fstat", "-Ro", "-T", "clientFile", "./..."],
    )?;
    Ok(answer
        .output
        .lines()
        .filter_map(|line| line.strip_prefix("... clientFile "))
        .map(|file| file.trim().into())
        .collect())
}

/// The depot files that were open before a session, except those of the task's own changelist.
pub fn others_files(opened_before: &[String], own: u32) -> Vec<&str> {
    // "//depot/a.txt#1 - edit change 12 (text)"
    let own = format!(" change {own} (");
    opened_before
        .iter()
        .filter(|line| !line.contains(&own))
        .filter_map(|line| line.split_once('#').map(|(file, _)| file))
        .collect()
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
