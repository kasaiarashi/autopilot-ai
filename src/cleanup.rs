//! Keeps logs, finished jobs and worktrees from piling up. It never deletes a branch that is not merged,
//! and never removes a worktree that holds uncommitted changes.

use crate::git;
use crate::store::{self, Config, Home, Job, JobDir, JobState, JobStatus, Project};
use anyhow::{Context, Result, bail};
use chrono::NaiveDateTime;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The size at which the worker log and the event list start over. One older file is kept.
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
const DAY: u64 = 24 * 60 * 60;

/// The session that a log file belongs to: `session-0007.log`, `verify-T1-0007.out`.
fn session_number(name: &str) -> Option<u32> {
    // The number is the last `-NNNN.` of the name: the task id before it may hold dots and digits.
    name.match_indices('.').rev().find_map(|(end, _)| {
        let digits = name[..end].rsplit_once('-')?.1;
        let numbered = digits.len() >= 4 && digits.bytes().all(|b| b.is_ascii_digit());
        numbered.then(|| digits.parse().ok()).flatten()
    })
}

/// Deletes the old session logs of one job. Returns what it did (or would do).
pub fn job_logs(
    dir: &JobDir,
    config: &Config,
    state: &JobState,
    dry_run: bool,
) -> Result<Vec<String>> {
    let rules = &config.cleanup;
    let mut sessions: BTreeMap<u32, Vec<PathBuf>> = BTreeMap::new();
    if let Ok(entries) = fs::read_dir(dir.logs_dir()) {
        for entry in entries.flatten() {
            if let Some(number) = session_number(&entry.file_name().to_string_lossy()) {
                sessions.entry(number).or_default().push(entry.path());
            }
        }
    }
    let running: Vec<u32> = state.running.iter().map(|r| r.number).collect();
    let max_age = Duration::from_secs(rules.log_days * DAY);
    let mut removed = 0;
    for (position, (number, files)) in sessions.iter().rev().enumerate() {
        if running.contains(number) {
            continue;
        }
        let too_many = rules.keep_sessions > 0 && position >= rules.keep_sessions;
        for file in files {
            if too_many || (rules.log_days > 0 && older_than(file, max_age)) {
                if !dry_run {
                    fs::remove_file(file)
                        .with_context(|| format!("cannot remove {}", file.display()))?;
                }
                removed += 1;
            }
        }
    }
    if !dry_run {
        for file in [dir.worker_log(), dir.events_file()] {
            if fs::metadata(&file).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
                let mut older = file.clone().into_os_string();
                older.push(".1");
                let _ = fs::remove_file(&older);
                // A reader can hold the file; then the next run rotates it.
                let _ = fs::rename(&file, older);
            }
        }
    }
    Ok(if removed > 0 {
        vec![format!("{}: {removed} old log files", dir.id)]
    } else {
        Vec::new()
    })
}

fn older_than(file: &Path, age: Duration) -> bool {
    fs::metadata(file)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|time| SystemTime::now().duration_since(time).ok())
        .is_some_and(|elapsed| elapsed > age)
}

/// The worktrees of a job that still exist.
fn worktrees(job: &Job, state: &JobState) -> Vec<PathBuf> {
    state
        .lanes
        .values()
        .map(|lane| lane.root.clone())
        .chain(job.worktree.as_ref().map(|tree| tree.root.clone()))
        .filter(|root| root.exists())
        .collect()
}

/// Removes the worktrees of a job that hold no uncommitted changes (with `force`, all of them).
/// The branches stay. Returns the worktrees that remain.
fn remove_worktrees(
    job: &Job,
    state: &JobState,
    force: bool,
    dry_run: bool,
    done: &mut Vec<String>,
) -> Vec<PathBuf> {
    let Some(tree) = &job.worktree else {
        return Vec::new();
    };
    let mut remaining = Vec::new();
    for root in worktrees(job, state) {
        // A removal that Windows interrupted leaves an empty folder that git no longer knows.
        if fs::read_dir(&root).is_ok_and(|mut entries| entries.next().is_none()) {
            if dry_run || fs::remove_dir(&root).is_ok() {
                done.push(format!("{}: empty folder {}", job.id, root.display()));
            } else {
                remaining.push(root);
            }
            continue;
        }
        let clean = force || git::is_dirty(&root).is_ok_and(|dirty| !dirty);
        if clean && (dry_run || git::remove_worktree(&tree.repo, &root).is_ok()) {
            done.push(format!("{}: worktree {}", job.id, root.display()));
        } else {
            remaining.push(root);
        }
    }
    remaining
}

/// Days since the job last changed. `None` when the time cannot be read.
fn age_days(job: &Job, state: &JobState) -> Option<u64> {
    let text = if state.updated.is_empty() {
        &job.created
    } else {
        &state.updated
    };
    let then = NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").ok()?;
    let days = (chrono::Local::now().naive_local() - then).num_days();
    u64::try_from(days).ok()
}

/// The notes file that older sections move to.
pub fn notes_archive(dir: &JobDir) -> PathBuf {
    dir.root().join("notes.archive.md")
}

/// Splits the notes so that what stays is at most `limit` bytes: the text before the first section, then
/// the newest sections. Returns what stays and what goes to the archive. Nothing is lost.
fn split_notes(text: &str, limit: usize) -> Option<(String, String)> {
    if text.len() <= limit {
        return None;
    }
    let mut starts: Vec<usize> = text.match_indices("\n## ").map(|(at, _)| at + 1).collect();
    if text.starts_with("## ") {
        starts.insert(0, 0);
    }
    let header_end = starts.first().copied().unwrap_or(text.len());
    let (header, body) = text.split_at(header_end);
    // The oldest whole sections go first.
    for start in starts.iter().skip(1) {
        if header.len() + text.len() - start <= limit {
            return Some((
                format!("{header}{}", &text[*start..]),
                text[header_end..*start].to_string(),
            ));
        }
    }
    // The newest section, or notes without sections, are too long by themselves: the oldest lines go.
    let last = starts.last().copied().unwrap_or(0);
    let (earlier, newest) = if starts.is_empty() {
        ("", text)
    } else {
        (&text[header_end..last], &text[last..])
    };
    let header = if starts.is_empty() { "" } else { header };
    let room = limit.saturating_sub(header.len());
    let mut cut = newest.len();
    for (at, _) in newest.match_indices('\n').rev() {
        if newest.len() - (at + 1) > room {
            break;
        }
        cut = at + 1;
    }
    if header.len() > limit {
        // Even the first part is too long: only its start stays.
        let end = header[..header.floor_char_boundary(limit)]
            .rfind('\n')
            .map_or(0, |at| at + 1);
        return Some((
            header[..end].to_string(),
            format!("{}{body}", &header[end..]),
        ));
    }
    Some((
        format!("{header}{}", &newest[cut..]),
        format!("{earlier}{}", &newest[..cut]),
    ))
}

/// True when the notes are longer than the settings allow.
pub fn notes_too_long(dir: &JobDir, config: &Config) -> bool {
    let limit = config.cleanup.notes_max_kb * 1024;
    limit > 0 && fs::metadata(dir.notes_file()).is_ok_and(|m| m.len() > limit)
}

/// Moves the oldest notes to the archive. Call it only while no session runs: a session can rewrite the
/// notes. The archive is written first, so a failure in between can double text, never lose it.
pub fn trim_notes(dir: &JobDir, config: &Config) -> Result<bool> {
    if !notes_too_long(dir, config) {
        return Ok(false);
    }
    let text = fs::read_to_string(dir.notes_file())?;
    let limit = usize::try_from(config.cleanup.notes_max_kb * 1024)?;
    let Some((stays, goes)) = split_notes(&text, limit) else {
        return Ok(false);
    };
    let mut archive = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(notes_archive(dir))?;
    std::io::Write::write_all(&mut archive, goes.as_bytes())?;
    archive.sync_all()?;
    store::write_atomic(&dir.notes_file(), &stays)?;
    Ok(true)
}

/// Deletes the old files of a job's temp folder that the notes do not name. A link or junction is left
/// alone and never followed, so nothing outside the folder is touched. Returns the number of files and
/// bytes. Call it only while no session runs.
pub fn old_temp_files(dir: &JobDir, job: &Job, config: &Config) -> Result<(u64, u64)> {
    let days = config.cleanup.temp_days;
    // Only a folder that is named after the job is ours.
    let ours = job.temp.file_name() == Some(job.id.as_ref())
        && fs::symlink_metadata(&job.temp).is_ok_and(|m| m.is_dir());
    if days == 0 || !ours {
        return Ok((0, 0));
    }
    let mut notes = fs::read_to_string(dir.notes_file()).unwrap_or_default();
    notes.push_str(&fs::read_to_string(notes_archive(dir)).unwrap_or_default());
    let notes = notes.replace('\\', "/").to_lowercase();
    let mut removed = (0, 0);
    sweep_temp(
        &job.temp,
        &job.temp,
        &notes,
        Duration::from_secs(days.saturating_mul(DAY)),
        &mut removed,
    );
    Ok(removed)
}

fn sweep_temp(root: &Path, folder: &Path, notes: &str, age: Duration, removed: &mut (u64, u64)) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(data) = fs::symlink_metadata(&path) else {
            continue;
        };
        if data.file_type().is_symlink() {
            continue;
        }
        let relative = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/")
            .to_lowercase();
        let name = entry.file_name().to_string_lossy().to_lowercase();
        // A named folder keeps what is in it. Very short names would match any text.
        let named = notes.contains(&relative) || (name.len() > 4 && notes.contains(&name));
        if named {
            continue;
        }
        if data.is_dir() {
            sweep_temp(root, &path, notes, age, removed);
            // Fails for a folder that still holds something.
            if older_than(&path, age) {
                let _ = fs::remove_dir(&path);
            }
        } else if older_than(&path, age) && fs::remove_file(&path).is_ok() {
            removed.0 += 1;
            removed.1 += data.len();
        }
    }
}

/// Deletes a job's own temp folder. The folder around it, which the user can choose, is not touched.
pub fn remove_temp(job: &Job) -> Result<()> {
    // Only a folder that is named after the job is ours.
    if job.temp.file_name() != Some(job.id.as_ref()) || !job.temp.is_dir() {
        return Ok(());
    }
    fs::remove_dir_all(&job.temp).with_context(|| format!("cannot remove {}", job.temp.display()))
}

/// Cleans every job that no worker runs: old logs, worktrees left behind by completed jobs, and completed
/// jobs past their age.
pub fn sweep(home: &Home, dry_run: bool) -> Result<Vec<String>> {
    let mut done: Vec<String> = home
        .forget_deleted_jobs(dry_run)?
        .into_iter()
        .map(|id| format!("{id}: the list entry of a deleted job"))
        .collect();
    for (dir, job) in home.list_jobs()? {
        // Holding the lock keeps a worker from starting on the job while it is cleaned.
        let Some(_guard) = store::try_lock(&dir.worker_lock())? else {
            continue;
        };
        let state = match dir.load_state() {
            Ok(state) => state,
            Err(error) => {
                done.push(format!("{}: skipped: {error:#}", job.id));
                continue;
            }
        };
        // Each project sets its own rules. A broken project file must not stop the others.
        let config = match Config::for_project(home, &Project::new(job.project())) {
            Ok(config) => config,
            Err(error) => {
                done.push(format!("{}: skipped: {error:#}", job.id));
                continue;
            }
        };
        done.extend(job_logs(&dir, &config, &state, dry_run)?);
        if state.status != JobStatus::Completed {
            continue;
        }
        if !dry_run {
            // A program that still holds a file keeps the folder until the next run.
            let _ = remove_temp(&job);
        }
        let kept = job.worktree.as_ref().is_some_and(|tree| tree.keep);
        let remaining = if kept {
            worktrees(&job, &state)
        } else {
            remove_worktrees(&job, &state, false, dry_run, &mut done)
        };
        let expired = config.cleanup.job_days > 0
            && age_days(&job, &state).is_some_and(|days| days >= config.cleanup.job_days);
        if expired && remaining.is_empty() {
            if !dry_run {
                // Windows cannot delete the open lock file.
                drop(_guard);
                fs::remove_dir_all(dir.root())
                    .with_context(|| format!("cannot remove {}", dir.root().display()))?;
                home.forget_job(&job.id)?;
            }
            done.push(format!("{}: the old completed job", job.id));
        }
    }
    Ok(done)
}

/// Deletes one job, with its worktrees. Without `force`, uncommitted work in a worktree stops it.
pub fn remove_job(home: &Home, dir: &JobDir, force: bool) -> Result<Vec<String>> {
    let job = dir.load_job()?;
    let Some(guard) = store::try_lock_for(&dir.worker_lock(), store::LOCK_PATIENCE)? else {
        bail!("a worker runs job {} (stop it first)", job.id);
    };
    let state = dir.load_state()?;
    let mut done = Vec::new();
    if !force
        && let Some(dirty) = worktrees(&job, &state)
            .into_iter()
            .find(|root| !git::is_dirty(root).is_ok_and(|dirty| !dirty))
    {
        bail!(
            "{} has uncommitted changes (commit them, or use --force to lose them)",
            dirty.display()
        );
    }
    let remaining = remove_worktrees(&job, &state, force, false, &mut done);
    if let Some(root) = remaining.first() {
        bail!("cannot remove the worktree {}", root.display());
    }
    remove_temp(&job)?;
    drop(guard);
    fs::remove_dir_all(dir.root())
        .with_context(|| format!("cannot remove {}", dir.root().display()))?;
    home.forget_job(&job.id)?;
    done.push(format!("removed job {}", job.id));
    if let Some(tree) = &job.worktree
        && git::branch_exists(&tree.repo, &tree.branch)
    {
        done.push(format!(
            "the branch {} stays in {}",
            tree.branch,
            tree.repo.display()
        ));
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::RunningSession;

    #[test]
    fn notes_shrink_and_lose_nothing() {
        let section = |n: u32| format!("## item {n}\n{}\n", "words and words\n".repeat(200));
        let header = "# Notes\nStanding rule.\n";
        let text = format!("{header}{}", (1..=60).map(section).collect::<String>());
        assert!(text.len() > 180 * 1024);
        let (stays, goes) = split_notes(&text, 40 * 1024).unwrap();
        assert!(stays.len() <= 40 * 1024);
        assert!(stays.starts_with(header) && stays.contains("## item 60"));
        assert!(!stays.contains("## item 1\n"));
        assert_eq!(format!("{header}{goes}{}", &stays[header.len()..]), text);
        // One section that is too long by itself, and notes without sections.
        for text in [
            format!("{header}## only\n{}", "a line\n".repeat(10_000)),
            "a line\n".repeat(10_000),
        ] {
            let (stays, goes) = split_notes(&text, 4096).unwrap();
            assert!(stays.len() <= 4096, "{}", stays.len());
            assert_eq!(goes.len() + stays.len(), text.len());
        }
        assert!(split_notes("short", 4096).is_none());
    }

    #[test]
    fn old_temp_files_go_but_not_named_ones_or_anything_outside() {
        let root = tempfile::tempdir().unwrap();
        let dir = JobDir::at("job-1", root.path().join("jobs").join("job-1"));
        fs::create_dir_all(dir.root()).unwrap();
        let temp = root.path().join("temp").join("job-1");
        let outside = root.path().join("outside");
        for folder in [temp.join("deep"), temp.join("kept-folder"), outside.clone()] {
            fs::create_dir_all(folder).unwrap();
        }
        let old = |path: PathBuf| {
            fs::write(&path, "x").unwrap();
            let before = SystemTime::now() - Duration::from_secs(10 * DAY);
            fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(before)
                .unwrap();
        };
        old(temp.join("deep").join("old.log"));
        old(temp.join("proof-image.png"));
        old(temp.join("kept-folder").join("inside.log"));
        old(outside.join("precious.log"));
        fs::write(temp.join("new.log"), "x").unwrap();
        // A way out of the folder: a junction on Windows, a link elsewhere.
        let link = temp.join("way-out");
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .output()
                .unwrap()
                .status
                .success()
        );
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        fs::write(
            dir.notes_file(),
            "See Proof-Image.png and the folder kept-folder.",
        )
        .unwrap();
        let job: Job = serde_json::from_value(serde_json::json!({
            "id": "job-1", "title": "t", "goal": "g", "acceptance": "a",
            "workdir": root.path(), "temp": temp, "created": "now"
        }))
        .unwrap();
        let mut config = Config::default();
        assert_eq!(old_temp_files(&dir, &job, &config).unwrap(), (0, 0));
        config.cleanup.temp_days = 3;
        assert_eq!(old_temp_files(&dir, &job, &config).unwrap().0, 1);
        assert!(!temp.join("deep").join("old.log").exists());
        for kept in [
            temp.join("proof-image.png"),
            temp.join("kept-folder").join("inside.log"),
            temp.join("new.log"),
            outside.join("precious.log"),
        ] {
            assert!(kept.is_file(), "{}", kept.display());
        }
    }

    #[test]
    fn keeps_the_newest_sessions_and_the_running_ones() {
        let root = tempfile::tempdir().unwrap();
        let dir = JobDir::at("j", root.path().join("j"));
        // A task id may hold dots and digits, as `V1.2-1234.5` does.
        assert_eq!(session_number("verify-V1.2-1234.5-0007.out"), Some(7));
        assert_eq!(session_number("review-A.1-0012.diff"), Some(12));
        assert_eq!(session_number("session-0007.p4-opened.txt"), Some(7));
        assert_eq!(session_number("session-10000.status.md"), Some(10000));
        assert_eq!(session_number("notes.txt"), None);
        fs::create_dir_all(dir.logs_dir()).unwrap();
        for number in 1..=5 {
            for name in [
                format!("session-{number:04}.log"),
                format!("verify-T-1-{number:04}.out"),
            ] {
                fs::write(dir.logs_dir().join(name), "x").unwrap();
            }
        }
        let mut config = Config::default();
        config.cleanup.keep_sessions = 2;
        let mut state = JobState::default();
        state.running.push(RunningSession {
            number: 1,
            task: String::new(),
            lane: String::new(),
            agent: String::new(),
            model: None,
            label: String::new(),
            started: 0,
        });
        job_logs(&dir, &config, &state, true).unwrap();
        assert_eq!(fs::read_dir(dir.logs_dir()).unwrap().count(), 10);
        job_logs(&dir, &config, &state, false).unwrap();
        let mut left: Vec<u32> = fs::read_dir(dir.logs_dir())
            .unwrap()
            .flatten()
            .filter_map(|e| session_number(&e.file_name().to_string_lossy()))
            .collect();
        left.sort();
        assert_eq!(left, [1, 1, 4, 4, 5, 5]);
    }
}
