//! `autopilot board`: the lead hands out tasks, and every developer's autopilot takes its own.

use super::{current_directory, refuse_inside_session, start};
use crate::board::{self, ANYONE, Board, Hub, Item, Link, NewItem, State};
use crate::git;
use crate::say;
use crate::store::{self, Home, JobDir, JobStatus, NewTask, Status};
use crate::ui::{self, BOLD, DIM, paint};
use crate::who;
use crate::worker::detach;
use anyhow::{Context, Result, bail};
use chrono::Utc;
use clap::{Args, Subcommand};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

#[derive(Args)]
pub struct RemoteArgs {
    /// The git remote that holds the board and trunk
    #[arg(long, default_value = "origin")]
    remote: String,
}

#[derive(Subcommand)]
pub enum BoardCommand {
    /// Start the team's board in this repository. You become its lead
    Init {
        /// The branch that finished work goes to. Default: the branch you are on
        #[arg(long)]
        trunk: Option<String>,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// The lead gives out tasks: one on the command line, or many from a file
    Assign {
        /// The title of the task
        title: Option<String>,
        /// A JSON file with a list of tasks (`title`, `to`, `details`, `acceptance`, `verify`, `depends_on`,
        /// `priority`, `id`), or `-` for standard input
        #[arg(long, conflicts_with = "title")]
        from: Option<PathBuf>,
        /// Who does it: an email, or `any` (the first free autopilot takes it). Default: any
        #[arg(long)]
        to: Option<String>,
        #[arg(long)]
        details: Option<String>,
        #[arg(long)]
        acceptance: Option<String>,
        /// A command that must pass before the task counts as done
        #[arg(long)]
        verify: Option<String>,
        /// Board tasks that must be done first
        #[arg(long, value_delimiter = ',')]
        depends_on: Vec<String>,
        /// Take it before the other ready tasks
        #[arg(long)]
        priority: bool,
        #[arg(long)]
        id: Option<String>,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// Show the board: who works on what
    List {
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// The lead takes a task back from whoever holds it, for anybody or for `--to`
    Release {
        id: String,
        #[arg(long)]
        to: Option<String>,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// The lead cancels a task. The one who holds it stops working on it
    Cancel {
        id: String,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// The lead lets another developer assign too
    Lead {
        email: String,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// Take the tasks that are yours, work on them with your agents, and deliver them to trunk
    Work {
        /// How many tasks may be open at once on this computer
        #[arg(long, default_value_t = 1)]
        slots: usize,
        /// Seconds between looks at the board
        #[arg(long, default_value_t = 30)]
        poll: u64,
        /// Look once and leave
        #[arg(long)]
        once: bool,
        /// Run in the background
        #[arg(long, conflicts_with = "once")]
        background: bool,
        #[command(flatten)]
        remote: RemoteArgs,
    },
    /// End a background `board work`
    Stop,
}

pub fn run(home: &Home, command: BoardCommand) -> Result<()> {
    match command {
        BoardCommand::Init { trunk, remote } => init(home, trunk, &remote.remote),
        BoardCommand::Assign {
            title,
            from,
            to,
            details,
            acceptance,
            verify,
            depends_on,
            priority,
            id,
            remote,
        } => {
            let new = match (title, from) {
                (Some(title), None) => vec![NewItem {
                    id,
                    title,
                    details: details.unwrap_or_default(),
                    acceptance: acceptance.unwrap_or_default(),
                    verify,
                    depends_on,
                    priority,
                    to,
                    ..Default::default()
                }],
                (None, Some(file)) => read_items(&file, to.as_deref())?,
                _ => bail!("give a title, or `--from <file>`"),
            };
            assign(home, &remote.remote, &new)
        }
        BoardCommand::List { remote } => list(home, &remote.remote),
        BoardCommand::Release { id, to, remote } => {
            let (hub, me) = hub(home, &remote.remote)?;
            hub.change(&format!("Release {id}"), |board| {
                board.release(&me, &id, to.as_deref())
            })?;
            say!("{}", ui::ok(format!("{id} is free again.")));
            Ok(())
        }
        BoardCommand::Cancel { id, remote } => {
            let (hub, me) = hub(home, &remote.remote)?;
            hub.change(&format!("Cancel {id}"), |board| board.cancel(&me, &id))?;
            say!("{}", ui::ok(format!("{id} is cancelled.")));
            Ok(())
        }
        BoardCommand::Lead { email, remote } => {
            let (hub, me) = hub(home, &remote.remote)?;
            hub.change("Add a lead", |board| board.add_lead(&me, &email))?;
            say!("{}", ui::ok(format!("{email} can assign tasks now.")));
            Ok(())
        }
        BoardCommand::Work {
            slots,
            poll,
            once,
            background,
            remote,
        } => work(
            home,
            slots.max(1),
            poll.max(5),
            once,
            background,
            &remote.remote,
        ),
        BoardCommand::Stop => stop(home),
    }
}

/// The folder of the repository, and who the user is. Both are needed for every board command.
fn repo_and_me() -> Result<(PathBuf, String)> {
    let folder = current_directory()?;
    let repo = git::run(&folder, &["rev-parse", "--show-toplevel"])
        .context("the board needs a git repository (run this in the project)")?;
    let me = who::find(&folder)
        .map(|who| who.email)
        .filter(|email| !email.is_empty())
        .context(
            "autopilot does not know your email: set AUTOPILOT_DEVELOPER_EMAIL, or `git config user.email`",
        )?;
    Ok((PathBuf::from(repo), board::normal(&me)))
}

fn hub(home: &Home, remote: &str) -> Result<(Hub, String)> {
    let (repo, me) = repo_and_me()?;
    Ok((Hub::open(home, &repo, remote, &me)?, me))
}

fn init(home: &Home, trunk: Option<String>, remote: &str) -> Result<()> {
    let (repo, me) = repo_and_me()?;
    let trunk = match trunk {
        Some(trunk) => trunk,
        None => git::run(&repo, &["rev-parse", "--abbrev-ref", "HEAD"])?,
    };
    if trunk == "HEAD" {
        bail!("you are not on a branch: name trunk with `--trunk main`");
    }
    let hub = Hub::open(home, &repo, remote, &me)?;
    hub.create(&Board::new(&me, &trunk))?;
    say!(
        "{}",
        ui::ok(format!(
            "The board is started on the branch {} of {remote}. You are the lead; trunk is {trunk}.",
            board::BRANCH
        ))
    );
    say!(
        "Give out tasks with `autopilot board assign`. Everybody who works on them runs `autopilot board work`."
    );
    Ok(())
}

fn read_items(file: &Path, to: Option<&str>) -> Result<Vec<NewItem>> {
    let text = if file == Path::new("-") {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
        text
    } else {
        std::fs::read_to_string(file).with_context(|| format!("cannot read {}", file.display()))?
    };
    let text = text.trim_start_matches('\u{feff}');
    let value: serde_json::Value = serde_json::from_str(text).context("the file is not JSON")?;
    let list = match value {
        serde_json::Value::Array(_) => value,
        serde_json::Value::Object(mut object) => object
            .remove("tasks")
            .context("the file holds a list of tasks, or an object with `tasks`")?,
        _ => bail!("the file holds a list of tasks"),
    };
    let mut items: Vec<NewItem> =
        serde_json::from_value(list).context("a task of the file is not valid")?;
    if let Some(to) = to {
        for item in &mut items {
            item.to.get_or_insert_with(|| to.to_string());
        }
    }
    Ok(items)
}

fn assign(home: &Home, remote: &str, new: &[NewItem]) -> Result<()> {
    let (hub, me) = hub(home, remote)?;
    let ids = hub.change("Assign tasks", |board| board.assign(&me, new, Utc::now()))?;
    for (id, task) in ids.iter().zip(new) {
        say!(
            "{id}  {}  {}",
            task.to.as_deref().unwrap_or(ANYONE),
            task.title.trim()
        );
    }
    say!(
        "{}",
        ui::ok(format!("{} task(s) are on the board.", ids.len()))
    );
    Ok(())
}

fn list(home: &Home, remote: &str) -> Result<()> {
    let (hub, me) = hub(home, remote)?;
    let board = hub.read()?;
    say!(
        "{}  trunk {}  lead {}{}",
        paint(BOLD, "Board"),
        board.trunk,
        board.leads.join(", "),
        if board.is_lead(&me) { " (you)" } else { "" }
    );
    if board.items.is_empty() {
        say!("No tasks yet.");
        return Ok(());
    }
    let now = Utc::now();
    for item in &board.items {
        say!("{}", line(&board, item, now, &me));
    }
    Ok(())
}

fn line(board: &Board, item: &Item, now: chrono::DateTime<Utc>, me: &str) -> String {
    let state = match item.state {
        State::Claimed if board.stale(item, now) => "stale".to_string(),
        state => state.label().to_string(),
    };
    let who = match item.state {
        State::Claimed | State::Blocked => item.claimed_by.clone(),
        State::Done if !item.claimed_by.is_empty() => item.claimed_by.clone(),
        _ => item.assignee.clone(),
    };
    let mark = if who == me { " (you)" } else { "" };
    let mut text = format!("{:<5} {:<9} {}{mark}  {}", item.id, state, who, item.title);
    if item.state == State::Done && !item.commit.is_empty() {
        text.push_str(&paint(DIM, format!("  {}", item.commit)));
    }
    if item.state == State::Blocked && !item.result.is_empty() {
        text.push_str(&paint(DIM, format!("  {}", first_line(&item.result))));
    }
    text
}

fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(100)
        .collect()
}

const JOB: &str = "board";
const STOP_FILE: &str = "board-stop";

/// The job that does this developer's board tasks in this project: a standing job in its own worktree,
/// started from trunk. It is made once.
pub(super) fn ensure_job(home: &Home, repo: &Path, link: &Link) -> Result<JobDir> {
    let existing = home.list_jobs()?.into_iter().find(|(_, job)| {
        job.board.is_some() && store::normalized(job.project()) == store::normalized(repo)
    });
    if let Some((dir, _)) = existing {
        return Ok(dir);
    }
    // Job ids are shared by all projects of this computer.
    let id = (1..)
        .map(|number| match number {
            1 => JOB.to_string(),
            _ => format!("{JOB}-{number}"),
        })
        .find(|id| !home.has_job(id).unwrap_or(false))
        .expect("an unused id exists");
    let plan = serde_json::json!({
        "id": id,
        "title": "Tasks from the team board",
        "goal": "Do the tasks that the team's lead assigned to this developer's autopilot, one by one.",
        "acceptance": "Each task is done as its own text says, and its verify command passes.",
        "worktree": true,
        "standing": {},
        "board": link,
        "rules": [
            "autopilot puts each finished task on trunk itself: do not push, merge or switch branches.",
            "If a task cannot be done, or needs a decision of the lead, run `autopilot task block` with the reason."
        ],
        "tasks": []
    });
    let scratch = home.root().join("temp");
    std::fs::create_dir_all(&scratch)?;
    let file = scratch.join("board-job.json");
    store::write_json(&file, &plan)?;
    let dir = super::create::create(
        home,
        super::create::CreateArgs {
            from: file.clone(),
            workdir: Some(repo.to_path_buf()),
            agent: None,
            model: None,
            worktree: true,
            perforce: Some(store::Delivery::Off),
            temp_dir: None,
            state_dir: None,
            id: None,
            keep_worktree: true,
            start: false,
        },
    );
    let _ = std::fs::remove_file(&file);
    let dir = dir?;
    // The job's branch must begin at trunk, not at what the developer has checked out.
    let at_trunk = || -> Result<()> {
        let job = dir.load_job()?;
        let tree = job.worktree.as_ref().context("the job has no worktree")?;
        git::run(&tree.root, &["fetch", "-q", &link.remote, &link.trunk])?;
        git::run(&tree.root, &["reset", "-q", "--hard", "FETCH_HEAD"])?;
        Ok(())
    };
    if let Err(error) = at_trunk() {
        // A job with a wrong start must not stay: it would be used again.
        let _ = crate::cleanup::remove_job(home, &dir, true);
        return Err(error);
    }
    Ok(dir)
}

fn work(
    home: &Home,
    slots: usize,
    poll: u64,
    once: bool,
    background: bool,
    remote: &str,
) -> Result<()> {
    refuse_inside_session("run the board worker")?;
    let (repo, me) = repo_and_me()?;
    let hub = Hub::open(home, &repo, remote, &me)?;
    let board = hub.read()?;
    let link = Link {
        remote: remote.to_string(),
        trunk: board.trunk.clone(),
        who: me.clone(),
    };
    let dir = ensure_job(home, &repo, &link)?;
    // A job of an older version, or of another identity.
    dir.change_job(|job| {
        job.board = Some(link.clone());
        Ok(())
    })?;
    if background {
        let exe = std::env::current_exe()?;
        let slots = slots.to_string();
        let poll = poll.to_string();
        let _ = std::fs::remove_file(dir.root().join(STOP_FILE));
        detach::start(
            &exe,
            &[
                "board", "work", "--slots", &slots, "--poll", &poll, "--remote", remote,
            ],
            &repo,
        )?;
        say!(
            "{}",
            ui::ok("The board worker runs in the background (`autopilot board stop` ends it).")
        );
        return Ok(());
    }
    let Some(_alone) = store::try_lock(&dir.root().join("board-work.lock"))? else {
        bail!("a board worker already runs for this project");
    };
    let _ = std::fs::remove_file(dir.root().join(STOP_FILE));
    say!(
        "Board worker for {me}: trunk {}, {slots} task(s) at a time, every {poll} s.",
        link.trunk
    );
    loop {
        match tick(&hub, &dir, &me, slots) {
            Ok(()) => {}
            // Offline, or the remote is busy: the agents go on with what they have.
            Err(error) => say!("{}", ui::warn(format!("board: {error:#}"))),
        }
        if once || dir.root().join(STOP_FILE).exists() {
            return Ok(());
        }
        if !dir.is_running()
            && has_work(&dir)?
            && !held_back(&dir)?
            && let Err(error) = start(home, &dir)
        {
            say!(
                "{}",
                ui::warn(format!("could not start the worker: {error:#}"))
            );
        }
        for _ in 0..poll {
            if dir.root().join(STOP_FILE).exists() {
                return Ok(());
            }
            thread::sleep(Duration::from_secs(1));
        }
    }
}

fn stop(home: &Home) -> Result<()> {
    let (repo, _) = repo_and_me()?;
    let Some((dir, _)) = home.list_jobs()?.into_iter().find(|(_, job)| {
        job.board.is_some() && store::normalized(job.project()) == store::normalized(&repo)
    }) else {
        bail!("this project has no board job");
    };
    std::fs::write(dir.root().join(STOP_FILE), "stop")?;
    say!(
        "The board worker ends within a minute. The agents' worker goes on until `autopilot pause`."
    );
    Ok(())
}

fn live(status: Status) -> bool {
    matches!(
        status,
        Status::Open | Status::Active | Status::Reported | Status::Delivering
    )
}

/// Did the user pause or stop the job? Then the board worker leaves it so.
fn held_back(dir: &JobDir) -> Result<bool> {
    Ok(matches!(
        dir.load_state()?.status,
        JobStatus::Paused | JobStatus::Stopped
    ))
}

fn has_work(dir: &JobDir) -> Result<bool> {
    Ok(dir.queue().tasks()?.iter().any(|task| live(task.status)))
}

/// One look at the board: report what the agents did, keep the claims alive, take more tasks while there
/// is room, and hand the claimed tasks to the agents.
fn tick(hub: &Hub, dir: &JobDir, me: &str, slots: usize) -> Result<()> {
    let queue = dir.queue();
    let local = queue.tasks()?;
    let now = Utc::now();
    let busy = local.iter().filter(|task| live(task.status)).count();
    let mut room = slots.saturating_sub(busy);
    let mut taken: Vec<String> = Vec::new();
    let mut lost: Vec<(String, String)> = Vec::new();
    let board = hub.change("Report and claim", |board| {
        taken.clear();
        lost.clear();
        let mut free = room;
        let mut beating = Vec::new();
        for task in &local {
            let Ok(item) = board.get(&task.id) else {
                continue;
            };
            let mine = item.claimed_by == me;
            let item_state = item.state;
            // A task that the lead cancelled or finished is left as it is.
            let held = mine && matches!(item_state, State::Claimed | State::Blocked);
            match task.status {
                // Done for the board only when its check and fix tasks are done too: what waits for it
                // on other computers must not start before.
                Status::Done if held && store::settled(&local, &task.id) == Some(true) => {
                    let commit = commit_of(&task.result);
                    board.finish(
                        &task.id,
                        me,
                        State::Done,
                        &commit,
                        &first_line(&task.result),
                    )?;
                }
                Status::Done if held => beating.push(task.id.clone()),
                Status::Blocked if held => {
                    board.finish(&task.id, me, State::Blocked, "", &task.result)?;
                }
                status if live(status) => {
                    if mine && matches!(item_state, State::Claimed | State::Blocked) {
                        if item_state == State::Blocked {
                            board.finish(&task.id, me, State::Claimed, "", "")?;
                        }
                        beating.push(task.id.clone());
                    } else if !mine || item_state == State::Cancelled {
                        lost.push((task.id.clone(), item_state.label().to_string()));
                    }
                }
                _ => {}
            }
        }
        board.beat(me, &beating, now);
        let ready: Vec<String> = board
            .open_for(me, now)
            .iter()
            .map(|item| item.id.clone())
            .collect();
        for id in ready {
            if free == 0 {
                break;
            }
            // A task that this computer already has (blocked or done before) is not taken again.
            if local.iter().any(|task| {
                task.id.eq_ignore_ascii_case(&id) && !matches!(task.status, Status::Blocked)
            }) {
                continue;
            }
            board.claim(&id, me, now)?;
            taken.push(id);
            free -= 1;
        }
        Ok(board.clone())
    })?;
    room = room.saturating_sub(taken.len());
    let _ = room;
    for (id, why) in &lost {
        let reason = format!("The board no longer gives this task to you ({why}).");
        let _ = queue.update(id, |task| {
            if live(task.status) {
                task.status = Status::Blocked;
                task.result = reason.clone();
            }
            Ok(())
        });
        say!("{}", ui::warn(format!("{id} was taken back: {why}")));
    }
    // Every claimed task that is not in the local queue yet, also one that an earlier crash left behind.
    for item in &board.items {
        if item.state != State::Claimed || item.claimed_by != me {
            continue;
        }
        match local
            .iter()
            .find(|task| task.id.eq_ignore_ascii_case(&item.id))
        {
            None => {
                queue.add(new_task(item))?;
                say!("{}", ui::ok(format!("Took {}: {}", item.id, item.title)));
            }
            Some(task) if task.status == Status::Blocked && taken.contains(&item.id) => {
                queue.reopen(&task.id, "Given to this computer again by the board.")?;
                say!(
                    "{}",
                    ui::ok(format!("Took {} again: {}", item.id, item.title))
                );
            }
            Some(_) => {}
        }
    }
    Ok(())
}

fn new_task(item: &Item) -> NewTask {
    let mut details = item.details.clone();
    if !details.is_empty() {
        details.push_str("\n\n");
    }
    details.push_str(&format!(
        "This task is {} of the team board, given by {}.",
        item.id, item.created_by
    ));
    NewTask {
        id: Some(item.id.clone()),
        title: item.title.clone(),
        details,
        acceptance: item.acceptance.clone(),
        verify: item.verify.clone(),
        priority: item.priority,
        ..Default::default()
    }
}

/// The commit that the worker noted in a task's result: `(on trunk: abc123)`.
fn commit_of(result: &str) -> String {
    result
        .rsplit_once("(on trunk: ")
        .and_then(|(_, rest)| rest.split_once(')'))
        .map(|(commit, _)| commit.to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_commit_comes_from_the_result_line() {
        assert_eq!(
            commit_of("Added export (on trunk: 1a2b3c4d5e)"),
            "1a2b3c4d5e"
        );
        assert_eq!(commit_of("no commit here"), "");
    }
}
