//! Notes through a command of the user's own, such as a company's own chat bot, with proof pictures. The
//! command reads the note from a JSON file. A note that cannot be sent never stops the worker.

use crate::notify::{Level, Note};
use crate::store::{self, NotifyConfig};
use crate::who::Who;
use crate::worker::process::{self, Output};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

const TIMEOUT: Duration = Duration::from_secs(120);
/// How deep the picture folder is searched.
const DEPTH: u32 = 3;

/// Which pictures went out, and when the last ones did.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Sent {
    last: i64,
    pictures: BTreeSet<String>,
}

pub struct Call<'a> {
    pub config: &'a NotifyConfig,
    /// Where the command runs.
    pub folder: &'a Path,
    /// For the note file, the copies of the pictures and the command's output.
    pub scratch: &'a Path,
    /// The folder of new pictures. `None`: the note has none.
    pub pictures: Option<&'a Path>,
    /// Where it is kept which pictures went out.
    pub sent: &'a Path,
    /// The developer who sends the note.
    pub who: Option<&'a Who>,
}

fn find(folder: &Path, depth: u32, found: &mut Vec<(std::time::SystemTime, String, PathBuf)>) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        // Not through links: a picture folder must not lead elsewhere.
        let Ok(data) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if data.is_dir() && depth < DEPTH {
            find(&path, depth + 1, found);
        } else if data.is_file()
            && data.len() > 0
            && path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("png"))
        {
            let written = data.modified().unwrap_or(UNIX_EPOCH);
            let seconds = written
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_millis());
            let key = format!("{}|{}|{seconds}", path.display(), data.len());
            found.push((written, key, path));
        }
    }
}

/// The pictures that go with the next note.
pub struct Due {
    sent: Sent,
    now: i64,
    new: Vec<String>,
    /// The newest first.
    pub chosen: Vec<PathBuf>,
}

impl Due {
    /// `sent_file` keeps which pictures went out, apart for each way that notes go.
    pub fn find(config: &NotifyConfig, folder: Option<&Path>, sent_file: &Path) -> Result<Self> {
        let sent: Sent = store::read_json(sent_file)?.unwrap_or_default();
        let now = chrono::Local::now().timestamp();
        let wait = i64::try_from(config.picture_hours.saturating_mul(3600)).unwrap_or(i64::MAX);
        let mut new = Vec::new();
        if let Some(folder) = folder.filter(|_| now.saturating_sub(sent.last) >= wait) {
            find(folder, 0, &mut new);
            new.retain(|(_, key, _)| !sent.pictures.contains(key));
            new.sort();
            new.reverse();
        }
        let chosen = new
            .iter()
            .take(config.max_pictures as usize)
            .map(|(_, _, path)| path.clone())
            .collect();
        Ok(Self {
            sent,
            now,
            new: new.into_iter().map(|(_, key, _)| key).collect(),
            chosen,
        })
    }

    /// Notes that the chosen pictures went out.
    pub fn record(mut self, sent_file: &Path) -> Result<()> {
        if self.chosen.is_empty() {
            return Ok(());
        }
        self.sent.last = self.now;
        // The older ones are passed over: a note shows how things stand now.
        self.sent.pictures.extend(self.new);
        store::write_json(sent_file, &self.sent)
    }
}

/// Runs the command for one note. Returns how many pictures went with it.
pub fn send(call: &Call, note: &Note) -> Result<usize> {
    let Some(command) = &call.config.command else {
        return Ok(0);
    };
    let due = Due::find(call.config, call.pictures, call.sent)?;
    let chosen = due.chosen.clone();
    // Copies in a folder of their own, for a command that takes a folder.
    let outbox = call.scratch.join("note-pictures");
    if outbox.exists() {
        std::fs::remove_dir_all(&outbox)?;
    }
    std::fs::create_dir_all(&outbox)?;
    let mut copies = Vec::new();
    for (number, picture) in chosen.iter().enumerate() {
        let name = picture
            .file_name()
            .context("a picture without a name")?
            .to_string_lossy();
        let copy = outbox.join(format!("{number}-{name}"));
        std::fs::copy(picture, &copy)?;
        copies.push(copy);
    }
    let level = match note.level {
        Level::Info => "info",
        Level::Good => "good",
        Level::Warning => "warning",
        Level::Error => "error",
    };
    let file = call.scratch.join("note.json");
    store::write_json(
        &file,
        &serde_json::json!({
            "level": level,
            "title": note.title,
            "lines": note.lines,
            "pictures": copies,
            "picture_folder": outbox,
            "developer": call.who.map(Who::json),
        }),
    )?;
    let output = call.scratch.join("note-command.out");
    let errors = call.scratch.join("note-command.err");
    let environment = [(
        "AUTOPILOT_NOTE_FILE".to_string(),
        file.as_os_str().to_os_string(),
    )];
    let running = process::spawn(
        process::shell_command(command),
        call.folder,
        &environment,
        Output::File(&output),
        &errors,
    )?;
    let end = running.wait(TIMEOUT, Duration::from_millis(100), || false)?;
    if !end.succeeded() {
        let said = std::fs::read_to_string(&errors).unwrap_or_default();
        bail!(
            "the notify command failed ({}): {}",
            end.describe(),
            crate::ui::clip(said.trim(), 300)
        );
    }
    // Only now: what a failed command did not take is offered again.
    due.record(call.sent)?;
    Ok(chosen.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_picture_goes_once_and_only_after_success() {
        let root = tempfile::tempdir().unwrap();
        let pictures = root.path().join("pictures");
        std::fs::create_dir_all(pictures.join("deeper")).unwrap();
        for name in ["a.png", "deeper/b.png", "c.png", "empty.png", "text.txt"] {
            let content = if name == "empty.png" { "" } else { name };
            std::fs::write(pictures.join(name), content).unwrap();
        }
        let sent = root.path().join("sent.json");
        let scratch = root.path().join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let note = Note {
            level: Level::Good,
            title: "t".into(),
            lines: vec!["line".into()],
        };
        let mut config = NotifyConfig {
            command: Some("exit 1".into()),
            picture_hours: 0,
            ..NotifyConfig::default()
        };
        let send = |config: &NotifyConfig| {
            send(
                &Call {
                    config,
                    folder: root.path(),
                    scratch: &scratch,
                    pictures: Some(&pictures),
                    sent: &sent,
                    who: None,
                },
                &note,
            )
        };
        assert!(send(&config).is_err());
        assert!(!sent.exists(), "a failed command takes no picture");
        config.command = Some("exit 0".into());
        assert_eq!(send(&config).unwrap(), 2);
        assert_eq!(send(&config).unwrap(), 0, "the third one was passed over");
        std::fs::write(pictures.join("new.png"), "new").unwrap();
        assert_eq!(send(&config).unwrap(), 1);
        // Not again before the time is up.
        std::fs::write(pictures.join("later.png"), "later").unwrap();
        config.picture_hours = 4;
        assert_eq!(send(&config).unwrap(), 0);
        let note: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(scratch.join("note.json")).unwrap())
                .unwrap();
        assert_eq!(note["title"], "t");
    }
}
