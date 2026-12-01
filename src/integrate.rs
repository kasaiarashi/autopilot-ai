//! Installs the `/autopilot` skill into the user folder of each agent CLI.

use crate::agents::Agent;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Path, PathBuf};

const SKILL: &str = include_str!("../templates/skill.md");
/// Marks a file as ours. A file without it is the user's and is not touched without `--force`.
pub const MARKER: &str = "managed-by: autopilot-ai";

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Written(PathBuf),
    Removed(PathBuf),
    NotInstalled,
}

pub fn skill_file(agent: &Agent, user_home: &Path) -> Option<PathBuf> {
    let dir = agent.skill_dir.as_ref()?;
    // Component by component, so that the path has the platform's separators only.
    let mut path = user_home.to_path_buf();
    path.extend(Path::new(dir).components());
    path.extend(["autopilot", "SKILL.md"]);
    Some(path)
}

/// True when the file is one that `install` wrote.
fn is_ours(path: &Path) -> Result<bool> {
    let text =
        fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok(text.contains(MARKER))
}

pub fn install(agent: &Agent, user_home: &Path, program: &Path, force: bool) -> Result<Outcome> {
    let Some(path) = skill_file(agent, user_home) else {
        bail!("{} has no known skill folder", agent.name);
    };
    if path.exists() && !force && !is_ours(&path)? {
        bail!(
            "{} exists and autopilot did not write it (use --force to replace it)",
            path.display()
        );
    }
    // Forward slashes work in PowerShell and in Git Bash.
    let program = program.display().to_string().replace('\\', "/");
    let text = SKILL
        .replace("{{agent}}", &agent.name)
        .replace("{{invoke}}", &agent.invoke)
        .replace("{{program}}", &program);
    crate::store::write_atomic(&path, &text)?;
    Ok(Outcome::Written(path))
}

pub fn uninstall(agent: &Agent, user_home: &Path, force: bool) -> Result<Outcome> {
    let Some(path) = skill_file(agent, user_home).filter(|path| path.exists()) else {
        return Ok(Outcome::NotInstalled);
    };
    if !force && !is_ours(&path)? {
        return Ok(Outcome::NotInstalled);
    }
    fs::remove_file(&path)?;
    // Removes the folder only when nothing else is in it.
    if let Some(folder) = path.parent() {
        let _ = fs::remove_dir(folder);
    }
    Ok(Outcome::Removed(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_and_removes_only_its_own_files() {
        let home = tempfile::tempdir().unwrap();
        let agent = crate::agents::builtins().remove(0);
        let path = skill_file(&agent, home.path()).unwrap();
        let program = Path::new("autopilot");

        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "the user's own skill").unwrap();
        assert!(install(&agent, home.path(), program, false).is_err());
        assert_eq!(
            uninstall(&agent, home.path(), false).unwrap(),
            Outcome::NotInstalled
        );
        install(&agent, home.path(), program, true).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(MARKER) && !text.contains("{{"));
        install(&agent, home.path(), program, false).unwrap();
        assert!(matches!(
            uninstall(&agent, home.path(), false).unwrap(),
            Outcome::Removed(_)
        ));
        assert!(!path.exists());
    }
}
