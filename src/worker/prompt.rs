//! The instructions of one session. They are written to a file; the agent's command line only names it.

use crate::store::{Delivery, Job, JobDir, Kind, Policy, Status, Task};
use std::fmt::Write;
use std::path::Path;

const BASE: &str = include_str!("../../templates/session.md");
const PLAN: &str = include_str!("../../templates/plan.md");
const WORK: &str = include_str!("../../templates/work.md");
const REVIEW: &str = include_str!("../../templates/review.md");
const CHECK: &str = include_str!("../../templates/check.md");
const DECIDE: &str = include_str!("../../templates/decide.md");
const ORCHESTRATE: &str = include_str!("../../templates/orchestrate.md");
const LEAD: &str = include_str!("../../templates/lead.md");
const LINK: &str = include_str!("../../templates/link.md");
const P4_COMMON: &str = include_str!("../../templates/p4-common.md");
const P4_REPORT: &str = include_str!("../../templates/p4-report.md");
const P4_OFFLINE: &str = include_str!("../../templates/p4-offline.md");
/// How many tasks of each kind a session sees. A prompt must not grow with a long queue.
const DONE_SHOWN: usize = 10;
const BLOCKED_SHOWN: usize = 10;
const WAITING_SHOWN: usize = 30;

pub struct Session<'a> {
    pub job: &'a Job,
    pub dir: &'a JobDir,
    /// `None` for a review session.
    pub task: Option<&'a Task>,
    pub tasks: &'a [Task],
    /// The folder this session works in: the project, or the worktree of its lane.
    pub folder: &'a Path,
    pub status_file: &'a Path,
    /// What the worker has to tell this session.
    pub note: &'a str,
    /// The list of files that were open in Perforce before this session.
    pub p4_baseline: &'a Path,
    /// The changelist of the task.
    pub p4_changelist: Option<u32>,
    /// Perforce cannot be asked: there is no changelist yet.
    pub p4_offline: bool,
    /// Where the session writes the description of that changelist.
    pub p4_description: &'a Path,
    pub policy: &'a Policy,
    pub rules: &'a Rules,
    /// Where proof pictures go, when the user gets them.
    pub pictures: Option<&'a Path>,
    /// How long the session may take.
    pub minutes: u64,
    /// This session is the orchestrator's.
    pub orchestrator: bool,
    /// The queues that a session may ask for work.
    pub ask: &'a [String],
}

/// The rules of one session, with the files they name read.
#[derive(Debug, Default)]
pub struct Rules {
    pub lines: Vec<String>,
    /// Each rule file with its name and content.
    pub files: Vec<(String, String)>,
}

pub fn build(session: &Session) -> String {
    let Session { job, dir, task, .. } = *session;
    let section = match task {
        None => REVIEW,
        Some(task) if task.kind == Kind::Plan => PLAN,
        Some(task) if task.kind == Kind::Check => CHECK,
        Some(task) if task.kind == Kind::Decide => DECIDE,
        Some(task) if task.kind == Kind::Lead => LEAD,
        Some(_) => WORK,
    };
    // Fixed values are replaced in the templates only; text of the user or an agent is added afterwards.
    let fill = |template: &str| {
        template
            // The worker puts its own folder first on the session's PATH.
            .replace("{{autopilot}}", "autopilot")
            .replace("{{notes}}", &dir.notes_file().display().to_string())
            .replace("{{status}}", &session.status_file.display().to_string())
            .replace("{{scratch}}", &job.temp.display().to_string())
            .replace("{{minutes}}", &session.minutes.to_string())
            .replace("{{task_id}}", task.map(|t| t.id.as_str()).unwrap_or(""))
            .replace("{{job_id}}", &job.id)
            .replace(
                "{{p4_changelist}}",
                &session
                    .p4_changelist
                    .map(|n| n.to_string())
                    .unwrap_or_default(),
            )
            .replace(
                "{{p4_description}}",
                &session.p4_description.display().to_string(),
            )
            .replace(
                "{{p4_delivery}}",
                if job.perforce == Delivery::Submit {
                    "submits it"
                } else {
                    "leaves it pending, for the user to submit"
                },
            )
            .replace(
                "{{p4_baseline}}",
                &session.p4_baseline.display().to_string(),
            )
    };
    let mut text = fill(BASE);
    let archive = crate::cleanup::notes_archive(dir);
    if archive.is_file() {
        let _ = write!(
            text,
            "\nOlder notes are in `{}`. Search it for what you need; never read it whole.\n",
            archive.display()
        );
    }
    text.push('\n');
    text.push_str(&fill(section));
    if session.orchestrator {
        text.push('\n');
        text.push_str(&fill(ORCHESTRATE));
    }

    let _ = write!(
        text,
        "\n## The job: {}\n\nWorking directory: {}\n\n### Goal\n{}\n\n### The goal is met when\n{}\n",
        job.title,
        session.folder.display(),
        job.goal.trim(),
        job.acceptance.trim()
    );
    if let Some(tree) = &job.worktree {
        let _ = write!(
            text,
            "\n### Git\nThe job works in its own git worktree. The job branch is `{}`. The worker commits your changes after each task, so do not commit, switch branches or push unless a task or a rule says so.\n",
            tree.branch
        );
        if let Some(task) = task.filter(|t| !t.lane.is_empty()) {
            let _ = writeln!(
                text,
                "You work in the lane `{}`, a separate worktree. Other lanes work at the same time: stay inside your working directory and change only what your task needs, so that the lanes merge cleanly.\n",
                task.lane
            );
        }
    }
    if !session.rules.lines.is_empty() || !session.rules.files.is_empty() {
        text.push_str("\n### Rules of this job (they override the general rules)\n");
        for rule in &session.rules.lines {
            let _ = writeln!(text, "- {rule}");
        }
        for (name, content) in &session.rules.files {
            let _ = writeln!(text, "\n#### From {name}\n{}", content.trim());
        }
    }
    if !session.policy.protected.is_empty() {
        text.push_str("\n### Protected files\nOnly a person changes these. The worker checks after every session and does not accept a task that changed one. If your task needs such a change, block it and say which.\n");
        for glob in &session.policy.protected {
            let _ = writeln!(text, "- {glob}");
        }
    }
    if session.policy.hooks.deliver.is_some() && task.is_some() {
        text.push_str("\n### Delivery\nThe worker delivers your changes itself after your report, once the checks pass. Do not commit or push.\n");
    }

    if let Some(task) = task {
        let _ = write!(text, "\n## Your task: {} — {}\n", task.id, task.title);
        for (heading, value) in [("Details", &task.details), ("Acceptance", &task.acceptance)] {
            if !value.trim().is_empty() {
                let _ = write!(text, "\n### {heading}\n{}\n", value.trim());
            }
        }
        if let Some(verify) = &task.verify {
            let shell = if cfg!(windows) {
                "`cmd.exe` (not PowerShell or Git Bash, which treat quotes, paths and line endings differently)"
            } else {
                "`sh`"
            };
            let _ = write!(
                text,
                "\n### Verification\nAfter your session the worker runs this command in the working directory with {shell}. It must exit with 0, or the task opens again:\n\n    {verify}\n"
            );
        }
        let built_on: Vec<String> = task
            .after
            .iter()
            .filter_map(|link| {
                let met = link.met.as_ref()?;
                Some(crate::links::describe(link, met))
            })
            .collect();
        if !built_on.is_empty() {
            let _ = write!(
                text,
                "\n### Work of other queues that this task builds on\n{}\n",
                built_on.join("\n")
            );
        }
        if matches!(task.kind, Kind::Work | Kind::Plan) && !session.ask.is_empty() {
            text.push_str(&fill(LINK).replace("{{queues}}", &session.ask.join(", ")));
        }
        if !task.handoff.is_empty() {
            let _ = write!(text, "\n### Handover\n{}\n", task.handoff);
        }
        if !task.last_failure.is_empty() {
            let _ = write!(
                text,
                "\n### The last attempt failed (attempt {} so far). Find out why before you repeat anything.\n```\n{}\n```\n",
                task.attempts,
                task.last_failure.trim()
            );
        }
    }

    // After the task, so that the delivery steps can speak of its verification.
    match (job.perforce, task) {
        (Delivery::Off, _) => {}
        (_, None) => text.push_str(
            "\n## Perforce\nThis project is in Perforce. In this review, do not edit, open or submit anything. A task that is missing or wrong gets a new task.\n",
        ),
        (_, Some(task)) if matches!(task.kind, Kind::Plan | Kind::Check | Kind::Decide | Kind::Lead) => text.push_str(
            "\n## Perforce\nThis project is in Perforce. This session changes no files, so make no changelist, and report with `--no-changes`.\n",
        ),
        (_, Some(_)) => {
            if session.p4_offline {
                text.push_str(&fill(P4_OFFLINE));
            } else {
                text.push_str(&fill(P4_COMMON));
                text.push_str(&fill(P4_REPORT));
            }
        }
    }

    if let Some(folder) = session.pictures.filter(|_| task.is_some()) {
        let _ = write!(
            text,
            "\n## Proof pictures\nThe user gets the newest pictures with progress notes. When your task has a result that can be seen, save at most 2 PNG files that show it in `{}`, named `<time>-<task>-<what>.png`. Put no secrets or personal data in a picture.\n",
            folder.display()
        );
    }

    if !session.note.is_empty() {
        let _ = write!(text, "\n## From the worker\n{}\n", session.note);
    }

    text.push_str("\n## The queue\n");
    let done: Vec<&Task> = session
        .tasks
        .iter()
        .filter(|t| t.status == Status::Done)
        .collect();
    let skipped = done.len().saturating_sub(DONE_SHOWN);
    if skipped > 0 {
        let _ = writeln!(text, "- {skipped} older tasks are done");
    }
    for item in done.iter().skip(skipped) {
        let _ = writeln!(
            text,
            "- done {}: {} — {}",
            item.id,
            item.title,
            one_line(&item.result)
        );
    }
    let (mut blocked, mut waiting) = (0, 0);
    for item in session.tasks {
        match item.status {
            Status::Blocked => {
                blocked += 1;
                if blocked <= BLOCKED_SHOWN {
                    let _ = writeln!(
                        text,
                        "- BLOCKED {}: {} — {}",
                        item.id,
                        item.title,
                        one_line(&item.result)
                    );
                }
            }
            Status::Delivering => {
                let _ = writeln!(
                    text,
                    "- checked, not delivered yet {}: {} (its files stay in its changelist: leave them)",
                    item.id, item.title
                );
            }
            Status::Open | Status::Active if task.is_none_or(|t| t.id != item.id) => {
                waiting += 1;
                if waiting <= WAITING_SHOWN {
                    let _ = writeln!(text, "- waiting {}: {}", item.id, one_line(&item.title));
                }
            }
            _ => {}
        }
    }
    for (count, shown, kind) in [
        (blocked, BLOCKED_SHOWN, "blocked"),
        (waiting, WAITING_SHOWN, "waiting"),
    ] {
        if count > shown {
            let _ = writeln!(text, "- {} more tasks are {kind}", count - shown);
        }
    }
    text
}

fn one_line(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() > 300 {
        line.chars().take(300).collect::<String>() + "…"
    } else {
        line
    }
}
