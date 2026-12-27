//! Work while Perforce cannot be asked: the server does not answer, or the login has expired. Sessions go
//! on. Before a file is written, its content is kept. When the server is back, the worker opens the files
//! (`worker::reconnect`), after it has checked that each one held no work of anyone else: what was kept
//! must be the revision that was synced.

use super::check::Journal;
use super::open::{Answer, Workspace};
use super::p4;
use crate::store::{self, normalized};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// What a task did without the server, until it is in a changelist.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Offline {
    /// The files that sessions wrote, by their normalized path.
    pub files: BTreeMap<String, Kept>,
    /// When sessions ran, in milliseconds since 1970: a file written just before one is not its work.
    /// An end of 0: it runs still.
    pub windows: Vec<(u64, u64)>,
}

/// A file as it was before the task first wrote it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Kept {
    pub file: PathBuf,
    /// The copy of its content then. `None`: there was no such file.
    pub before: Option<PathBuf>,
    /// It was last written after the session began, so a new file among these is the session's.
    pub recent: bool,
    pub read_only: bool,
    /// The mark of its content when the last session ended.
    pub after: String,
}

pub fn now() -> u64 {
    millis(SystemTime::now())
}

pub fn millis(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Starts to keep what a session writes. Nothing changes when the session does so already.
pub fn begin(journal: &Path, since: u64) -> Result<()> {
    Journal::update(journal, |journal| {
        let offline = journal.offline.get_or_insert_default();
        if offline.windows.last().is_none_or(|(_, end)| *end != 0) {
            offline.windows.push((since, 0));
        }
        Ok(())
    })
}

/// Ends the session's time and notes what each file holds now.
pub fn end(journal: &Path) -> Result<()> {
    Journal::update(journal, |journal| {
        journal.in_session = false;
        if let Some(offline) = &mut journal.offline {
            if let Some(window) = offline.windows.last_mut()
                && window.1 == 0
            {
                window.1 = now();
            }
            for kept in offline.files.values_mut() {
                kept.after = crate::worker::guard::mark(&kept.file);
            }
        }
        Ok(())
    })
}

/// The folder for the copies of a task's files.
pub fn copies(journal: &Path) -> PathBuf {
    let name = journal.file_stem().unwrap_or_default().to_string_lossy();
    journal.with_file_name("offline").join(name.as_ref())
}

/// The list of files that held open or unopened changes when the server was last asked. It lies beside
/// the journals.
pub fn theirs_file(journal: &Path) -> PathBuf {
    journal.with_file_name("p4-theirs.json")
}

pub fn set_read_only(path: &Path, read_only: bool) -> Result<()> {
    let mut permissions = std::fs::metadata(path)?.permissions();
    if permissions.readonly() == read_only {
        return Ok(());
    }
    // Elsewhere than on Windows, `set_readonly(false)` would let everyone write: only the owner may.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = permissions.mode();
        permissions.set_mode(if read_only {
            mode & !0o222
        } else {
            mode | 0o200
        });
    }
    #[cfg(not(unix))]
    permissions.set_readonly(read_only);
    std::fs::set_permissions(path, permissions)
        .with_context(|| format!("cannot change the attributes of {}", path.display()))
}

impl Workspace {
    /// True while this session keeps copies and asks the server nothing.
    pub fn is_offline(&self) -> Result<bool> {
        Ok(match &self.journal {
            Some(journal) => Journal::load(journal)?.offline.is_some(),
            None => false,
        })
    }

    /// Runs `online`. A server that cannot be asked makes the session go offline, when the job allows it.
    pub(super) fn either(
        &self,
        online: impl FnOnce() -> Result<Answer>,
        offline: impl Fn() -> Result<Answer>,
    ) -> Result<Answer> {
        if self.is_offline()? {
            return offline();
        }
        let error = match online() {
            Ok(answer) => return Ok(answer),
            Err(error) => error,
        };
        let Some(journal) = self.journal.as_ref().filter(|_| self.offline_allowed) else {
            return Err(error);
        };
        let at = super::submit::At {
            folder: &self.folder,
            scratch: &self.scratch,
        };
        if super::submit::server(at)? == super::submit::Server::Ready {
            return Err(error);
        }
        begin(journal, millis(self.since))?;
        offline()
    }

    /// True for a file that no changelist would hold: outside the project, autopilot's own, or ignored.
    fn no_concern(&self, journal: &Path, path: &Path) -> bool {
        let file = normalized(path);
        let under = |folder: &Path| file.starts_with(&format!("{}/", normalized(folder)));
        !under(&self.folder)
            || under(&self.scratch)
            || under(&self.folder.join(store::DATA_FOLDER))
            || journal.parent().is_some_and(under)
            // P4IGNORE is read on this computer. When p4 cannot say, the file is kept, which is safe.
            || p4(&self.folder, &self.scratch, &["ignores", "-i", &path.to_string_lossy()])
                .is_ok_and(|a| a.succeeded && a.output.trim_end().ends_with(" ignored"))
    }

    /// Keeps a file's content before it is written. `new`: the session made it, so there was none.
    fn keep(&self, path: &Path, new: bool) -> Result<Answer> {
        let journal = self
            .journal
            .as_ref()
            .context("this session changes no files: it has no changelist")?;
        if self.no_concern(journal, path) {
            return Ok(Answer::Done);
        }
        let name = normalized(path);
        let theirs: BTreeSet<String> = store::read_json(&theirs_file(journal))?.unwrap_or_default();
        Journal::update(journal, |journal| {
            let own = journal.seen.iter().any(|file| normalized(file) == name);
            if theirs.contains(&name) && !own {
                return Ok(Answer::Refused(format!(
                    "{} held someone else's work, or work that waits to be delivered, when Perforce was last asked. Leave it as it is. If the task needs it, block the task and name the file.",
                    path.display()
                )));
            }
            let offline = journal.offline.get_or_insert_default();
            let since = offline.windows.last().map_or(millis(self.since), |w| w.0);
            let metadata = std::fs::metadata(path).ok();
            if !offline.files.contains_key(&name) {
                let mut kept = Kept {
                    file: path.to_path_buf(),
                    ..Kept::default()
                };
                if let Some(metadata) = &metadata {
                    kept.recent = millis(metadata.modified()?) >= since;
                    kept.read_only = metadata.permissions().readonly();
                    if !new {
                        let folder = copies(self.journal.as_ref().expect("checked above"));
                        std::fs::create_dir_all(&folder)?;
                        let mut number = offline.files.len();
                        while folder.join(number.to_string()).exists() {
                            number += 1;
                        }
                        let copy = folder.join(number.to_string());
                        std::fs::write(&copy, std::fs::read(path)?)?;
                        kept.before = Some(copy);
                    }
                }
                offline.files.insert(name.clone(), kept);
            }
            // Without the server nothing opens the file, so it is made writable here.
            if metadata.is_some() {
                set_read_only(path, false)?;
            }
            Ok(Answer::Done)
        })
    }

    pub(super) fn keep_before_write(&self, path: &Path) -> Result<Answer> {
        self.keep(path, false)
    }

    pub(super) fn keep_new(&self, path: &Path) -> Result<Answer> {
        if !path.is_file() {
            return Ok(Answer::Refused(format!("{} is not a file", path.display())));
        }
        self.keep(path, true)
    }

    pub(super) fn keep_and_delete(&self, path: &Path) -> Result<Answer> {
        let answer = self.keep(path, false)?;
        if matches!(answer, Answer::Done) && path.exists() {
            std::fs::remove_file(path)
                .with_context(|| format!("cannot delete {}", path.display()))?;
        }
        Ok(answer)
    }

    /// A move without the server is a delete and an add: the history is not carried over.
    pub(super) fn keep_and_move(&self, from: &Path, to: &Path) -> Result<Answer> {
        if to.exists() {
            return Ok(Answer::Refused(format!("{} exists already", to.display())));
        }
        for path in [from, to] {
            if let Answer::Refused(why) = self.keep(path, false)? {
                return Ok(Answer::Refused(why));
            }
        }
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(from, to).with_context(|| format!("cannot move {}", from.display()))?;
        Ok(Answer::Done)
    }
}
