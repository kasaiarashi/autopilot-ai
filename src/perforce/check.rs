//! Finds the changes that no changelist holds. Where files are always writable, a script, a build or a tool
//! can change one without opening it: Perforce says nothing, and the change would never be delivered.
//!
//! Before a session, `p4 reconcile -n` lists what already differs without being open: that is the user's.
//! What is new after the session was missed. autopilot cannot tell who wrote such a file, so it never
//! takes one by itself: the task's next session claims it, with a reason, or says that it is not its own.
//! What differed before can never be claimed.

use super::open::Workspace;
use super::{field, p4_timed, records};
use crate::store::{self, lock};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// A file that differs from the depot and is not open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unopened {
    /// The local path.
    pub file: PathBuf,
    /// `edit`, `add` or `delete`.
    pub action: String,
    /// A mark of the content: it changes when the file does.
    pub mark: String,
}

/// The changes by depot path.
pub type Changes = BTreeMap<String, Unopened>;

/// What autopilot knows about the files of one task, from its first session to its delivery.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Journal {
    /// The task's changelist. 0 before there is one.
    pub change: u32,
    /// What differed before the current session.
    pub baseline: Changes,
    /// A session started and what it left has not been looked at yet. Only then does `baseline` hold.
    pub in_session: bool,
    /// Changed during a session of this task and not opened. Open until claimed or disclaimed.
    pub missed: Changes,
    /// Changes that a session said are not the task's, with the content they had then.
    pub disclaimed: Changes,
    /// What was claimed or disclaimed, and why.
    pub decisions: Vec<String>,
    /// Changelists whose files a session of the task asked for and did not get.
    pub refused: Vec<u32>,
    /// Where the task stands in the line of deliveries. 0: not in it.
    pub queued: u64,
    /// The open files of the changelist and their content, when the session ended.
    pub sealed: BTreeMap<String, String>,
    /// A submit was started and its end is not known.
    pub submitting: bool,
    /// The changelist as it was submitted.
    pub submitted: Option<u32>,
    /// What sessions wrote while the server could not be asked, until it is in a changelist.
    pub offline: Option<super::offline::Offline>,
    /// The files that sessions of the task opened.
    pub seen: std::collections::BTreeSet<PathBuf>,
    /// The task whose changelist holds this task's files too. Empty: its own.
    pub joined: String,
}

impl Journal {
    pub fn load(path: &Path) -> Result<Self> {
        Ok(store::read_json(path)?.unwrap_or_default())
    }

    /// One change of the journal. The worker and the commands of sessions change it.
    pub fn update<T>(path: &Path, change: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let _guard = lock(&path.with_extension("lock"))?;
        let mut journal = Self::load(path)?;
        let value = change(&mut journal)?;
        store::write_json(path, &journal)?;
        Ok(value)
    }
}

/// Where to look, and what to leave out.
pub struct Scan<'a> {
    pub folder: &'a Path,
    pub scratch: &'a Path,
    /// The file arguments of the preview, such as `./...`.
    pub scopes: &'a [String],
    /// autopilot's own folders: what is in them is no change of the project.
    pub own: &'a [PathBuf],
    pub timeout: Duration,
}

impl Scan<'_> {
    /// The changes that are not open. An error means that nothing is known, never that there are none.
    pub fn unopened(&self) -> Result<Changes> {
        let own: Vec<String> = self
            .own
            .iter()
            .map(|folder| format!("{}/", store::normalized(folder)))
            .collect();
        let mut changes = Changes::new();
        for scope in self.scopes {
            // Not `-m`: it trusts file times, and it misses edits.
            let answer = p4_timed(
                self.folder,
                self.scratch,
                &["-ztag", "reconcile", "-n", "-a", "-e", "-d", scope],
                self.timeout,
            )?;
            let said = format!("{}\n{}", answer.output, answer.errors);
            let nothing = said.contains("no file(s) to reconcile");
            if !answer.succeeded && !nothing {
                bail!("p4 reconcile -n {scope} failed: {}", said.trim());
            }
            for record in records(&answer.output) {
                let (Some(depot), Some(file), Some(action)) = (
                    field(&record, "depotFile"),
                    field(&record, "clientFile"),
                    field(&record, "action"),
                ) else {
                    continue;
                };
                let file = PathBuf::from(file);
                let spelled = store::normalized(&file);
                if own.iter().any(|folder| spelled.starts_with(folder)) {
                    continue;
                }
                changes.insert(
                    depot.to_string(),
                    Unopened {
                        mark: crate::worker::guard::mark(&file),
                        file,
                        action: action.to_string(),
                    },
                );
            }
        }
        Ok(changes)
    }
}

/// Starts a session: what differs now is the user's, except what the task still has to account for.
pub fn begin(journal: &mut Journal, now: Changes) {
    journal.in_session = true;
    journal.baseline = now
        .into_iter()
        .filter(|(depot, _)| !journal.missed.contains_key(depot))
        .collect();
}

/// What a finished session left.
#[derive(Debug, Default)]
pub struct Found {
    /// Files that the task has to claim or disclaim before it can be delivered.
    pub missed: Vec<String>,
    /// Files that differed before the session and changed during it. They stay the user's.
    pub changed_users: Vec<String>,
}

/// Compares what differs now with what differed before the session, and records what the task missed.
pub fn finish(journal: &mut Journal, now: Changes) -> Found {
    let mut found = Found::default();
    let mut missed = Changes::new();
    for (depot, change) in now {
        if let Some(before) = journal.baseline.get(&depot) {
            if before.mark != change.mark {
                found.changed_users.push(depot);
            }
            continue;
        }
        let disowned = journal
            .disclaimed
            .get(&depot)
            .is_some_and(|d| d.mark == change.mark);
        if !disowned {
            found.missed.push(depot.clone());
            missed.insert(depot, change);
        }
    }
    // What is open now, or back to the depot's content, is no longer missed.
    journal.missed = missed;
    journal.in_session = false;
    found
}

/// The missed change that a path names.
fn named(journal: &Journal, path: &Path) -> Result<(String, Unopened)> {
    let wanted = store::normalized(path);
    let matches = |change: &Unopened| store::normalized(&change.file) == wanted;
    if let Some((depot, change)) = journal.missed.iter().find(|(_, c)| matches(c)) {
        return Ok((depot.clone(), change.clone()));
    }
    if journal.baseline.values().any(matches) {
        bail!(
            "{} differed before this session started: it is not this task's and cannot be claimed",
            path.display()
        );
    }
    bail!(
        "{} is not among the files that this task missed",
        path.display()
    )
}

fn reason(why: &str) -> Result<&str> {
    let why = why.trim();
    if why.is_empty() {
        bail!("say why: how you know whether this task made the change");
    }
    Ok(why)
}

/// Takes a missed change into the task's changelist.
pub fn claim(workspace: &Workspace, journal: &Path, path: &Path, why: &str) -> Result<()> {
    let why = reason(why)?;
    let number = workspace
        .change
        .context("this session changes no files: it has no changelist")?
        .to_string();
    Journal::update(journal, |journal| {
        let (depot, change) = named(journal, path)?;
        let flag = match change.action.as_str() {
            "add" => "-a",
            "delete" => "-d",
            _ => "-e",
        };
        // Only this file: the depot path names it alone.
        let said = workspace.say(&["reconcile", "-c", &number, flag, &depot])?;
        if !workspace.holds(&depot)? {
            bail!(
                "Perforce did not open {depot}: {} {}",
                said.1.trim(),
                said.2.trim()
            );
        }
        journal.missed.remove(&depot);
        journal.seen.insert(change.file.clone());
        journal.decisions.push(format!("claimed {depot}: {why}"));
        Ok(())
    })
}

/// Says that a missed change is not the task's. The file stays as it is and is not delivered.
pub fn disclaim(journal: &Path, path: &Path, why: &str) -> Result<()> {
    let why = reason(why)?;
    Journal::update(journal, |journal| {
        let (depot, change) = named(journal, path)?;
        journal.missed.remove(&depot);
        journal.decisions.push(format!("disclaimed {depot}: {why}"));
        journal.disclaimed.insert(depot, change);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn changes(of: &[(&str, &str)]) -> Changes {
        of.iter()
            .map(|(name, mark)| {
                let change = Unopened {
                    file: PathBuf::from(name),
                    action: "edit".into(),
                    mark: (*mark).into(),
                };
                (format!("//d/{name}"), change)
            })
            .collect()
    }

    #[test]
    fn what_was_there_before_is_never_missed_and_what_was_missed_never_becomes_the_users() {
        let mut journal = Journal::default();
        begin(&mut journal, changes(&[("user", "1")]));
        let found = finish(&mut journal, changes(&[("user", "2"), ("made", "1")]));
        assert_eq!(found.missed, ["//d/made"]);
        assert_eq!(found.changed_users, ["//d/user"]);
        // The next session sees both. Only the user's is its baseline.
        begin(&mut journal, changes(&[("user", "2"), ("made", "1")]));
        assert!(!journal.baseline.contains_key("//d/made"));
        let found = finish(&mut journal, changes(&[("user", "2"), ("made", "1")]));
        assert_eq!(found.missed, ["//d/made"]);
        assert!(named(&journal, Path::new("user")).is_err());
        // Disowned content stays disowned; new content counts again.
        let (depot, change) = named(&journal, Path::new("made")).unwrap();
        journal.disclaimed.insert(depot, change);
        assert!(
            finish(&mut journal, changes(&[("made", "1")]))
                .missed
                .is_empty()
        );
        assert_eq!(
            finish(&mut journal, changes(&[("made", "9")])).missed.len(),
            1
        );
        // A file that went back to the depot's content is gone from the list.
        assert!(finish(&mut journal, Changes::new()).missed.is_empty());
        assert!(journal.missed.is_empty());
    }
}
