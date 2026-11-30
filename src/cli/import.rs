//! `task import`: takes over the queue of another task loop, from a JSON file with one entry for each item:
//! `{ "items": [ { "id", "title", "kind", "status", "owner", "acceptance", "result", "command" } ] }`.

use crate::say;
use crate::store::{Kind, NewTask, Queue, Status};
use crate::ui;
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::path::Path;

/// How many tasks of the new order a dry run names.
const SHOWN: usize = 10;

#[derive(Deserialize)]
struct File {
    items: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    id: String,
    #[serde(deserialize_with = "text")]
    title: String,
    /// `implement` (the default), `plan` or `command`.
    #[serde(default, deserialize_with = "text")]
    kind: String,
    /// `open`, `active`, `done` or `parked`.
    status: String,
    /// An order of the user. It goes before the other open items.
    #[serde(default)]
    owner: bool,
    #[serde(default, deserialize_with = "text")]
    acceptance: String,
    #[serde(default, deserialize_with = "text")]
    result: String,
    /// The arguments of a command item.
    #[serde(default)]
    command: Option<Vec<String>>,
}

/// A text that the file may leave as `null`.
fn text<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

/// An argument as the platform shell takes it.
fn quoted(argument: &str) -> String {
    if argument.contains([' ', '"']) {
        format!("\"{}\"", argument.replace('"', "\\\""))
    } else {
        argument.to_string()
    }
}

/// The tasks with the state each one gets, in the order of the new queue: what is done, then the active
/// item, then the user's open items, then the other open ones, each group as listed; parked ones last.
/// None is a priority task, so that a later order still runs first.
fn convert(items: Vec<Item>, command_prefix: &str) -> Result<Vec<(NewTask, Status, String)>> {
    let mut groups: [Vec<(NewTask, Status, String)>; 5] = Default::default();
    for item in items {
        let (group, status, result) = match item.status.as_str() {
            "done" => (0, Status::Done, item.result.clone()),
            "active" => (1, Status::Open, String::new()),
            "open" => (if item.owner { 2 } else { 3 }, Status::Open, String::new()),
            "parked" => (
                4,
                Status::Blocked,
                format!("Parked in the old queue: {}", item.result),
            ),
            other => bail!("item '{}' has the unknown status '{other}'", item.id),
        };
        let mut task = NewTask {
            id: Some(item.id.clone()),
            // One line: a title appears in lists and in every prompt.
            title: item.title.split_whitespace().collect::<Vec<_>>().join(" "),
            acceptance: item.acceptance,
            ..Default::default()
        };
        match item.kind.as_str() {
            "" | "implement" | "work" => {}
            "plan" => task.kind = Kind::Plan,
            "command" => {
                let arguments = item.command.unwrap_or_default();
                if arguments.is_empty() && status != Status::Done {
                    bail!("the command item '{}' has no command", item.id);
                }
                if !arguments.is_empty() {
                    task.kind = Kind::Command;
                    let mut words = vec![command_prefix.to_string()];
                    words.extend(arguments.iter().map(|a| quoted(a)));
                    task.command = Some(words.join(" ").trim().to_string());
                }
            }
            other => bail!("item '{}' has the unknown kind '{other}'", item.id),
        }
        groups[group].push((task, status, result));
    }
    Ok(groups.into_iter().flatten().collect())
}

pub fn import(queue: &Queue, from: &Path, command_prefix: &str, dry_run: bool) -> Result<()> {
    let text =
        std::fs::read_to_string(from).with_context(|| format!("cannot read {}", from.display()))?;
    let file: File = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .context("this is not a queue file with an `items` list")?;
    let tasks = convert(file.items, command_prefix)?;
    let count = |status| tasks.iter().filter(|(_, s, _)| *s == status).count();
    let summary = format!(
        "{} items: {} open, {} blocked, {} done",
        tasks.len(),
        count(Status::Open),
        count(Status::Blocked),
        count(Status::Done)
    );
    let first: Vec<String> = tasks
        .iter()
        .filter(|(_, status, _)| *status == Status::Open)
        .take(SHOWN)
        .map(|(task, ..)| format!("{} {}", task.id.as_deref().unwrap_or(""), task.title))
        .collect();
    queue.import(tasks, dry_run)?;
    say!("{summary}");
    say!("The open tasks run in this order:");
    for line in first {
        say!("  {}", ui::clip(&line, 100));
    }
    if dry_run {
        say!("{}", ui::warn("Dry run: nothing was added."));
    } else {
        say!("{}", ui::ok("Imported."));
    }
    Ok(())
}
