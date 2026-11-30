//! The instructions of one session. They are written to a file; the agent's command line only names it.

use crate::store::{Job, JobDir, Kind, Status, Task};
use std::fmt::Write;

const BASE: &str = include_str!("../../templates/session.md");
const PLAN: &str = include_str!("../../templates/plan.md");
const WORK: &str = include_str!("../../templates/work.md");
const REVIEW: &str = include_str!("../../templates/review.md");
/// How many finished tasks a session sees.
const DONE_SHOWN: usize = 10;

pub struct Session<'a> {
    pub job: &'a Job,
    pub dir: &'a JobDir,
    /// `None` for a review session.
    pub task: Option<&'a Task>,
    pub tasks: &'a [Task],
    pub session_minutes: u64,
    pub program: &'a str,
}

pub fn build(session: &Session) -> String {
    let Session { job, dir, task, .. } = *session;
    let section = match task {
        None => REVIEW,
        Some(task) if task.kind == Kind::Plan => PLAN,
        Some(_) => WORK,
    };
    // Fixed values are replaced in the templates only; text of the user or an agent is added afterwards.
    let fill = |template: &str| {
        template
            .replace("{{autopilot}}", session.program)
            .replace("{{notes}}", &dir.notes_file().display().to_string())
            .replace("{{status}}", &dir.status_file().display().to_string())
            .replace("{{scratch}}", &dir.root().join("tmp").display().to_string())
            .replace("{{minutes}}", &session.session_minutes.to_string())
            .replace("{{task_id}}", task.map(|t| t.id.as_str()).unwrap_or(""))
    };
    let mut text = fill(BASE);
    text.push('\n');
    text.push_str(&fill(section));

    let _ = write!(
        text,
        "\n## The job: {}\n\nWorking directory: {}\n\n### Goal\n{}\n\n### The goal is met when\n{}\n",
        job.title,
        job.workdir.display(),
        job.goal.trim(),
        job.acceptance.trim()
    );
    if !job.rules.is_empty() {
        text.push_str("\n### Rules of this job (they override the general rules)\n");
        for rule in &job.rules {
            let _ = writeln!(text, "- {rule}");
        }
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
        if !task.last_failure.is_empty() {
            let _ = write!(
                text,
                "\n### The last attempt failed (attempt {} so far). Find out why before you repeat anything.\n```\n{}\n```\n",
                task.attempts,
                task.last_failure.trim()
            );
        }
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
    for item in session.tasks {
        match item.status {
            Status::Blocked => {
                let _ = writeln!(
                    text,
                    "- BLOCKED {}: {} — {}",
                    item.id,
                    item.title,
                    one_line(&item.result)
                );
            }
            Status::Open | Status::Active if task.is_none_or(|t| t.id != item.id) => {
                let _ = writeln!(text, "- waiting {}: {}", item.id, item.title);
            }
            _ => {}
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
