//! Opens a session's files in its task's changelist: edit, add, delete and move. Two rules hold for each.
//! A file is taken only when nobody else's work can be in it. And what happened is read back from the
//! server, because p4 often exits with 0 when it refuses.

use super::{field, p4};
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What a session may do to files.
#[derive(Debug, Clone)]
pub struct Workspace {
    /// Where `p4` runs, so that the P4CONFIG file of the workspace counts.
    pub folder: PathBuf,
    pub scratch: PathBuf,
    /// The changelist of the session's task. `None`: the session changes no files.
    pub change: Option<u32>,
    /// A file that is not in Perforce and was last written before this moment is not the session's.
    pub since: SystemTime,
    /// The task's journal, where a refusal because of another changelist is noted.
    pub journal: Option<PathBuf>,
    /// The session goes on when the server cannot be asked.
    pub offline_allowed: bool,
}

/// What Perforce says about a local file.
#[derive(Debug, PartialEq, Eq)]
pub enum State {
    /// Outside the client's root or its view: no concern of Perforce.
    Outside,
    /// In the view, and unknown to the server.
    Untracked,
    Known(Known),
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Known {
    /// How the file is open in this client, such as `edit` or `move/add`.
    pub action: Option<String>,
    /// The changelist it is open in: a number, or `default`.
    pub change: Option<String>,
    pub have: Option<u32>,
    pub head: Option<u32>,
    /// The newest revision deleted the file.
    pub deleted_at_head: bool,
    pub file_type: String,
}

/// A refusal is an answer, not a failure of the check: its text goes to the session.
#[derive(Debug)]
pub enum Answer {
    Done,
    Refused(String),
}

/// A path as p4 takes it: these four characters mean something else in a file argument.
pub(super) fn spec(path: &Path) -> String {
    path.to_string_lossy()
        .replace('%', "%25")
        .replace('@', "%40")
        .replace('#', "%23")
        .replace('*', "%2A")
}

impl Workspace {
    /// True when this depot path is open in the session's changelist.
    pub(super) fn holds(&self, depot: &str) -> Result<bool> {
        let answer = p4(
            &self.folder,
            &self.scratch,
            &["-ztag", "fstat", "-T", "depotFile,action,change", depot],
        )?;
        Ok(field(&answer.output, "action").is_some()
            && field(&answer.output, "change").map(str::to_string) == self.own())
    }

    /// Runs p4 and returns everything it said.
    pub(crate) fn say(&self, arguments: &[&str]) -> Result<(bool, String, String)> {
        let answer = p4(&self.folder, &self.scratch, arguments)?;
        Ok((answer.succeeded, answer.output, answer.errors))
    }

    pub fn state(&self, path: &Path) -> Result<State> {
        let file = spec(path);
        let (_, output, errors) = self.say(&[
            "-ztag",
            "fstat",
            "-T",
            "depotFile,headAction,headType,type,haveRev,headRev,action,change",
            &file,
        ])?;
        if field(&output, "depotFile").is_some() {
            let number = |name| field(&output, name).and_then(|text| text.parse().ok());
            return Ok(State::Known(Known {
                action: field(&output, "action").map(str::to_string),
                change: field(&output, "change").map(str::to_string),
                have: number("haveRev"),
                head: number("headRev"),
                deleted_at_head: field(&output, "headAction")
                    .is_some_and(|action| action.contains("delete")),
                file_type: field(&output, "headType")
                    .or_else(|| field(&output, "type"))
                    .unwrap_or_default()
                    .to_string(),
            }));
        }
        let said = format!("{output}\n{errors}");
        if said.contains("is not under client's root") || said.contains("not in client view") {
            Ok(State::Outside)
        } else if said.contains("no such file(s)") {
            Ok(State::Untracked)
        } else {
            // A server that is down says nothing about the file: nothing may be assumed.
            bail!(
                "p4 fstat gave no answer for {}: {}",
                path.display(),
                said.trim()
            )
        }
    }

    /// True when P4IGNORE keeps the file out of Perforce.
    pub fn ignored(&self, path: &Path) -> Result<bool> {
        let (succeeded, output, errors) = self.say(&["ignores", "-i", &path.to_string_lossy()])?;
        if !succeeded {
            bail!("p4 ignores failed: {}", errors.trim());
        }
        Ok(output.trim_end().ends_with(" ignored"))
    }

    /// Whether `p4 diff` names the file: `-se` for changed content, `-sd` for a file that is gone. Both
    /// look at files that are not open.
    fn differs(&self, how: &str, path: &Path) -> Result<bool> {
        let (succeeded, output, errors) = self.say(&["diff", how, &spec(path)])?;
        if !succeeded {
            bail!("p4 diff failed: {}", errors.trim());
        }
        Ok(!output.trim().is_empty())
    }

    fn own(&self) -> Option<String> {
        self.change.map(|number| number.to_string())
    }

    /// True when the file is open in the session's changelist.
    fn is_ours(&self, known: &Known) -> bool {
        known.action.is_some() && known.change == self.own()
    }

    fn number(&self) -> Result<String> {
        self.own()
            .context("this session changes no files: it has no changelist")
    }

    fn open_elsewhere(&self, path: &Path, known: &Known) -> Answer {
        // Noted, so that a task that needs a file of an earlier delivery can wait for it.
        if let (Some(journal), Some(number)) = (
            &self.journal,
            known.change.as_deref().and_then(|n| n.parse::<u32>().ok()),
        ) {
            // A note that cannot be written must not change the answer.
            let _ = super::check::Journal::update(journal, |journal| {
                if !journal.refused.contains(&number) {
                    journal.refused.push(number);
                }
                Ok(())
            });
        }
        let place = match known.change.as_deref() {
            Some("default") | None => "the default changelist".to_string(),
            Some(number) => format!("changelist {number}"),
        };
        Answer::Refused(format!(
            "{} is open in {place}, which is not this task's: it holds someone else's work, or work that waits to be delivered. Leave the file as it is. If the task needs it, block the task and name the file and the changelist.",
            path.display()
        ))
    }

    /// True when the file was written after the session began.
    fn written_by_session(&self, path: &Path) -> Result<bool> {
        let written = std::fs::metadata(path)?.modified()?;
        Ok(written >= self.since)
    }

    /// Why a file that the server knows, and that is not open, must not be taken as it is.
    fn unopened_work(&self, path: &Path) -> Result<Option<String>> {
        let why = if !path.exists() {
            "was deleted without being opened"
        } else if self.differs("-se", path)? {
            "differs from the revision that was synced, but nobody opened it"
        } else {
            return Ok(None);
        };
        Ok(Some(format!(
            "{} {why}: it can be someone's unsaved work. Leave it as it is. If the task needs it, block the task and name the file. (Open a file before a shell command or a tool changes it.)",
            path.display()
        )))
    }

    /// Reads back where the file is. p4 can refuse and still exit with 0.
    fn confirm(&self, path: &Path, actions: &[&str], said: &str) -> Result<Answer> {
        if let State::Known(known) = self.state(path)?
            && self.is_ours(&known)
            && known
                .action
                .as_deref()
                .is_some_and(|a| actions.contains(&a))
        {
            return Ok(Answer::Done);
        }
        Ok(Answer::Refused(format!(
            "Perforce did not open {}: {}",
            path.display(),
            said.trim()
        )))
    }

    fn run_and_confirm(&self, arguments: &[&str], path: &Path, actions: &[&str]) -> Result<Answer> {
        let (_, output, errors) = self.say(arguments)?;
        self.confirm(path, actions, &format!("{output}\n{errors}"))
    }

    /// To call before a tool writes the file. A file that the server knows is opened now. A new one is
    /// let through, and `after_write` adds it.
    pub fn before_write(&self, path: &Path) -> Result<Answer> {
        // The temp folder is the session's own, with a server or without.
        if self.is_scratch(path) {
            return Ok(Answer::Done);
        }
        let answer = self.either(
            || self.open_before_write(path),
            || self.keep_before_write(path),
        )?;
        self.note_seen(path, &answer)?;
        Ok(answer)
    }

    fn is_scratch(&self, path: &Path) -> bool {
        let folder = format!("{}/", crate::store::normalized(&self.scratch));
        crate::store::normalized(path).starts_with(&folder)
            && !path
                .components()
                .any(|c| c == std::path::Component::ParentDir)
    }

    /// Notes a file of the task, so that it is known as its own later, without the server.
    fn note_seen(&self, path: &Path, answer: &Answer) -> Result<()> {
        if let (Some(journal), Answer::Done) = (&self.journal, answer)
            && path.exists()
        {
            super::check::Journal::update(journal, |journal| {
                journal.seen.insert(path.to_path_buf());
                Ok(())
            })?;
        }
        Ok(())
    }

    fn open_before_write(&self, path: &Path) -> Result<Answer> {
        match self.state(path)? {
            State::Outside => Ok(Answer::Done),
            State::Untracked => self.check_new(path),
            State::Known(known) => {
                if self.is_ours(&known) {
                    return if known
                        .action
                        .as_deref()
                        .is_some_and(|a| a.ends_with("delete"))
                    {
                        Ok(Answer::Refused(format!(
                            "{} is open for delete in this task. Undo that first.",
                            path.display()
                        )))
                    } else {
                        Ok(Answer::Done)
                    };
                }
                if known.action.is_some() {
                    return Ok(self.open_elsewhere(path, &known));
                }
                if known.deleted_at_head && known.have.is_none() {
                    return self.check_new(path);
                }
                if known.have.is_none() {
                    return Ok(Answer::Refused(format!(
                        "{} is on the server but not synced to this workspace. Block the task and say so.",
                        path.display()
                    )));
                }
                self.edit_clean(path, &known)
            }
        }
    }

    /// Brings one file up to date, if it is not open and not changed: a safe sync replaces nothing else.
    pub fn sync_safely(&self, path: &Path) -> Result<()> {
        self.say(&["sync", "-s", &spec(path)])?;
        Ok(())
    }

    /// Opens a file that the server knows and nobody has open.
    fn edit_clean(&self, path: &Path, known: &Known) -> Result<Answer> {
        let Some(number) = self.own() else {
            return Ok(Self::read_only(path));
        };
        if let Some(why) = self.unopened_work(path)? {
            return Ok(Answer::Refused(why));
        }
        let file = spec(path);
        // Perforce cannot merge an exclusive binary: an old one must be new before it is edited. A safe
        // sync (-s) never replaces a changed file.
        if known.file_type.contains('l') && known.have < known.head {
            let (_, _, errors) = self.say(&["sync", "-s", &file])?;
            if !matches!(self.state(path)?, State::Known(now) if now.have == now.head) {
                return Ok(Answer::Refused(format!(
                    "{} is out of date and could not be brought up to date: {}",
                    path.display(),
                    errors.trim()
                )));
            }
        }
        self.run_and_confirm(&["edit", "-c", &number, &file], path, &["edit"])
    }

    fn read_only(path: &Path) -> Answer {
        Answer::Refused(format!(
            "This session changes no files of the project, so {} stays as it is. Put temporary files in the job's temp folder.",
            path.display()
        ))
    }

    /// A file that the server does not have, or has deleted.
    fn check_new(&self, path: &Path) -> Result<Answer> {
        if self.ignored(path)? {
            return Ok(Answer::Done);
        }
        if self.change.is_none() {
            return Ok(Self::read_only(path));
        }
        if path.exists() && !self.written_by_session(path)? {
            return Ok(Answer::Refused(format!(
                "{} is not in Perforce and was there before this session: it can be someone's work. Leave it as it is, or block the task and name it.",
                path.display()
            )));
        }
        Ok(Answer::Done)
    }

    /// To call after a tool wrote the file: a new file is added to the changelist.
    pub fn after_write(&self, path: &Path) -> Result<Answer> {
        if self.is_scratch(path) {
            return Ok(Answer::Done);
        }
        let answer = self.either(|| self.open_after_write(path), || Ok(Answer::Done))?;
        self.note_seen(path, &answer)?;
        Ok(answer)
    }

    fn open_after_write(&self, path: &Path) -> Result<Answer> {
        match self.state(path)? {
            State::Outside => Ok(Answer::Done),
            State::Known(known) if known.action.is_some() => {
                if self.is_ours(&known) {
                    Ok(Answer::Done)
                } else {
                    Ok(self.open_elsewhere(path, &known))
                }
            }
            State::Known(known) if !(known.deleted_at_head && known.have.is_none()) => {
                Ok(Answer::Refused(format!(
                    "{} was written without being opened. It is not part of this task's changelist.",
                    path.display()
                )))
            }
            _ => self.add(path),
        }
    }

    /// Adds a file that the session made.
    pub fn add(&self, path: &Path) -> Result<Answer> {
        let answer = self.either(|| self.open_add(path), || self.keep_new(path))?;
        self.note_seen(path, &answer)?;
        Ok(answer)
    }

    fn open_add(&self, path: &Path) -> Result<Answer> {
        if !path.is_file() {
            return Ok(Answer::Refused(format!("{} is not a file", path.display())));
        }
        match self.state(path)? {
            State::Outside => {
                return Ok(Answer::Refused(format!(
                    "{} is not part of the Perforce workspace",
                    path.display()
                )));
            }
            State::Known(known) if self.is_ours(&known) => return Ok(Answer::Done),
            State::Known(known) if known.action.is_some() => {
                return Ok(self.open_elsewhere(path, &known));
            }
            State::Known(known) if !(known.deleted_at_head && known.have.is_none()) => {
                return Ok(Answer::Refused(format!(
                    "{} is on the server already: edit it, do not add it",
                    path.display()
                )));
            }
            State::Known(_) | State::Untracked => {}
        }
        // An ignored file stays out of Perforce, and that is no fault.
        if self.ignored(path)? {
            return Ok(Answer::Done);
        }
        if let Answer::Refused(why) = self.check_new(path)? {
            return Ok(Answer::Refused(why));
        }
        let number = self.number()?;
        // `-f` takes a name with @#%* as it is, so this one argument is not encoded.
        let plain = path.to_string_lossy();
        self.run_and_confirm(&["add", "-f", "-c", &number, &plain], path, &["add"])
    }

    /// Deletes a file, on disk and in the task's changelist.
    pub fn delete(&self, path: &Path) -> Result<Answer> {
        self.either(|| self.open_delete(path), || self.keep_and_delete(path))
    }

    fn open_delete(&self, path: &Path) -> Result<Answer> {
        let number = self.number()?;
        let file = spec(path);
        let remove = || {
            std::fs::remove_file(path).with_context(|| format!("cannot delete {}", path.display()))
        };
        match self.state(path)? {
            State::Outside => remove().map(|()| Answer::Done),
            State::Untracked => match self.check_new(path)? {
                Answer::Done => remove().map(|()| Answer::Done),
                refused => Ok(refused),
            },
            State::Known(known) if self.is_ours(&known) => match known.action.as_deref() {
                Some("delete") => Ok(Answer::Done),
                // Opened by this task: first back to not open, with the file kept.
                Some("edit") => {
                    self.say(&["revert", "-k", "-c", &number, &file])?;
                    self.run_and_confirm(&["delete", "-c", &number, &file], path, &["delete"])
                }
                Some("add") => {
                    self.say(&["revert", "-k", "-c", &number, &file])?;
                    remove().map(|()| Answer::Done)
                }
                other => Ok(Answer::Refused(format!(
                    "{} is open for {}: delete is not possible here",
                    path.display(),
                    other.unwrap_or("something else")
                ))),
            },
            State::Known(known) if known.action.is_some() => Ok(self.open_elsewhere(path, &known)),
            State::Known(_) => match self.unopened_work(path)? {
                Some(why) => Ok(Answer::Refused(why)),
                None => self.run_and_confirm(&["delete", "-c", &number, &file], path, &["delete"]),
            },
        }
    }

    /// Moves or renames a file, keeping its history.
    pub fn rename(&self, from: &Path, to: &Path) -> Result<Answer> {
        let answer = self.either(
            || self.open_rename(from, to),
            || self.keep_and_move(from, to),
        )?;
        self.note_seen(to, &answer)?;
        Ok(answer)
    }

    fn open_rename(&self, from: &Path, to: &Path) -> Result<Answer> {
        let number = self.number()?;
        if to.exists() {
            return Ok(Answer::Refused(format!("{} exists already", to.display())));
        }
        match self.state(to)? {
            State::Outside => {
                return Ok(Answer::Refused(format!(
                    "{} is not part of the Perforce workspace",
                    to.display()
                )));
            }
            State::Known(known) if known.action.is_some() => {
                return Ok(self.open_elsewhere(to, &known));
            }
            State::Known(_) | State::Untracked => {}
        }
        if let Answer::Refused(why) = self.before_write(from)? {
            return Ok(Answer::Refused(why));
        }
        if !matches!(self.state(from)?, State::Known(known) if self.is_ours(&known)) {
            return Ok(Answer::Refused(format!(
                "{} is not in Perforce: move it as an ordinary file, then add it",
                from.display()
            )));
        }
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let (source, target) = (spec(from), spec(to));
        self.run_and_confirm(
            &["move", "-c", &number, &source, &target],
            to,
            // A file that this task added stays an add under its new name.
            &["move/add", "add"],
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_characters_are_encoded() {
        assert_eq!(spec(Path::new("a/n%1#@*.txt")), "a/n%251%23%40%2A.txt");
    }
}
