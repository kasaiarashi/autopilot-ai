//! `autostart`: starts a job's worker again when the user logs on. Each system has its own place for
//! that, and none needs an administrator: the user's `Run` registry key on Windows, a LaunchAgent on
//! macOS and a systemd user service on Linux.

use crate::say;
use crate::store::{Home, JobDir, JobStatus};
use crate::ui;
use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
/// Where Windows notes the startup entries that the user turned off, in Task Manager or the Settings.
const APPROVED_KEY: &str =
    r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
/// Windows ignores a longer entry.
const LONGEST: usize = 260;
/// Time for the network and other services after a logon.
const AFTER_LOGON: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum System {
    Windows,
    Mac,
    Linux,
}

fn system() -> Result<System> {
    match std::env::consts::OS {
        "windows" => Ok(System::Windows),
        "macos" => Ok(System::Mac),
        "linux" => Ok(System::Linux),
        other => bail!("autostart is not supported on {other}"),
    }
}

/// What a system runs at logon.
struct Entry<'a> {
    program: &'a Path,
    home: &'a Path,
    job: &'a str,
    /// The folders that programs are searched in. macOS and Linux give a startup program very few, and
    /// the agents would not be found.
    path: &'a str,
}

/// The command line of the `Run` entry.
fn windows_line(entry: &Entry) -> Result<String> {
    let line = format!(
        "\"{}\" logon {} --home \"{}\"",
        entry.program.display(),
        entry.job,
        entry.home.display()
    );
    if line.chars().count() > LONGEST {
        bail!("the startup entry is longer than {LONGEST} characters: use a shorter folder");
    }
    Ok(line)
}

/// A word of a systemd unit, in quotes. `%` starts a placeholder there, and `$` a variable.
fn unit_word(text: &str) -> String {
    let escaped = text
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%");
    format!("\"{escaped}\"")
}

fn unit(entry: &Entry) -> String {
    let command: Vec<String> = [
        entry.program.display().to_string(),
        "logon".into(),
        entry.job.into(),
        "--home".into(),
        entry.home.display().to_string(),
    ]
    .iter()
    .map(|word| unit_word(word).replace('$', "$$"))
    .collect();
    // `KillMode=process`: the worker that the command starts stays when the command ends.
    format!(
        "# Written by autopilot. `autopilot autostart --remove {job}` takes it away.\n\
         [Unit]\nDescription=autopilot worker of job {job}\n\n\
         [Service]\nType=oneshot\nKillMode=process\nEnvironment={path}\nExecStart={command}\n\n\
         [Install]\nWantedBy=default.target\n",
        job = entry.job,
        path = unit_word(&format!("PATH={}", entry.path)),
        command = command.join(" ")
    )
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn label(job: &str) -> String {
    format!("io.github.autopilot.{job}")
}

/// A LaunchAgent. `AbandonProcessGroup`: launchd leaves the worker alone when the command ends.
fn property_list(entry: &Entry) -> String {
    let arguments: String = [
        entry.program.display().to_string(),
        "logon".into(),
        entry.job.into(),
        "--home".into(),
        entry.home.display().to_string(),
    ]
    .iter()
    .map(|word| format!("    <string>{}</string>\n", xml(word)))
    .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\">\n<dict>\n\
         \x20 <key>Label</key>\n  <string>{label}</string>\n\
         \x20 <key>ProgramArguments</key>\n  <array>\n{arguments}  </array>\n\
         \x20 <key>EnvironmentVariables</key>\n  <dict>\n    <key>PATH</key>\n    <string>{path}</string>\n  </dict>\n\
         \x20 <key>RunAtLoad</key>\n  <true/>\n\
         \x20 <key>AbandonProcessGroup</key>\n  <true/>\n\
         </dict>\n</plist>\n",
        label = xml(&label(entry.job)),
        path = xml(entry.path)
    )
}

fn unit_name(job: &str) -> String {
    format!("autopilot-{job}.service")
}

fn value_name(job: &str) -> String {
    format!("autopilot {job}")
}

/// The file of the entry on macOS and Linux.
fn entry_file(system: System, job: &str) -> Result<PathBuf> {
    let user = crate::store::user_home()?;
    Ok(match system {
        System::Mac => user
            .join("Library")
            .join("LaunchAgents")
            .join(format!("{}.plist", label(job))),
        _ => std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map_or_else(|| user.join(".config"), PathBuf::from)
            .join("systemd")
            .join("user")
            .join(unit_name(job)),
    })
}

/// Runs a system tool. Returns whether it succeeded and everything it said.
fn tool(program: &str, arguments: &[&str]) -> Result<(bool, String)> {
    let output = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("cannot run {program}"))?;
    let mut said = String::from_utf8_lossy(&output.stdout).into_owned();
    said.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok((output.status.success(), said.trim().to_string()))
}

fn systemctl(arguments: &[&str]) -> Result<()> {
    let mut all = vec!["--user"];
    all.extend(arguments);
    let (succeeded, said) = tool("systemctl", &all).context(
        "autostart on Linux needs systemd. Without it, run `autopilot logon <job> --home <autopilot home>` from your own startup file",
    )?;
    if !succeeded {
        bail!(
            "systemctl {} failed: {said}\nautostart needs the systemd user service manager of your session",
            all.join(" ")
        );
    }
    Ok(())
}

fn enable(system: System, entry: &Entry) -> Result<String> {
    match system {
        System::Windows => {
            let line = windows_line(entry)?;
            let name = value_name(entry.job);
            let (succeeded, said) = tool(
                "reg",
                &[
                    "add", RUN_KEY, "/v", &name, "/t", "REG_SZ", "/d", &line, "/f",
                ],
            )?;
            if !succeeded {
                bail!("the startup entry could not be written: {said}");
            }
            // An earlier "off" of the user would keep the new entry from running.
            let _ = tool("reg", &["delete", APPROVED_KEY, "/v", &name, "/f"]);
            Ok(format!("{RUN_KEY}\\{name}"))
        }
        System::Mac | System::Linux => {
            let file = entry_file(system, entry.job)?;
            let text = if system == System::Mac {
                property_list(entry)
            } else {
                unit(entry)
            };
            crate::store::write_atomic(&file, &text)?;
            if system == System::Linux {
                let started = systemctl(&["daemon-reload"])
                    .and_then(|()| systemctl(&["enable", &unit_name(entry.job)]));
                if let Err(error) = started {
                    let _ = std::fs::remove_file(&file);
                    return Err(error);
                }
            } else if let Some(user) = mac_user()? {
                // An earlier "disable" would keep launchd from loading the file.
                let service = format!("gui/{user}/{}", label(entry.job));
                let _ = tool("launchctl", &["enable", &service]);
            }
            Ok(file.display().to_string())
        }
    }
}

/// The user's number, as `launchctl` names their session.
fn mac_user() -> Result<Option<String>> {
    let (succeeded, said) = tool("id", &["-u"])?;
    Ok(succeeded.then_some(said))
}

fn disable(system: System, job: &str) -> Result<bool> {
    match system {
        System::Windows => {
            let (succeeded, _) = tool("reg", &["delete", RUN_KEY, "/v", &value_name(job), "/f"])?;
            Ok(succeeded)
        }
        System::Mac | System::Linux => {
            let file = entry_file(system, job)?;
            if !file.exists() {
                return Ok(false);
            }
            if system == System::Linux {
                // A manager that is not there cannot start it either: the file still goes.
                let _ = systemctl(&["disable", &unit_name(job)]);
            }
            std::fs::remove_file(&file)
                .with_context(|| format!("cannot remove {}", file.display()))?;
            if system == System::Linux {
                let _ = systemctl(&["daemon-reload"]);
            }
            Ok(true)
        }
    }
}

/// How a job's startup entry stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Startup {
    Off,
    /// It runs at the next logon. Where it is, and what it holds.
    On {
        place: String,
        entry: String,
    },
    /// It is there and will not run.
    Disabled {
        place: String,
        why: String,
    },
}

/// Asks the system, not autopilot's own records.
pub fn startup(job: &str) -> Result<Startup> {
    let system = system()?;
    match system {
        System::Windows => {
            let name = value_name(job);
            let (found, said) = tool("reg", &["query", RUN_KEY, "/v", &name])?;
            if !found {
                return Ok(Startup::Off);
            }
            let entry = said
                .lines()
                .find_map(|line| line.split_once("REG_SZ"))
                .map(|(_, data)| data.trim().to_string())
                .unwrap_or_default();
            let place = format!("{RUN_KEY}\\{name}");
            let (noted, approval) = tool("reg", &["query", APPROVED_KEY, "/v", &name])?;
            Ok(if noted && turned_off(&approval) {
                Startup::Disabled {
                    place,
                    why: "turned off in Task Manager or the Settings (Startup apps)".into(),
                }
            } else {
                Startup::On { place, entry }
            })
        }
        System::Mac | System::Linux => {
            let file = entry_file(system, job)?;
            let Ok(entry) = std::fs::read_to_string(&file) else {
                return Ok(Startup::Off);
            };
            let place = file.display().to_string();
            let why = if system == System::Linux {
                let (enabled, said) =
                    tool("systemctl", &["--user", "is-enabled", &unit_name(job)])?;
                (!enabled).then(|| format!("systemd says: {said}"))
            } else {
                let user = mac_user()?.unwrap_or_default();
                let (_, said) = tool("launchctl", &["print-disabled", &format!("gui/{user}")])?;
                disabled_by_launchd(&said, &label(job))
                    .then(|| "launchd has it disabled".to_string())
            };
            Ok(match why {
                Some(why) => Startup::Disabled { place, why },
                None => Startup::On { place, entry },
            })
        }
    }
}

/// `StartupApproved` holds bytes whose first one is odd for an entry that is off.
fn turned_off(query: &str) -> bool {
    query
        .lines()
        .find_map(|line| line.split_once("REG_BINARY"))
        .and_then(|(_, data)| u8::from_str_radix(data.trim().get(..2)?, 16).ok())
        .is_some_and(|first| first % 2 == 1)
}

/// A line of `launchctl print-disabled`: `"label" => disabled` (older systems: `=> true`).
fn disabled_by_launchd(list: &str, label: &str) -> bool {
    let name = format!("\"{label}\"");
    list.lines().any(|line| {
        line.split_once("=>").is_some_and(|(found, state)| {
            found.trim() == name && matches!(state.trim(), "disabled" | "true")
        })
    })
}

pub fn autostart(home: &Home, job: &str, remove: bool) -> Result<()> {
    let system = system()?;
    if remove {
        if disable(system, job)? {
            say!("{}", ui::ok(format!("Removed the startup entry of {job}.")));
        } else {
            say!("There is no startup entry for {job}.");
        }
        return Ok(());
    }
    let program = std::env::current_exe()?;
    let path = std::env::var("PATH").unwrap_or_default();
    let place = enable(
        system,
        &Entry {
            program: &program,
            home: home.root(),
            job,
            path: &path,
        },
    )?;
    say!(
        "{}",
        ui::ok(format!(
            "At your next logon, the worker of {job} starts again if it was running then."
        ))
    );
    say!("  entry: {place}");
    say!("  check it with: autopilot autostart --status {job}");
    if system != System::Windows {
        say!(
            "  The entry keeps your PATH as it is now: run this again after you install an agent elsewhere."
        );
    }
    if system == System::Linux {
        say!(
            "  It runs when you log in. To start it when the computer starts, without a login: loginctl enable-linger"
        );
    }
    Ok(())
}

/// Says whether a job starts at logon, and what would happen then.
pub fn report(dir: &JobDir) -> Result<()> {
    match startup(&dir.id)? {
        Startup::Off => {
            say!(
                "Startup of {}: off. Turn it on with `autopilot autostart {}`.",
                dir.id,
                dir.id
            );
        }
        Startup::Disabled { place, why } => {
            say!(
                "{}",
                ui::warn(format!("Startup of {}: disabled, {why}.", dir.id))
            );
            say!("  entry: {place}");
            say!("  `autopilot autostart {}` turns it on again.", dir.id);
        }
        Startup::On { place, entry } => {
            say!("{}", ui::ok(format!("Startup of {}: on.", dir.id)));
            say!("  entry: {place}");
            let program = std::env::current_exe()?.display().to_string();
            let spelled = [
                program.clone(),
                xml(&program),
                program.replace('\\', "\\\\"),
            ];
            if !spelled.iter().any(|form| entry.contains(form.as_str())) {
                say!(
                    "{}",
                    ui::warn(format!(
                        "  The entry runs another autopilot than this one. `autopilot autostart {}` points it here.",
                        dir.id
                    ))
                );
            }
            let state = dir.load_state()?.status;
            if matches!(state, JobStatus::Running | JobStatus::Waiting) {
                say!(
                    "  The job is {}: its worker starts again after a restart.",
                    state.label()
                );
            } else {
                say!(
                    "  The job is {}: the entry starts nothing until the job is running again.",
                    state.label()
                );
            }
        }
    }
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

    fn entry<'a>(program: &'a str, home: &'a str) -> Entry<'a> {
        Entry {
            program: Path::new(program),
            home: Path::new(home),
            job: "J-1",
            path: "/a b/bin:/usr/bin",
        }
    }

    #[test]
    fn the_windows_entry_quotes_its_paths_and_stays_short() {
        let line = windows_line(&entry(r"C:\Program Files\a.exe", r"C:\a home")).unwrap();
        assert_eq!(
            line,
            "\"C:\\Program Files\\a.exe\" logon J-1 --home \"C:\\a home\""
        );
        assert!(windows_line(&entry(&"x".repeat(300), "h")).is_err());
    }

    #[test]
    fn the_unit_and_the_property_list_keep_odd_paths_whole() {
        let text = unit(&entry("/opt/a b/autopilot", "/home/u/100% $HOME"));
        assert!(
            text.contains("ExecStart=\"/opt/a b/autopilot\" \"logon\" \"J-1\" \"--home\" \"/home/u/100%% $$HOME\""),
            "{text}"
        );
        assert!(
            text.contains("Environment=\"PATH=/a b/bin:/usr/bin\""),
            "{text}"
        );
        assert!(text.contains("KillMode=process") && text.contains("WantedBy=default.target"));
        let text = property_list(&entry("/Apps/a<b>/autopilot", "/Users/u/R&D"));
        assert!(
            text.contains("<string>/Apps/a&lt;b&gt;/autopilot</string>"),
            "{text}"
        );
        assert!(text.contains("<string>/Users/u/R&amp;D</string>"), "{text}");
        assert!(text.contains("<string>io.github.autopilot.J-1</string>"));
        assert!(
            text.contains("<key>AbandonProcessGroup</key>\n  <true/>"),
            "{text}"
        );
    }

    #[test]
    fn an_entry_that_the_user_turned_off_is_seen() {
        let query = |bytes: &str| format!("    autopilot J    REG_BINARY    {bytes}");
        assert!(turned_off(&query("030000008A1B")));
        assert!(!turned_off(&query("020000000000")));
        assert!(!turned_off("nothing there"));
        let list = "disabled services = {\n\t\"io.github.autopilot.J\" => disabled\n\t\"other\" => enabled\n}";
        assert!(disabled_by_launchd(list, "io.github.autopilot.J"));
        assert!(!disabled_by_launchd(list, "io.github.autopilot.K"));
        assert!(!disabled_by_launchd(list, "other"));
    }
}
