//! Perforce is back: the files that tasks wrote without it go into changelists. A file is opened only
//! when its content before the task was the synced revision, and when nothing wrote it after the task's
//! check. Tasks that share a file share a changelist. Running it again after a failure does no harm.

use super::deliver::{journal_file, unopened};
use super::guard;
use super::session::{Place, Shared};
use crate::perforce::check::Journal;
use crate::perforce::offline::{self, Kept, Offline};
use crate::perforce::open::{Known, State, Workspace};
use crate::perforce::submit::{self as p4, At};
use crate::perforce::{self};
use crate::store::{Status, Task, normalized};
use anyhow::{Context, Result, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::SystemTime;

struct Member {
    task: Task,
    offline: Offline,
    queued: u64,
    change: u32,
}

/// The tasks that wrote files without the server.
pub fn pending(shared: &Shared) -> Result<bool> {
    Ok(!members(shared)?.is_empty())
}

fn members(shared: &Shared) -> Result<Vec<Member>> {
    let mut all = Vec::new();
    for task in shared.dir.queue().tasks()? {
        if task.status == Status::Cancelled {
            continue;
        }
        let journal = Journal::load(&journal_file(shared, &task.id))?;
        if let Some(offline) = journal.offline {
            all.push(Member {
                task,
                offline,
                queued: journal.queued,
                change: journal.change,
            });
        }
    }
    all.sort_by_key(|member| member.offline.windows.first().map(|w| w.0));
    Ok(all)
}

/// Members that wrote a same file, directly or through another one.
fn groups(all: Vec<Member>) -> Vec<Vec<Member>> {
    let mut groups: Vec<(BTreeSet<String>, Vec<Member>)> = Vec::new();
    for member in all {
        let mut files: BTreeSet<String> = member.offline.files.keys().cloned().collect();
        let mut together = Vec::new();
        let mut index = 0;
        while index < groups.len() {
            if groups[index].0.is_disjoint(&files) {
                index += 1;
                continue;
            }
            let (more, members) = groups.remove(index);
            files.extend(more);
            together.extend(members);
        }
        together.push(member);
        groups.push((files, together));
    }
    groups
        .into_iter()
        .map(|(_, mut members)| {
            members.sort_by_key(|member| member.offline.windows.first().map(|w| w.0));
            members
        })
        .collect()
}

pub fn run(shared: &Shared, place: &Place) -> Result<()> {
    for group in groups(members(shared)?) {
        reconcile(shared, place, group)?;
    }
    let notice = shared.dir.root().join("p4-offline");
    if notice.exists() {
        super::session::remove_if_present(&notice)?;
        shared.log("Perforce is back: the offline work is in changelists");
    }
    Ok(())
}

fn workspace(shared: &Shared, place: &Place, change: Option<u32>) -> Workspace {
    Workspace {
        folder: place.folder.clone(),
        scratch: shared.job.temp.clone(),
        change,
        since: SystemTime::now(),
        journal: None,
        offline_allowed: false,
    }
}

/// What has to happen to one file.
enum Step {
    Nothing,
    Edit,
    Add,
    Delete,
}

/// True when the kept copy is the synced revision of the file.
fn is_revision(
    shared: &Shared,
    place: &Place,
    kept: &Path,
    file: &Path,
    known: &Known,
) -> Result<bool> {
    let synced = shared
        .job
        .temp
        .join(format!("synced-{}", std::process::id()));
    if synced.exists() {
        offline::set_read_only(&synced, false)?;
        std::fs::remove_file(&synced)?;
    }
    let name = format!(
        "{}#{}",
        perforce::file_spec(file),
        known.have.context("the file is not synced")?
    );
    perforce::print_to(&place.folder, &shared.job.temp, &name, &synced)?;
    let (mut before, mut depot) = (std::fs::read(kept)?, std::fs::read(&synced)?);
    offline::set_read_only(&synced, false)?;
    std::fs::remove_file(&synced)?;
    // Line endings differ between a workspace and what `print` writes on some systems.
    let text = ["text", "unicode", "utf"]
        .iter()
        .any(|kind| known.file_type.starts_with(kind));
    if text {
        before.retain(|byte| *byte != b'\r');
        depot.retain(|byte| *byte != b'\r');
    }
    Ok(before == depot)
}

/// What to do with a file, or why nothing may be done with it.
fn judge(
    shared: &Shared,
    place: &Place,
    kept: &Kept,
    after: &str,
    changes: &[u32],
) -> Result<std::result::Result<Step, String>> {
    let file = &kept.file;
    let name = file.display();
    let workspace = workspace(shared, place, None);
    let state = workspace.state(file)?;
    let exists = file.is_file();
    if matches!(state, State::Outside) {
        return Ok(Ok(Step::Nothing));
    }
    // Empty: the worker ended before it could note what the file held.
    if !after.is_empty() && guard::mark(file) != after {
        return Ok(Err(format!("{name} changed after the task's last session")));
    }
    let known = match state {
        State::Known(known) => known,
        _ if !exists => return Ok(Ok(Step::Nothing)),
        _ if kept.before.is_none() || kept.recent => return Ok(Ok(Step::Add)),
        _ => {
            return Ok(Err(format!(
                "{name} is not in Perforce and was there before the task"
            )));
        }
    };
    if known.action.is_some() {
        let ours = known
            .change
            .as_deref()
            .and_then(|n| n.parse().ok())
            .is_some_and(|n: u32| changes.contains(&n));
        return Ok(if ours {
            Ok(Step::Nothing)
        } else {
            Err(format!(
                "{name} is open in a changelist that is not this task's"
            ))
        });
    }
    if known.have.is_none() {
        return Ok(match (&kept.before, exists) {
            (None, true) if known.deleted_at_head => Ok(Step::Add),
            (None, false) => Ok(Step::Nothing),
            _ => Err(format!("{name} is on the server but was not synced")),
        });
    }
    let Some(before) = &kept.before else {
        return Ok(Err(format!(
            "{name} was deleted before the task, without being opened"
        )));
    };
    if !is_revision(shared, place, before, file, &known)? {
        return Ok(Err(format!(
            "{name} held changes that nobody had opened before the task wrote it. They are in {}",
            before.display()
        )));
    }
    if !exists {
        return Ok(Ok(Step::Delete));
    }
    if std::fs::read(file)? == std::fs::read(before)? {
        if kept.read_only {
            offline::set_read_only(file, true)?;
        }
        return Ok(Ok(Step::Nothing));
    }
    Ok(Ok(Step::Edit))
}

fn reconcile(shared: &Shared, place: &Place, group: Vec<Member>) -> Result<()> {
    // The one that goes on working holds the changelist, else the last.
    let leader = group
        .iter()
        .rposition(|m| m.task.status != Status::Delivering)
        .unwrap_or(group.len() - 1);
    let id = group[leader].task.id.clone();
    let changes: Vec<u32> = group.iter().map(|m| m.change).filter(|c| *c != 0).collect();

    // Each file as it was before the first of the group, and as the last one left it.
    let mut files: BTreeMap<&str, (Kept, &str)> = BTreeMap::new();
    for member in &group {
        for (name, kept) in &member.offline.files {
            files
                .entry(name)
                .and_modify(|(_, after)| *after = &kept.after)
                .or_insert_with(|| (kept.clone(), &kept.after));
        }
    }
    let mut steps = Vec::new();
    let mut problems = Vec::new();
    for (kept, after) in files.values() {
        match judge(shared, place, kept, after, &changes)? {
            Ok(step) => steps.push((kept, step)),
            Err(why) => problems.push(why),
        }
    }
    if !problems.is_empty() {
        let names: Vec<&str> = group.iter().map(|m| m.task.id.as_str()).collect();
        let why = format!(
            "Perforce is back, but the offline work of {} cannot go into a changelist by itself:\n{}\nThe files are on disk as the sessions left them, and are not open. Copies from before are in {}. Put them in order, then reopen or finish the task.",
            names.join(", "),
            problems.join("\n"),
            offline::copies(&journal_file(shared, &id)).display()
        );
        for member in &group {
            forget(shared, &member.task.id, false)?;
            shared.block(&member.task.id, &why, "its offline work needs you")?;
        }
        return Ok(());
    }

    let at = At {
        folder: &place.folder,
        scratch: &shared.job.temp,
    };
    let path = journal_file(shared, &id);
    let task = &group[leader].task;
    let mut change = group[leader].change;
    if change == 0 || p4::status(at, change)?.as_deref() != Some("pending") {
        let marker = perforce::marker(&shared.job.id, &id);
        change = perforce::task_changelist(&place.folder, &shared.job.temp, &marker, &task.title)?;
        Journal::update(&path, |journal| {
            journal.change = change;
            Ok(())
        })?;
    }
    for other in changes.iter().filter(|other| **other != change) {
        perforce::move_all(&place.folder, &shared.job.temp, *other, change)?;
    }
    let workspace = workspace(shared, place, Some(change));
    let number = change.to_string();
    for (kept, step) in steps {
        let file = perforce::file_spec(&kept.file);
        let plain = kept.file.to_string_lossy();
        let (arguments, action) = match step {
            Step::Nothing => continue,
            Step::Edit => (vec!["edit", "-c", &number, &file], "edit"),
            Step::Delete => (vec!["delete", "-c", &number, &file], "delete"),
            Step::Add => (vec!["add", "-f", "-c", &number, &plain], "add"),
        };
        let (_, output, errors) = workspace.say(&arguments)?;
        let opened = matches!(
            workspace.state(&kept.file)?,
            State::Known(known) if known.change.as_deref() == Some(number.as_str())
        );
        if !opened {
            bail!(
                "Perforce did not open {} for {action}: {} {}",
                kept.file.display(),
                output.trim(),
                errors.trim()
            );
        }
    }

    // What changed during the sessions without being opened: a script or a tool wrote it.
    let theirs: BTreeSet<String> =
        crate::store::read_json(&offline::theirs_file(&path))?.unwrap_or_default();
    let windows: Vec<(u64, u64)> = group
        .iter()
        .flat_map(|m| m.offline.windows.iter().copied())
        .collect();
    let during = |file: &Path| {
        std::fs::metadata(file)
            .and_then(|m| m.modified())
            .is_ok_and(|time| {
                let time = offline::millis(time);
                windows
                    .iter()
                    .any(|(start, end)| time >= *start && (*end == 0 || time <= *end))
            })
    };
    let missed: BTreeMap<_, _> = unopened(shared, place)?
        .into_iter()
        .filter(|(_, change)| !theirs.contains(&normalized(&change.file)) && during(&change.file))
        .collect();
    let holds = p4::holds(at, change)?;
    let sealed = p4::seal(&holds);
    // The earliest place of the group. A task that has to work again holds none: another delivery could
    // wait behind it while it depends on that delivery.
    let queued = group
        .iter()
        .map(|m| m.queued)
        .filter(|q| *q != 0)
        .min()
        .filter(|_| task.status == Status::Delivering && missed.is_empty())
        .unwrap_or(0);
    for (index, member) in group.iter().enumerate() {
        let other = &member.task.id;
        if index == leader {
            continue;
        }
        // Its files are on disk and in the leader's changelist: no task need wait for it, least of all
        // the leader, which may depend on it and still have work to do.
        forget(shared, other, true)?;
        Journal::update(&journal_file(shared, other), |journal| {
            journal.joined = id.clone();
            journal.change = 0;
            journal.queued = 0;
            journal.sealed.clear();
            Ok(())
        })?;
    }
    forget(shared, &id, false)?;
    Journal::update(&path, |journal| {
        journal.sealed = sealed;
        journal.queued = queued;
        journal.seen.extend(holds.iter().map(|o| o.file.clone()));
        journal.missed.extend(missed.clone());
        Ok(())
    })?;
    shared.log(&format!(
        "task {id}: its offline work is in changelist {change}"
    ));
    if !missed.is_empty() && task.status == Status::Delivering {
        let list: Vec<String> = missed
            .values()
            .map(|change| change.file.display().to_string())
            .collect();
        shared.count_failure(
            &id,
            &format!(
                "These files changed without being open while Perforce was offline, so they would not be delivered:\n{}\nFor each one that your task changed: `autopilot p4 claim --why \"<how you know>\" <local file>`. For each one that it did not change: `autopilot p4 disclaim --why \"<how you know>\" <local file>`. Claim nothing that you are not sure of: it can be the user's work.",
                list.join("\n")
            ),
        )?;
    }
    Ok(())
}

/// The task's offline record is dealt with. `free`: tasks that depend on it still need not wait for it.
fn forget(shared: &Shared, task: &str, free: bool) -> Result<()> {
    Journal::update(&journal_file(shared, task), |journal| {
        journal.offline = None;
        Ok(())
    })?;
    shared.dir.queue().update(task, |t| {
        t.offline = free;
        Ok(())
    })
}
