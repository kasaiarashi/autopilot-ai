//! `update`: replaces this program with a release. Nothing is replaced until the download matches its
//! checksum, says that it is the version asked for, and can read the settings that are in use.

use crate::agents;
use crate::integrate;
use crate::say;
use crate::store::{self, Config, Home, JobDir};
use crate::ui;
use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const RELEASES: &str = "https://github.com/kasaiarashi/autopilot-ai/releases";
/// Another place with the same layout, such as a mirror inside a company.
const RELEASES_VARIABLE: &str = "AUTOPILOT_RELEASES";
const TIMEOUT: Duration = Duration::from_secs(300);
const LARGEST_DOWNLOAD: u64 = 200 * 1024 * 1024;
/// The look for a new release that a command makes by itself must not hold the command back.
const AUTO_TIMEOUT: Duration = Duration::from_secs(10);
/// Hours between two looks.
const AUTO_HOURS: i64 = 24;

pub struct Options {
    /// Only say whether there is a newer release.
    pub check: bool,
    /// A release tag such as `v0.2.1`. Default: the latest release.
    pub version: Option<String>,
    /// Install it also when it is this version or an older one.
    pub force: bool,
}

const CURRENT: &str = env!("CARGO_PKG_VERSION");

/// `1.2.3`, with or without a leading `v`.
fn numbers(version: &str) -> Result<[u64; 3]> {
    let mut parts = version.trim().trim_start_matches('v').split('.');
    let mut found = [0; 3];
    for number in &mut found {
        *number = parts
            .next()
            .and_then(|part| part.parse().ok())
            .with_context(|| format!("'{version}' is not a version such as 1.2.3"))?;
    }
    if parts.next().is_some() {
        bail!("'{version}' is not a version such as 1.2.3");
    }
    Ok(found)
}

/// The archive of a release for this computer.
fn archive_name() -> Result<String> {
    let processor = match std::env::consts::ARCH {
        arch @ ("x86_64" | "aarch64") => arch,
        other => bail!("there is no release for the processor {other}"),
    };
    Ok(match std::env::consts::OS {
        "windows" => format!("autopilot-{processor}-pc-windows-msvc.zip"),
        "linux" => format!("autopilot-{processor}-unknown-linux-musl.tar.gz"),
        "macos" => format!("autopilot-{processor}-apple-darwin.tar.gz"),
        other => bail!("there is no release for {other}"),
    })
}

fn releases() -> Result<String> {
    let base = std::env::var(RELEASES_VARIABLE)
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| RELEASES.to_string());
    // A program that replaces itself must not take its download over an open line. The same computer is
    // the exception, for tests.
    let local = base.starts_with("http://127.0.0.1:") || base.starts_with("http://localhost:");
    if !base.starts_with("https://") && !local {
        bail!("{RELEASES_VARIABLE} must start with https://");
    }
    Ok(base.trim_end_matches('/').to_string())
}

fn web(follow: bool, timeout: Duration) -> ureq::Agent {
    ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(if follow { 10 } else { 0 })
        .max_redirects_will_error(follow)
        .http_status_as_error(false)
        .user_agent("autopilot-update")
        .build()
        .into()
}

/// The tag of the latest release: the address that `/latest` forwards to ends with it.
fn latest(base: &str, timeout: Duration) -> Result<String> {
    let response = web(false, timeout)
        .get(format!("{base}/latest"))
        .call()
        .with_context(|| format!("cannot reach {base}"))?;
    let target = response
        .headers()
        .get("location")
        .and_then(|value| value.to_str().ok());
    let tag = target
        .and_then(|address| address.rsplit_once("/tag/"))
        .map(|(_, tag)| tag.trim_end_matches('/').to_string());
    tag.with_context(|| {
        format!(
            "{base}/latest names no release (it answered {})",
            response.status()
        )
    })
}

fn download(address: &str) -> Result<Vec<u8>> {
    let mut response = web(true, TIMEOUT)
        .get(address)
        .call()
        .with_context(|| format!("cannot download {address}"))?;
    if !response.status().is_success() {
        bail!("cannot download {address}: {}", response.status());
    }
    response
        .body_mut()
        .with_config()
        .limit(LARGEST_DOWNLOAD)
        .read_to_vec()
        .with_context(|| format!("cannot download {address}"))
}

/// The checksum that `SHA256SUMS` gives for a file.
fn listed<'a>(sums: &'a str, name: &str) -> Option<&'a str> {
    sums.lines().find_map(|line| {
        let (checksum, file) = line.split_once(char::is_whitespace)?;
        (file.trim().trim_start_matches('*') == name).then_some(checksum)
    })
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The `tar` of the system. On Windows it reads zip files; a `tar` from elsewhere on PATH may not.
fn tar() -> PathBuf {
    if cfg!(windows)
        && let Some(windows) = std::env::var_os("SystemRoot")
    {
        return Path::new(&windows).join("System32").join("tar.exe");
    }
    PathBuf::from("tar")
}

fn unpack(archive: &Path, into: &Path) -> Result<PathBuf> {
    let name = if cfg!(windows) {
        "autopilot.exe"
    } else {
        "autopilot"
    };
    let status = Command::new(tar())
        .arg("-xf")
        .arg(archive)
        .arg("-C")
        .arg(into)
        .arg(name)
        .stdin(Stdio::null())
        .status()
        .context("cannot run tar")?;
    let program = into.join(name);
    if !status.success() || !program.is_file() {
        bail!("the archive holds no {name}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(program)
}

/// Runs the new program before anything is replaced.
fn ask(program: &Path, arguments: &[&str]) -> Result<(bool, String)> {
    let output = Command::new(program)
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("the new program does not run: {}", program.display()))?;
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    Ok((output.status.success(), text.trim().to_string()))
}

fn check_download(program: &Path, version: &str) -> Result<()> {
    let (succeeded, said) = ask(program, &["--version"])?;
    if !succeeded || said != format!("autopilot {version}") {
        bail!("the new program reports `{said}`, not `autopilot {version}`. Nothing was changed");
    }
    // A release that is older than the settings would stop every command and every worker.
    let (succeeded, said) = ask(program, &["config", "show"])?;
    if !succeeded {
        bail!(
            "version {version} cannot read your settings, so it would not work here. Nothing was changed.\n{said}"
        );
    }
    Ok(())
}

/// Puts `new` in the place of the running program. A worker that runs keeps the old one in memory.
fn replace(new: &Path, program: &Path) -> Result<()> {
    let folder = program.parent().context("the program has no folder")?;
    let stamp = chrono::Local::now().format("%Y%m%d%H%M%S%3f");
    let staged = folder.join(format!("autopilot.new-{stamp}"));
    // Beside the program first: a rename within one folder happens whole or not at all.
    std::fs::copy(new, &staged).with_context(|| format!("cannot write in {}", folder.display()))?;
    if cfg!(windows) {
        // Windows cannot overwrite a running program, but it can rename it.
        let old = folder.join(format!("autopilot.old-{stamp}"));
        std::fs::rename(program, &old).context("cannot move the old program aside")?;
        if let Err(error) = std::fs::rename(&staged, program) {
            let _ = std::fs::rename(&old, program);
            return Err(error).context("cannot put the new program in place");
        }
    } else {
        std::fs::rename(&staged, program).context("cannot put the new program in place")?;
    }
    // Earlier old copies go; one that a process still runs stays until a later update.
    for entry in std::fs::read_dir(folder)?.flatten() {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("autopilot.old")
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// Writes the skill of the new version over the skills that are installed, and over no others.
fn renew_skills(home: &Home, program: &Path) -> Result<()> {
    let user_home = store::user_home()?;
    let installed: Vec<String> = agents::all(&Config::load(home)?)?
        .into_values()
        .filter(|agent| {
            integrate::skill_file(agent, &user_home).is_some_and(|path| {
                std::fs::read_to_string(path).is_ok_and(|text| text.contains(integrate::MARKER))
            })
        })
        .map(|agent| agent.name)
        .collect();
    if installed.is_empty() {
        return Ok(());
    }
    let mut arguments = vec!["integrate"];
    arguments.extend(installed.iter().map(String::as_str));
    let (succeeded, said) = ask(program, &arguments)?;
    if !succeeded {
        say!(
            "{}",
            ui::warn(format!(
                "The skills were not renewed; run `autopilot integrate`.\n{said}"
            ))
        );
    }
    Ok(())
}

/// What the last `update` installed: the version, then the program's path.
fn installed_file(home: &Home) -> PathBuf {
    home.root().join("installed-program")
}

/// The program that `autopilot update` installed, when it is newer than the running one. A worker that
/// has no session running starts it in its own place.
pub fn newer_installed(home: &Home) -> Option<PathBuf> {
    let text = std::fs::read_to_string(installed_file(home)).ok()?;
    let mut lines = text.lines();
    let version = numbers(lines.next()?).ok()?;
    let program = PathBuf::from(lines.next()?);
    (version > numbers(CURRENT).ok()? && program.is_file()).then_some(program)
}

pub fn update(home: &Home, options: Options) -> Result<()> {
    let base = releases()?;
    let tag = match &options.version {
        Some(tag) => format!("v{}", tag.trim_start_matches('v')),
        None => latest(&base, TIMEOUT)?,
    };
    let wanted = numbers(&tag)?;
    let version = tag.trim_start_matches('v');
    let current = numbers(CURRENT)?;
    if options.check {
        if wanted > current {
            say!(
                "Version {version} is available. This is {CURRENT}. Install it with `autopilot update`."
            );
        } else {
            say!(
                "{}",
                ui::ok(format!(
                    "This is {CURRENT}; the release is {version}. Nothing newer."
                ))
            );
        }
        return Ok(());
    }
    if wanted <= current && !options.force {
        say!(
            "{}",
            ui::ok(format!(
                "This is {CURRENT}, and the release is {version}: nothing to do (`--force` installs it anyway)."
            ))
        );
        return Ok(());
    }
    let program = std::env::current_exe()?;
    let work = std::env::temp_dir().join(format!("autopilot-update-{}", std::process::id()));
    if work.exists() {
        std::fs::remove_dir_all(&work)?;
    }
    std::fs::create_dir_all(&work)?;
    let result = (|| -> Result<()> {
        let name = archive_name()?;
        say!("Downloading {name} ({tag})…");
        let sums = download(&format!("{base}/download/{tag}/SHA256SUMS"))?;
        let sums = String::from_utf8_lossy(&sums);
        let expected =
            listed(&sums, &name).with_context(|| format!("SHA256SUMS has no entry for {name}"))?;
        let bytes = download(&format!("{base}/download/{tag}/{name}"))?;
        if !sha256(&bytes).eq_ignore_ascii_case(expected) {
            bail!("the checksum of {name} does not match. Nothing was changed");
        }
        let archive = work.join(&name);
        std::fs::write(&archive, &bytes)?;
        let new = unpack(&archive, &work)?;
        check_download(&new, version)?;
        replace(&new, &program)
    })();
    let _ = std::fs::remove_dir_all(&work);
    result?;
    say!(
        "{}",
        ui::ok(format!(
            "Updated from {CURRENT} to {version}: {}",
            program.display()
        ))
    );
    // Workers that run switch to this program by themselves, between two sessions.
    let _ = store::write_atomic(
        &installed_file(home),
        &format!("{version}\n{}\n", program.display()),
    );
    renew_skills(home, &program)?;
    let running: Vec<String> = home
        .list_jobs()?
        .into_iter()
        .map(|(dir, _)| dir)
        .filter(JobDir::is_running)
        .map(|dir| dir.id)
        .collect();
    if !running.is_empty() {
        say!(
            "{}",
            ui::warn(format!(
                "Running workers ({}) start the new version by themselves as soon as no session of theirs runs; no task is interrupted. A worker older than 0.7.1 cannot: for it, `autopilot pause <job>`, wait for it to end, then `autopilot resume <job>`.",
                running.join(", ")
            ))
        );
    }
    Ok(())
}

/// When `auto_update` is set: at most once a day, installs a newer release before the command runs. A
/// failure only warns. The command that is running goes on with the old program; the next one has the
/// new. The look is noted before it is made, so a computer with no network is not asked at every command.
pub fn auto(home: &Home, config: &Config) {
    let off = std::env::var("AUTOPILOT_AUTO_UPDATE").is_ok_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "off" | "0" | "false"
        )
    });
    if !config.auto_update || off || std::env::var_os("AUTOPILOT_SESSION").is_some() {
        return;
    }
    let stamp = home.root().join("update-check");
    let now = chrono::Utc::now().timestamp();
    let last = std::fs::read_to_string(&stamp)
        .ok()
        .and_then(|text| text.trim().parse::<i64>().ok())
        .unwrap_or(0);
    if now - last < AUTO_HOURS * 3600 {
        return;
    }
    let _ = store::write_atomic(&stamp, &now.to_string());
    let result = releases().and_then(|base| {
        let tag = latest(&base, AUTO_TIMEOUT)?;
        if numbers(&tag)? <= numbers(CURRENT)? {
            return Ok(false);
        }
        say!(
            "Auto-update: version {} is out. Installing it…",
            tag.trim_start_matches('v')
        );
        update(
            home,
            Options {
                check: false,
                version: Some(tag),
                force: false,
            },
        )?;
        Ok(true)
    });
    if let Err(error) = result {
        say!(
            "{}",
            ui::warn(format!(
                "Auto-update failed: {error:#}. Try `autopilot update`, or turn it off with `autopilot config set auto-update false`."
            ))
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_compare_by_number_and_checksums_by_name() {
        assert!(numbers("v0.10.0").unwrap() > numbers("0.9.9").unwrap());
        assert!(numbers("v1.2").is_err() && numbers("v1.2.3.4").is_err());
        assert!(numbers("latest").is_err());
        let sums = "abc  autopilot-a.zip\nDEF *autopilot-b.tar.gz\n";
        assert_eq!(listed(sums, "autopilot-a.zip"), Some("abc"));
        assert_eq!(listed(sums, "autopilot-b.tar.gz"), Some("DEF"));
        assert_eq!(listed(sums, "autopilot-c.zip"), None);
        assert_eq!(
            sha256(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
