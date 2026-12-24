//! `job create`: turns a plan file into a job.

use crate::agents;
use crate::git;
use crate::links;
use crate::perforce;
use crate::say;
use crate::store::{
    self, Config, Delivery, Home, Hooks, Job, JobDir, JobState, Kind, Limits, NewTask, OnLimit,
    PhaseRules, Project, Role, Roles, Rule, Standing, Worktree, lane_name,
};
use crate::ui;
use crate::worker;
use anyhow::{Context, Result, bail};
use clap::Args;
use serde::Deserialize;
use std::io::Read;
use std::path::{Path, PathBuf};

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
    /// What autopilot does with a finished task in Perforce: submit it, leave its changelist pending
    /// (changelist), or off. Default: submit in a Perforce workspace
    #[arg(long, value_parser = delivery)]
    pub perforce: Option<Delivery>,
    /// Where the sessions keep temporary files. Default: .autopilot/temp in the project
    #[arg(long)]
    pub temp_dir: Option<PathBuf>,
    /// Where jobs, notes and logs are kept, instead of .autopilot in the project
    #[arg(long)]
    pub state_dir: Option<PathBuf>,
    /// The id of the job. Default: the date and the title
    #[arg(long)]
    pub id: Option<String>,
    /// Keep the worktree when the job is complete (the branch is always kept)
    #[arg(long)]
    pub keep_worktree: bool,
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
    orchestrator: Option<String>,
    /// `false`: a job that needs input stops for you instead of asking another model.
    #[serde(default)]
    auto_decide: Option<bool>,
    #[serde(default)]
    fallback: Vec<Role>,
    #[serde(default)]
    on_limit: OnLimit,
    #[serde(default)]
    worktree: bool,
    #[serde(default)]
    keep_worktree: bool,
    #[serde(default)]
    temp_dir: Option<PathBuf>,
    #[serde(default)]
    state_dir: Option<PathBuf>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    perforce: Option<Delivery>,
    #[serde(default)]
    rules: Vec<Rule>,
    #[serde(default)]
    phase_rules: PhaseRules,
    #[serde(default)]
    standing: Option<Standing>,
    #[serde(default)]
    limits: Limits,
    #[serde(default)]
    hooks: Hooks,
    #[serde(default)]
    verify: Option<String>,
    #[serde(default)]
    board: Option<crate::board::Link>,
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
        || limits.max_parallel == 0
        || limits.max_hours.is_nan()
        || limits.max_hours <= 0.0
    {
        bail!("every limit must be more than 0");
    }
    let roles = &plan.roles;
    if [&roles.default, &roles.plan, &roles.work, &roles.review]
        .iter()
        .any(|role| role.session_minutes == Some(0))
    {
        bail!("every limit must be more than 0");
    }
    if plan
        .fallback
        .iter()
        .any(|role| role.session_minutes.is_some())
    {
        bail!("`session_minutes` belongs in `roles`, not in `fallback`");
    }

    if args.agent.is_some() {
        plan.agent = args.agent;
    }
    if args.model.is_some() {
        plan.model = args.model;
    }
    let folder = args
        .workdir
        .clone()
        .or(plan.workdir.take())
        .map_or_else(super::current_directory, Ok)?;
    let mut workdir = std::path::absolute(&folder)?;
    if !workdir.is_dir() {
        bail!("the working directory {} does not exist", workdir.display());
    }
    super::bot::offer_setup(home, &workdir);
    let project = Project::new(&workdir);
    let config = Config::for_project(home, &project)?;
    if plan.roles.default.agent.is_none() {
        plan.roles.default.agent = plan.agent.take().or_else(|| config.default_agent.clone());
    }
    if plan.roles.default.model.is_none() {
        plan.roles.default.model = plan.model.take();
    }

    let mut tasks = plan.tasks;
    // `depends_on` may name a task of another queue too.
    for task in &mut tasks {
        let (linked, local): (Vec<String>, Vec<String>) = std::mem::take(&mut task.depends_on)
            .into_iter()
            .partition(|id| links::is_reference(id));
        task.depends_on = local;
        task.after.extend(linked);
    }
    // A standing job may start with nothing to do.
    if tasks.is_empty() && plan.standing.is_none() {
        tasks.push(NewTask {
            title: "Plan the work".into(),
            kind: Kind::Plan,
            details: "Turn the goal into concrete tasks.".into(),
            acceptance: "The queue holds the tasks that reach the goal.".into(),
            ..Default::default()
        });
    }

    let mut parallel = false;
    for task in &tasks {
        parallel |= !lane_name(&task.lane)?.is_empty();
        if let Some(agent) = &task.agent {
            agents::find(&config, agent)?;
        }
    }
    let use_worktree = args.worktree || plan.worktree || parallel;
    // The command line wins over the plan, which wins over the settings. Without any, the workspace tells.
    // The command line wins over the plan, which wins over the settings.
    let chosen = |argument: Option<PathBuf>, plan: Option<PathBuf>, setting: &Option<String>| {
        argument
            .or(plan)
            .or_else(|| setting.clone().map(PathBuf::from))
            .map(|chosen| project.resolve(&chosen))
    };
    let state_dir = chosen(args.state_dir, plan.state_dir.take(), &config.state_dir);
    let temp_base = chosen(args.temp_dir, plan.temp_dir.take(), &config.temp_dir)
        .or_else(|| state_dir.as_ref().map(|state| state.join("temp")))
        .unwrap_or_else(|| project.temp_dir());
    let perforce = args
        .perforce
        .or(plan.perforce)
        .or(config.perforce)
        .unwrap_or_else(|| {
            if perforce::is_workspace(&workdir, &temp_base) {
                Delivery::Submit
            } else {
                Delivery::Off
            }
        });
    if plan.board.is_some() && !use_worktree {
        bail!("a board job works in its own git worktree (`worktree`: true)");
    }
    if use_worktree && perforce != Delivery::Off {
        bail!(
            "a Perforce job works in place: parallel lanes and --worktree are git worktrees (use one lane, or set \"perforce\": \"off\")"
        );
    }
    if parallel && !(args.worktree || plan.worktree) {
        say!(
            "{}",
            ui::warn(
                "The plan has parallel lanes, so the job works in its own git worktree, not in place."
            )
        );
    }

    let jobs = match &state_dir {
        Some(state) => {
            Project::ensure_state(state)?;
            state.join("jobs")
        }
        None => {
            project.ensure(home)?;
            project.jobs_dir()
        }
    };
    let dir = match args.id.or(plan.id.take()) {
        Some(id) => {
            let valid = !id.is_empty()
                && id.len() <= 64
                && !id.starts_with('.')
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
            if !valid {
                bail!("job id '{id}' may hold only letters, digits, '-', '_' and '.', up to 64");
            }
            home.new_job(&jobs, &id, true)?
        }
        None => home.new_job(&jobs, &job_name(&plan.title), false)?,
    };
    let id = dir.id.clone();
    let mut job = Job {
        id,
        title: plan.title.trim().to_string(),
        goal: plan.goal,
        acceptance: plan.acceptance,
        workdir: workdir.clone(),
        project: workdir.clone(),
        worktree: None,
        temp: temp_base.join(&dir.id),
        perforce,
        on_limit: plan.on_limit,
        created: store::now(),
        roles: plan.roles,
        orchestrator: plan.orchestrator,
        auto_decide: plan.auto_decide,
        fallback: plan.fallback,
        rules: plan.rules,
        phase_rules: plan.phase_rules,
        standing: plan.standing,
        limits: plan.limits,
        hooks: plan.hooks,
        verify: plan.verify.filter(|v| !v.trim().is_empty()),
        board: plan.board.take(),
    };

    // From here on, a failure removes the new folder, so that no half-made job stays behind.
    let result = (|| -> Result<()> {
        for name in worker::agents_of(&job, &[], &config) {
            agents::find(&config, &name)?;
        }
        for task in &mut tasks {
            task.links = task
                .after
                .iter()
                .map(|reference| links::resolve(home, &dir.id, reference))
                .collect::<Result<_>>()?;
        }
        dir.queue().add_all(tasks)?;
        if use_worktree {
            let keep = args.keep_worktree || plan.keep_worktree;
            let base = match &config.worktree_dir {
                Some(chosen) => project.resolve(Path::new(chosen)),
                None => home.root().join("worktrees"),
            };
            let tree = add_worktree(&base.join(&job.id), &job.id, &job.project, keep)?;
            workdir = tree.root.join(&tree.subdir);
            job.workdir = workdir.clone();
            job.worktree = Some(tree);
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
        let _ = home.forget_job(&dir.id);
        return Err(error);
    }

    say!(
        "{}",
        ui::ok(format!(
            "Created job {} for {}",
            job.id,
            job.project.display()
        ))
    );
    if let Some(tree) = &job.worktree {
        say!("  branch {} in {}", tree.branch, tree.root.display());
    }
    match job.perforce {
        Delivery::Off => {}
        Delivery::Changelist => say!(
            "{}",
            ui::warn("Perforce: each task goes into its own changelist and stays pending.")
        ),
        Delivery::Submit => say!(
            "{}",
            ui::warn(
                "Perforce: autopilot SUBMITS each verified task to the server (use --perforce changelist to review first)."
            )
        ),
    }
    Ok(dir)
}

/// The id of a job: the date and a short form of the title.
fn job_name(title: &str) -> String {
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
    format!("{date}-{slug}").trim_end_matches('-').to_string()
}

fn delivery(text: &str) -> std::result::Result<Delivery, String> {
    match text {
        "off" => Ok(Delivery::Off),
        "changelist" => Ok(Delivery::Changelist),
        "submit" => Ok(Delivery::Submit),
        _ => Err("use off, changelist or submit".to_string()),
    }
}

fn add_worktree(root: &Path, id: &str, project: &Path, keep: bool) -> Result<Worktree> {
    // The path of the folder inside the repository, so that the job works in the same place.
    let subdir = git::run(project, &["rev-parse", "--show-prefix"])
        .context("a worktree needs a git repository (parallel lanes need one too)")?;
    let repo = PathBuf::from(git::run(project, &["rev-parse", "--show-toplevel"])?);
    git::run(&repo, &["rev-parse", "--verify", "HEAD"])
        .context("the repository needs a first commit")?;
    let root = root.to_path_buf();
    let branch = format!("autopilot/{id}");
    if git::is_dirty(&repo)? {
        say!(
            "{}",
            ui::warn(format!(
                "Uncommitted changes of {} are not in the worktree.",
                repo.display()
            ))
        );
    }
    git::add_worktree(&repo, &root, &branch, "HEAD")?;
    Ok(Worktree {
        repo,
        root,
        branch,
        subdir: PathBuf::from(subdir),
        keep,
    })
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
