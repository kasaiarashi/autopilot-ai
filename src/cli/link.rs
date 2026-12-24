//! `autopilot link`: names for other queues, and the requests that sessions make to them.

use super::{own_job_only, refuse_inside_session, resolve_job};
use crate::links::{self, Request};
use crate::say;
use crate::store::{Home, Kind};
use crate::ui::{self, DIM, paint};
use anyhow::{Context, Result, bail};
use clap::Subcommand;
use std::path::PathBuf;

#[derive(Subcommand)]
pub enum LinkCommand {
    /// Name the queue of another project, so that tasks can wait for it (`name:T3`) and ask it for work
    Add {
        name: String,
        /// The project folder
        path: PathBuf,
        /// Tasks may wait for it, but no session may ask it for work
        #[arg(long)]
        no_requests: bool,
    },
    /// The named queues
    List,
    /// Forget a name. Tasks that wait for that queue go on waiting
    Remove { name: String },
    /// For a session: ask another queue for work that your task needs. The task then waits for it
    Request {
        queue: String,
        #[arg(long)]
        title: String,
        /// Everything the other session needs to know: it has none of your context
        #[arg(long, default_value = "")]
        details: String,
        #[arg(long, default_value = "")]
        acceptance: String,
    },
}

pub fn run(home: &Home, command: LinkCommand) -> Result<()> {
    match command {
        LinkCommand::Add {
            name,
            path,
            no_requests,
        } => {
            refuse_inside_session("link queues")?;
            let path = links::add(home, &name, &path, !no_requests)?;
            say!(
                "{}",
                ui::ok(format!("Queue '{name}' is {}.", path.display()))
            );
            say!(
                "  Wait for one of its tasks: `autopilot task add --title ... --after {name}:T3`."
            );
            if !no_requests {
                say!(
                    "  Sessions of your other projects may now ask it for work, which its agents do with every permission."
                );
            }
        }
        LinkCommand::List => {
            let all = links::all(home)?;
            if all.is_empty() {
                say!("No queues are named (`autopilot link add <name> <folder>`).");
            }
            for (name, queue) in all {
                let note = if queue.requests {
                    String::new()
                } else {
                    paint(DIM, "  no requests")
                };
                let missing = if queue.path.is_dir() {
                    String::new()
                } else {
                    paint(DIM, "  the folder is not there")
                };
                say!("{name:<12} {}{note}{missing}", queue.path.display());
            }
        }
        LinkCommand::Remove { name } => {
            refuse_inside_session("unlink queues")?;
            links::remove(home, &name)?;
            say!("{}", ui::ok(format!("Forgot the queue '{name}'.")));
        }
        LinkCommand::Request {
            queue,
            title,
            details,
            acceptance,
        } => {
            if std::env::var_os("AUTOPILOT_SESSION").is_none() {
                bail!(
                    "only a session asks for work. Add a task to that queue yourself with `autopilot task add --job <job>`"
                );
            }
            let id = std::env::var("AUTOPILOT_TASK")
                .ok()
                .filter(|id| !id.is_empty())
                .context("a review session cannot ask for work: add a task instead")?;
            let dir = resolve_job(home, std::env::var("AUTOPILOT_JOB").ok())?;
            own_job_only(&dir)?;
            let task = dir.queue().get(&id)?;
            if !matches!(task.kind, Kind::Work | Kind::Plan) {
                bail!("only a work or planning task asks for work");
            }
            links::record_request(
                home,
                &dir,
                &task,
                Request {
                    queue: queue.clone(),
                    title,
                    details,
                    acceptance,
                },
            )?;
            say!(
                "{}",
                ui::ok(format!(
                    "Noted the request to '{queue}'. End your session now, without reporting the task done or blocked: it runs again when that work is done."
                ))
            );
        }
    }
    Ok(())
}
