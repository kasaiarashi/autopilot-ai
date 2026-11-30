//! `job create`: turns a plan file into a job.

use crate::agents;
use crate::store::{
    self, Config, Home, Hooks, Job, JobDir, JobState, Kind, Limits, NewTask, Role, Roles,
};
use crate::worker;
use anyhow::{Context, Result, bail};
use clap::Args;
use serde::Deserialize;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

pub const EXAMPLE: &str = include_str!("../../templates/plan-example.json");
const SLUG_CHARS: usize = 30;

#[derive(Args)]
pub struct CreateArgs {
    /// The plan file (JSON), or `-` for standard input
    #[arg(long)]
    pub from: PathBuf,
    /// The project folder. Default: `workdir` of the plan, else the current folder
    #[arg(long)]
    pub workdir: Option<PathBuf>,
    /// The agent, over the one in the plan
    #[arg(long)]
    pub agent: Option<String>,
    /// The model, over the one in the plan
    #[arg(long)]
    pub model: Option<String>,
    /// Work in a new git worktree and branch, not in the folder itself
    #[arg(long)]
    pub worktree: bool,
    /// Start the worker at once
    #[arg(long)]
    pub start: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanFile {
    title: String,
    goal: String,
    acceptance: String,
    #[serde(default)]
    workdir: Option<PathBuf>,
    #[serde(default)]
    agent: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    roles: Roles,
    #[serde(default)]
    fallback: Vec<Role>,
    #[serde(default)]
    rules: Vec<String>,
    #[serde(default)]
    limits: Limits,
    #[serde(default)]
    hooks: Hooks,
    #[serde(default)]
    verify: Option<String>,
    #[serde(default)]
    tasks: Vec<NewTask>,
}

pub fn create(home: &Home, args: CreateArgs) -> Result<JobDir> {
    let text = if args.from == Path::new("-") {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        text
    } else {
        std::fs::read_to_string(&args.from)
            .with_context(|| format!("cannot read {}", args.from.display()))?
    };
    // Windows editors and PowerShell can put a byte order mark first.
    let mut plan: PlanFile = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .context("the plan file is not valid (see `autopilot schema`)")?;
    for (name, value) in [
        ("title", &plan.title),
        ("goal", &plan.goal),
        ("acceptance", &plan.acceptance),
    ] {
        if value.trim().is_empty() {
            bail!("the plan needs a `{name}`");
        }
    }
    let limits = &plan.limits;
    if limits.max_sessions == 0
        || limits.session_minutes == 0
        || limits.max_attempts == 0
        || limits.max_review_rounds == 0
        || limits.max_no_progress == 0
        || limits.verify_minutes == 0
        || limits.max_hours.is_nan()
        || limits.max_hours <= 0.0
    {
        bail!("every limit must be more than 0");
    }

    if args.agent.is_some() {
        plan.agent = args.agent;
    }
    if args.model.is_some() {
        plan.model = args.model;
    }
    let config = Config::load(home)?;
    if plan.roles.default.agent.is_none() {
        plan.roles.default.agent = plan.agent.take().or_else(|| config.default_agent.clone());
    }
    if plan.roles.default.model.is_none() {
        plan.roles.default.model = plan.model.take();
    }

    let folder = args
        .workdir
        .or(plan.workdir.take())
        .map_or_else(super::current_directory, Ok)?;
    let mut workdir = std::path::absolute(&folder)?;
    if !workdir.is_dir() {
        bail!("the working directory {} does not exist", workdir.display());
    }

    let mut tasks = plan.tasks;
    if tasks.is_empty() {
        tasks.push(NewTask {
            title: "Plan the work".into(),
            kind: Kind::Plan,
            details: "Turn the goal into concrete tasks.".into(),
            acceptance: "The queue holds the tasks that reach the goal.".into(),
            ..Default::default()
        });
    }

    let (id, dir) = new_job_dir(home, &plan.title)?;
    let mut job = Job {
        id,
        title: plan.title.trim().to_string(),
        goal: plan.goal,
        acceptance: plan.acceptance,
        workdir: workdir.clone(),
        created: store::now(),
        roles: plan.roles,
        fallback: plan.fallback,
        rules: plan.rules,
        limits: plan.limits,
        hooks: plan.hooks,
        verify: plan.verify.filter(|v| !v.trim().is_empty()),
    };

    // From here on, a failure removes the new folder, so that no half-made job stays behind.
    let result = (|| -> Result<()> {
        for name in worker::agents_of(&job, &config) {
            agents::find(&config, &name)?;
        }
        dir.queue().add_all(tasks)?;
        if args.worktree {
            workdir = add_worktree(home, &job.id, &job.workdir)?;
            job.workdir = workdir.clone();
            job.rules.push(format!(
                "This job runs in its own git worktree on the branch autopilot/{}. Commit your work after each task. Do not push.",
                job.id
            ));
        }
        store::write_json(&dir.job_file(), &job)?;
        dir.save_state(&JobState::default())?;
        store::write_atomic(
            &dir.notes_file(),
            "# Notes\nWhat the next session needs to know.\n",
        )?;
        store::write_atomic(&dir.status_file(), "Now: not started\n")
    })();
    if let Err(error) = result {
        let _ = std::fs::remove_dir_all(dir.root());
        return Err(error);
    }

    println!("Created job {} in {}", job.id, job.workdir.display());
    Ok(dir)
}

/// Makes a folder for a new job. The id is the date and a short form of the title.
fn new_job_dir(home: &Home, title: &str) -> Result<(String, JobDir)> {
    let mut slug = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= SLUG_CHARS {
            break;
        }
    }
    let date = chrono::Local::now().format("%Y%m%d").to_string();
    let base = format!("{date}-{slug}");
    let base = base.trim_end_matches('-');
    std::fs::create_dir_all(home.jobs_dir())?;
    for number in 1.. {
        let id = if number == 1 {
            base.to_string()
        } else {
            format!("{base}-{number}")
        };
        let dir = home.job(&id);
        match std::fs::create_dir(dir.root()) {
            Ok(()) => return Ok((id, dir)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error.into()),
        }
    }
    unreachable!("the numbers do not run out")
}

fn git(folder: &Path, arguments: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(arguments)
        .output()
        .context("cannot run git")?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn add_worktree(home: &Home, id: &str, folder: &Path) -> Result<PathBuf> {
    // The path of the folder inside the repository, so that the job works in the same place.
    let inside = git(folder, &["rev-parse", "--show-prefix"])
        .context("--worktree needs a git repository")?;
    let target = home.root().join("worktrees").join(id);
    std::fs::create_dir_all(home.root().join("worktrees"))?;
    let branch = format!("autopilot/{id}");
    git(
        folder,
        &["worktree", "add", "-b", &branch, &target.to_string_lossy()],
    )?;
    if !git(folder, &["status", "--porcelain"])?.is_empty() {
        println!(
            "Note: uncommitted changes of {} are not in the worktree.",
            folder.display()
        );
    }
    Ok(target.join(inside))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_example_plan_is_valid() {
        let plan: PlanFile = serde_json::from_str(EXAMPLE).unwrap();
        assert!(!plan.tasks.is_empty());
    }
}
