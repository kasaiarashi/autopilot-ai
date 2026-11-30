//! `autostart`: starts a job's worker again when the user logs on to Windows. It uses the `Run` key of
//! the user's own registry, which needs no administrator.

use crate::say;
use crate::store::{Home, JobDir, JobStatus};
use crate::ui;
use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
/// Windows ignores a longer entry.
const LONGEST: usize = 260;
/// Time for the network and other services after a logon.
const AFTER_LOGON: Duration = Duration::from_secs(60);

fn name(job: &str) -> String {
    format!("autopilot {job}")
}

fn registry(arguments: &[&str]) -> Result<bool> {
    let output = Command::new("reg")
        .args(arguments)
        .output()
        .context("cannot run reg")?;
    Ok(output.status.success())
}

fn line(program: &Path, home: &Home, job: &str) -> Result<String> {
    let line = format!(
        "\"{}\" logon {job} --home \"{}\"",
        program.display(),
        home.root().display()
    );
    if line.chars().count() > LONGEST {
        bail!("the startup entry is longer than {LONGEST} characters: use a shorter folder");
    }
    Ok(line)
}

pub fn autostart(home: &Home, job: &str, remove: bool) -> Result<()> {
    if !cfg!(windows) {
        bail!("autostart is supported on Windows only");
    }
    let value = name(job);
    if remove {
        if registry(&["delete", KEY, "/v", &value, "/f"])? {
            say!("{}", ui::ok(format!("Removed the startup entry of {job}.")));
        } else {
            say!("There is no startup entry for {job}.");
        }
        return Ok(());
    }
    let data = line(&std::env::current_exe()?, home, job)?;
    if !registry(&["add", KEY, "/v", &value, "/t", "REG_SZ", "/d", &data, "/f"])? {
        bail!("the startup entry could not be written");
    }
    say!(
        "{}",
        ui::ok(format!(
            "At your next logon, the worker of {job} starts again if it was running then."
        ))
    );
    say!("  {data}");
    Ok(())
}

/// True when the job's worker was at work and is gone: a restart or a crash took it. A job that was
/// stopped or paused, or that ended, stays as it is.
pub fn was_lost(dir: &JobDir) -> Result<bool> {
    let status = dir.load_state()?.status;
    Ok(!dir.is_running() && matches!(status, JobStatus::Running | JobStatus::Waiting))
}

pub fn wait_after_logon() {
    std::thread::sleep(AFTER_LOGON);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_entry_quotes_its_paths_and_stays_short() {
        let home = Home::new(r"C:\a home");
        let entry = line(Path::new(r"C:\Program Files\a.exe"), &home, "J").unwrap();
        assert_eq!(
            entry,
            "\"C:\\Program Files\\a.exe\" logon J --home \"C:\\a home\""
        );
        assert!(line(Path::new(&"x".repeat(300)), &home, "J").is_err());
    }
}
