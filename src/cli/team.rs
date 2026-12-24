//! `autopilot team`: a board across projects and computers, a lead that splits goals among them, and the
//! loop that does each computer's part.

use super::{refuse_inside_session, start};
use crate::board::{self, ANYONE, Board, Goal, GoalState, Item, Link, Member, NewItem, State};
use crate::git;
use crate::links;
use crate::notify::{Level, Note, Notifier};
use crate::say;
use crate::store::{
    self, CLAUDE, Config, Home, JobDir, JobStatus, Kind, Met, NewTask, SharedLimits, Status, Task,
};
use crate::team::{self, Joined, REMOTE, STOP_FILE, Setup, WORK_LOCK};
use crate::ui::{self, BOLD, DIM, paint};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, Utc};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::thread;

/// The job of this computer whose sessions plan the goals.
const LEAD_JOB: &str = "team-lead";
/// What a goal may come to before the lead stops by itself: it spends the members' quota unasked.
const MAX_ITEMS: usize = 50;
const MAX_ROUNDS: u32 = 10;
/// A sign of life is pushed this often at most: every push is a commit of the board.
const BEAT_MINUTES: i64 = 10;
const DIGEST_HOURS: u64 = 4;

#[derive(Subcommand)]
pub enum TeamCommand {
    /// Start a team's board in a git repository of its own. You become its lead
    Init { url: String },
    /// Work on the team's queues with this computer
    Join {
        url: String,
        /// A queue and its project folder here, as `name=folder`. Give one for each
        #[arg(long = "queue", required = true, value_name = "NAME=FOLDER")]
        queues: Vec<String>,
    },
    /// Take your tasks, feed them to your queues, and report them. Runs until `team stop`
    Work {
        /// How many board tasks may be open at once in each queue here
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
    },
    /// End a background `team work`
    Stop,
    /// Give a goal to the lead's agent, which splits it into tasks for the queues and people by itself
    Lead {
        #[arg(required_unless_present = "stop")]
        goal: Option<String>,
        #[arg(long, default_value = "")]
        acceptance: String,
        /// Stop working on your goals. Tasks already given out stay
        #[arg(long, conflicts_with = "goal")]
        stop: bool,
        /// Do not start `team work` in the background
        #[arg(long)]
        no_work: bool,
    },
    /// Give out one task (the lead)
    Assign {
        title: String,
        #[arg(long)]
        queue: String,
        /// An email, or `any`. Default: any
        #[arg(long)]
        to: Option<String>,
        #[arg(long, default_value = "")]
        details: String,
        #[arg(long, default_value = "")]
        acceptance: String,
        #[arg(long)]
        verify: Option<String>,
        /// Board tasks that must be done first
        #[arg(long, value_delimiter = ',')]
        depends_on: Vec<String>,
        #[arg(long)]
        priority: bool,
        /// The goal that the task serves
        #[arg(long)]
        goal: Option<String>,
    },
    /// Take a task back from whoever holds it (the lead)
    Release {
        id: String,
        #[arg(long)]
        to: Option<String>,
    },
    /// Cancel a task (the lead)
    Cancel { id: String },
    /// Declare a goal met (the lead)
    GoalDone {
        id: String,
        #[arg(long)]
        summary: String,
    },
    /// Who works on what: goals, people, queues and tasks
    Status {
        /// Show it again every N seconds
        #[arg(long, value_name = "N", num_args = 0..=1, default_missing_value = "15")]
        watch: Option<u64>,
    },
}

pub fn run(home: &Home, command: TeamCommand) -> Result<()> {
    match command {
        TeamCommand::Init { url } => init(home, &url),
        TeamCommand::Join { url, queues } => join(home, &url, &queues),
        TeamCommand::Work {
            slots,
            poll,
            once,
            background,
        } => work(home, slots.max(1), poll.max(5), once, background),
        TeamCommand::Stop => {
            refuse_inside_session("stop the team worker")?;
            store::write_atomic(&team::folder(home).join(STOP_FILE), "stop\n")?;
            say!("The team worker ends within a minute. Its agents go on until `autopilot pause`.");
            Ok(())
        }
        TeamCommand::Lead {
            goal,
            acceptance,
            stop,
            no_work,
        } => lead(home, goal, acceptance, stop, no_work),
        TeamCommand::Assign {
            title,
            queue,
            to,
            details,
            acceptance,
            verify,
            depends_on,
            priority,
            goal,
        } => assign(
            home,
            NewItem {
                title,
                queue,
                to,
                details,
                acceptance,
                verify,
                depends_on,
                priority,
                goal: goal.unwrap_or_default(),
                id: None,
            },
        ),
        TeamCommand::Release { id, to } => {
            lead_only_session()?;
            let setup = team::current(home)?;
            team::change(home, &setup, &format!("Release {id}"), |board| {
                board.release(&setup.who, &id, to.as_deref())
            })?;
            say!("{}", ui::ok(format!("{id} is free again.")));
            Ok(())
        }
        TeamCommand::Cancel { id } => {
            lead_only_session()?;
            let setup = team::current(home)?;
            team::change(home, &setup, &format!("Cancel {id}"), |board| {
                board.cancel(&setup.who, &id)
            })?;
            say!("{}", ui::ok(format!("{id} is cancelled.")));
            Ok(())
        }
        TeamCommand::GoalDone { id, summary } => goal_done(home, &id, &summary),
        TeamCommand::Status { watch } => status(home, watch),
    }
}

/// Of the sessions, only the lead's give out work.
fn lead_only_session() -> Result<()> {
    if std::env::var_os("AUTOPILOT_SESSION").is_some()
        && std::env::var("AUTOPILOT_JOB").as_deref() != Ok(LEAD_JOB)
    {
        bail!("a worker session cannot change the team's board");
    }
    Ok(())
}

fn init(home: &Home, url: &str) -> Result<()> {
    refuse_inside_session("start a board")?;
    let me = team::identity(&std::env::current_dir()?);
    board::Hub::at(home, url, &me).create(&Board::new(&me, ""))?;
    say!(
        "{}",
        ui::ok(format!(
            "The team's board is started. You ({me}) are its lead."
        ))
    );
    say!("  Everybody, you too: `autopilot team join {url} --queue name=folder`.");
    say!(
        "  Whoever can push to that repository can give your agents work, which they do with every permission: keep it to the team."
    );
    Ok(())
}

/// The branch that finished work of this folder goes to, when it is a git project with a remote.
fn trunk_of(path: &Path) -> Option<String> {
    if crate::perforce::is_workspace(path, &path.join(".autopilot").join("temp")) {
        return None;
    }
    git::run(path, &["remote", "get-url", REMOTE]).ok()?;
    git::run(path, &["rev-parse", "--abbrev-ref", "HEAD"])
        .ok()
        .filter(|branch| branch != "HEAD")
}

fn join(home: &Home, url: &str, queues: &[String]) -> Result<()> {
    refuse_inside_session("join a team")?;
    let mut joined = BTreeMap::new();
    for queue in queues {
        let (name, path) = queue
            .split_once('=')
            .with_context(|| format!("give `--queue name=folder`, not '{queue}'"))?;
        links::valid_name(name)?;
        let path = std::path::absolute(path)?;
        if !path.is_dir() {
            bail!("the folder {} does not exist", path.display());
        }
        let trunk = trunk_of(&path);
        joined.insert(name.to_string(), Joined { path, trunk });
    }
    let first = joined
        .values()
        .next()
        .map(|q| q.path.clone())
        .unwrap_or_default();
    let setup = Setup {
        url: Some(url.to_string()),
        who: team::identity(&first),
        queues: joined,
    };
    team::read(home, &setup)?;
    for (name, queue) in &setup.queues {
        links::add(home, name, &queue.path, true)?;
    }
    team::save(home, &setup)?;
    team::change(home, &setup, "Join", |board| {
        let member = board.members.entry(setup.who.clone()).or_default();
        member.queues = setup.queues.keys().cloned().collect();
        member.seen = Utc::now().to_rfc3339();
        Ok(())
    })?;
    say!(
        "{}",
        ui::ok(format!(
            "Joined as {}: {}.",
            setup.who,
            setup.queues.keys().cloned().collect::<Vec<_>>().join(", ")
        ))
    );
    say!("  Run `autopilot team work --background` to take your tasks.");
    say!(
        "  The team's lead, and members whose sessions ask you, give your agents work to do with every permission."
    );
    Ok(())
}

fn assign(home: &Home, mut new: NewItem) -> Result<()> {
    lead_only_session()?;
    let from_lead = std::env::var_os("AUTOPILOT_SESSION").is_some();
    if from_lead && new.goal.is_empty() {
        bail!("name the goal that the task serves with --goal");
    }
    new.goal = new.goal.to_uppercase();
    let setup = team::current(home)?;
    let id = team::change(home, &setup, "Assign a task", |board| {
        let known = setup.queues.contains_key(&new.queue)
            || board
                .members
                .values()
                .any(|m| m.queues.contains(&new.queue));
        if !known {
            bail!("no member of the team works on a queue '{}'", new.queue);
        }
        if !new.goal.is_empty() {
            if !board
                .goals
                .iter()
                .any(|g| g.id == new.goal && g.state == GoalState::Active)
            {
                bail!("there is no open goal '{}'", new.goal);
            }
            if board.items.iter().filter(|i| i.goal == new.goal).count() >= MAX_ITEMS {
                bail!(
                    "goal {} has {MAX_ITEMS} tasks already, which is the limit",
                    new.goal
                );
            }
        }
        Ok(board
            .assign(&setup.who, std::slice::from_ref(&new), Utc::now())?
            .remove(0))
    })?;
    say!("{}", ui::ok(format!("{id} is on the board.")));
    Ok(())
}

fn goal_done(home: &Home, id: &str, summary: &str) -> Result<()> {
    lead_only_session()?;
    let setup = team::current(home)?;
    team::change(home, &setup, "A goal is met", |board| {
        if !board.is_lead(&setup.who) {
            bail!("only the lead declares a goal met");
        }
        let goal = board
            .goals
            .iter_mut()
            .find(|g| g.id.eq_ignore_ascii_case(id))
            .with_context(|| format!("there is no goal '{id}'"))?;
        goal.state = GoalState::Done;
        goal.summary = summary.to_string();
        Ok(())
    })?;
    notify(
        home,
        &setup,
        Level::Good,
        &format!("goal {id} is met"),
        vec![summary.to_string()],
    );
    say!("{}", ui::ok(format!("Goal {id} is met.")));
    Ok(())
}

fn lead(
    home: &Home,
    goal: Option<String>,
    acceptance: String,
    stop: bool,
    no_work: bool,
) -> Result<()> {
    refuse_inside_session("give a goal")?;
    let setup = team::current(home)?;
    if stop {
        let stopped = team::change(home, &setup, "Stop the goals", |board| {
            let mut stopped = Vec::new();
            for goal in &mut board.goals {
                if goal.state == GoalState::Active && goal.created_by == setup.who {
                    goal.state = GoalState::Stopped;
                    stopped.push(goal.id.clone());
                }
            }
            Ok(stopped)
        })?;
        if stopped.is_empty() {
            say!("You have no open goal.");
        } else {
            say!("{}", ui::ok(format!("Stopped {}.", stopped.join(", "))));
        }
        return Ok(());
    }
    let text = goal.unwrap_or_default().trim().to_string();
    if text.is_empty() {
        bail!("say what the goal is");
    }
    let id = team::change(home, &setup, "A new goal", |board| {
        if !board.is_lead(&setup.who) {
            bail!("only the lead gives goals (you are {})", setup.who);
        }
        let id = format!("G{}", board.goals.len() + 1);
        board.goals.push(Goal {
            id: id.clone(),
            text: text.clone(),
            acceptance: acceptance.clone(),
            created_by: setup.who.clone(),
            ..Default::default()
        });
        Ok(id)
    })?;
    say!(
        "{}",
        ui::ok(format!(
            "Goal {id}: the lead splits it into tasks and gives them out without asking (at most {MAX_ITEMS} tasks and {MAX_ROUNDS} rounds)."
        ))
    );
    say!("  `autopilot team status` shows them; `autopilot team lead --stop` ends it.");
    if !no_work && store::try_lock(&team::folder(home).join(WORK_LOCK))?.is_some() {
        background(home, 1, 30)?;
    }
    Ok(())
}

fn background(home: &Home, slots: usize, poll: u64) -> Result<()> {
    let _ = std::fs::remove_file(team::folder(home).join(STOP_FILE));
    std::fs::create_dir_all(team::folder(home))?;
    team::start_worker(&[
        "team",
        "work",
        "--slots",
        &slots.to_string(),
        "--poll",
        &poll.to_string(),
    ])?;
    say!(
        "{}",
        ui::ok("The team worker runs in the background (`autopilot team stop` ends it).")
    );
    Ok(())
}

fn work(home: &Home, slots: usize, poll: u64, once: bool, detached: bool) -> Result<()> {
    refuse_inside_session("run the team worker")?;
    // Fails early where there is no team.
    team::current(home)?;
    if detached {
        return background(home, slots, poll);
    }
    std::fs::create_dir_all(team::folder(home))?;
    let lock = team::folder(home).join(WORK_LOCK);
    let _alone = if once {
        None
    } else {
        let Some(alone) = store::try_lock(&lock)? else {
            bail!("a team worker already runs on this computer");
        };
        Some(alone)
    };
    let stop = team::folder(home).join(STOP_FILE);
    if !once {
        let _ = std::fs::remove_file(&stop);
    }
    loop {
        // A home that was removed is not made again by the locks below.
        if !home.root().exists() {
            return Ok(());
        }
        // Two looks at once would take the same task twice: one waits while the other looks.
        let turn = store::lock(&team::folder(home).join("tick.lock"))?;
        // Read again: queues can be joined and linked while this runs.
        let looked = team::current(home).and_then(|setup| {
            let board = tick(home, &setup, slots)?;
            lead_goals(home, &setup, &board)?;
            digest(home, &setup, &board)
        });
        drop(turn);
        if let Err(error) = looked {
            // Offline, or the remote is busy: the agents go on with what they have.
            if once {
                return Err(error);
            }
            say!("{}", ui::warn(format!("team: {error:#}")));
        }
        if once || stop.exists() {
            return Ok(());
        }
        for _ in 0..poll {
            if stop.exists() {
                return Ok(());
            }
            thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}

/// A board task as this computer has it.
struct Held {
    dir: JobDir,
    task: Task,
    settled: bool,
}

fn live(status: Status) -> bool {
    matches!(
        status,
        Status::Open | Status::Active | Status::Reported | Status::Delivering
    )
}

/// The board tasks of the jobs of this computer's queues, by the id of the board, and the folders
/// with a job whose tasks cannot be read.
fn held_here(home: &Home, setup: &Setup) -> Result<(BTreeMap<String, Held>, Vec<String>)> {
    let folders: Vec<String> = setup
        .queues
        .values()
        .map(|queue| store::normalized(&queue.path))
        .collect();
    let mut held = BTreeMap::new();
    let mut unread = Vec::new();
    for (dir, job) in home.list_jobs()? {
        let folder = store::normalized(job.project());
        if !folders.contains(&folder) {
            continue;
        }
        let tasks = match dir.queue().tasks() {
            Ok(tasks) => tasks,
            Err(error) => {
                say!("{}", ui::warn(format!("job {}: {error:#}", job.id)));
                unread.push(folder);
                continue;
            }
        };
        for task in tasks.iter().filter(|task| !task.team.is_empty()) {
            let settled = store::settled(&tasks, &task.id) == Some(true);
            held.insert(
                task.team.clone(),
                Held {
                    dir: dir.clone(),
                    task: task.clone(),
                    settled,
                },
            );
        }
    }
    Ok((held, unread))
}

/// When every agent that this computer would use is at its limit: until when.
fn limited_until(home: &Home) -> Result<String> {
    let config = Config::load(home)?;
    let limits = SharedLimits::new(home).active()?;
    let names = std::iter::once(config.default_agent.unwrap_or_else(|| CLAUDE.to_string()))
        .chain(config.fallback_agents);
    let mut earliest = None;
    for name in names {
        let Some(limit) = limits.get(&name) else {
            return Ok(String::new());
        };
        let until = limit.until.with_timezone(&Utc);
        earliest = Some(earliest.map_or(until, |e: DateTime<Utc>| e.min(until)));
    }
    Ok(earliest.map(|e| e.to_rfc3339()).unwrap_or_default())
}

fn older_than(time: &str, minutes: i64, now: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(time)
        .map(|time| now - time.with_timezone(&Utc) >= Duration::minutes(minutes))
        .unwrap_or(true)
}

/// Gives the tasks of a member who is gone quiet, or out of usage, to another who serves the queue.
fn nudge(board: &mut Board, me: &str, now: DateTime<Utc>) -> Vec<String> {
    let limited = |member: &Member| {
        DateTime::parse_from_rfc3339(&member.limited_until)
            .is_ok_and(|until| until.with_timezone(&Utc) > now)
    };
    let mut moves = Vec::new();
    for item in &board.items {
        if item.state != State::Claimed || item.claimed_by == me {
            continue;
        }
        let holder = board.members.get(&item.claimed_by);
        let why = if board.stale(item, now) {
            "has been quiet too long"
        } else if holder.is_some_and(limited) {
            "is out of usage"
        } else {
            continue;
        };
        let lease = board.lease_minutes;
        let other = board.members.iter().find(|(email, member)| {
            **email != item.claimed_by
                && member.queues.contains(&item.queue)
                && !limited(member)
                && !older_than(&member.seen, lease, now)
        });
        if let Some((email, _)) = other {
            moves.push((
                item.id.clone(),
                email.clone(),
                format!(
                    "{}: {} {why}, so {email} takes it over.",
                    item.id, item.claimed_by
                ),
            ));
        }
    }
    let mut notes = Vec::new();
    for (id, to, note) in moves {
        if board.release(me, &id, Some(&to)).is_ok() {
            notes.push(note);
        }
    }
    notes
}

fn first_line(text: &str) -> String {
    text.lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(300)
        .collect()
}

/// What the board is told that a done task came to: its changelist, or its commit on trunk.
fn commit_of(task: &Task) -> String {
    match task.changelist {
        Some(number) => format!("CL {number}"),
        None => task
            .result
            .rsplit_once("(on trunk: ")
            .and_then(|(_, rest)| rest.split_once(')'))
            .map(|(commit, _)| commit.to_string())
            .unwrap_or_default(),
    }
}

/// One look at the board: report what the agents did, keep the claims alive, take more tasks while there
/// is room, hand them to the queues, and start their workers. Returns the board as it is then.
fn tick(home: &Home, setup: &Setup, slots: usize) -> Result<Board> {
    let (local, unread) = held_here(home, setup)?;
    // What an unreadable job holds is not known: its queue takes nothing until it can be read.
    let unknown = |queue: &Joined| unread.contains(&store::normalized(&queue.path));
    let limited = limited_until(home)?;
    let me = setup.who.clone();
    let now = Utc::now();
    let mut taken: Vec<String> = Vec::new();
    let mut lost: Vec<(String, String)> = Vec::new();
    let mut nudged: Vec<String> = Vec::new();
    let board = team::change(home, setup, "Report and claim", |board| {
        taken.clear();
        lost.clear();
        let mut beating = Vec::new();
        for (id, held) in &local {
            let Ok(item) = board.get(id) else {
                continue;
            };
            let state = item.state;
            let mine = item.claimed_by == me;
            let holding = mine && matches!(state, State::Claimed | State::Blocked);
            let due = older_than(&item.heartbeat, BEAT_MINUTES, now);
            match held.task.status {
                // Done for the team only when its check and fix tasks are done too.
                Status::Done if holding && held.settled => {
                    board.finish(
                        id,
                        &me,
                        State::Done,
                        &commit_of(&held.task),
                        &first_line(&held.task.result),
                    )?;
                }
                Status::Done if holding && due => beating.push(id.clone()),
                Status::Blocked if holding => {
                    board.finish(id, &me, State::Blocked, "", &held.task.result)?;
                }
                Status::Cancelled if holding => {
                    let why = format!("Cancelled on {me}'s computer. {}", held.task.result);
                    board.finish(id, &me, State::Blocked, "", why.trim())?;
                }
                status if live(status) => {
                    if holding {
                        if state == State::Blocked {
                            board.finish(id, &me, State::Claimed, "", "")?;
                        }
                        if due {
                            beating.push(id.clone());
                        }
                    } else if state != State::Done {
                        lost.push((id.clone(), state.label().to_string()));
                    }
                }
                _ => {}
            }
        }
        board.beat(&me, &beating, now);
        for (queue, joined) in &setup.queues {
            if unknown(joined) {
                continue;
            }
            let busy = local
                .iter()
                .filter(|(_, held)| live(held.task.status))
                .filter(|(id, _)| board.get(id).is_ok_and(|i| i.queue == *queue))
                .count();
            let mut free = slots.saturating_sub(busy);
            let ready: Vec<String> = board
                .open_for(&me, now)
                .iter()
                .filter(|item| item.queue == *queue)
                .map(|item| item.id.clone())
                .collect();
            for id in ready {
                if free == 0 {
                    break;
                }
                // What this computer has done or has in hand is not taken again.
                if local
                    .get(&id)
                    .is_some_and(|held| held.task.status != Status::Blocked)
                {
                    continue;
                }
                board.claim(&id, &me, now)?;
                taken.push(id);
                free -= 1;
            }
        }
        let member = Member {
            queues: setup.queues.keys().cloned().collect(),
            seen: now.to_rfc3339(),
            tasks: local
                .iter()
                .filter(|(_, held)| live(held.task.status))
                .map(|(id, _)| id.clone())
                .collect(),
            limited_until: limited.clone(),
        };
        let news = board.members.get(&me).is_none_or(|before| {
            (&before.queues, &before.tasks, &before.limited_until)
                != (&member.queues, &member.tasks, &member.limited_until)
                || older_than(&before.seen, BEAT_MINUTES, now)
        });
        if news {
            board.members.insert(me.clone(), member);
        }
        nudged = if board.is_lead(&me) {
            nudge(board, &me, now)
        } else {
            Vec::new()
        };
        Ok(board.clone())
    })?;

    for (id, why) in &lost {
        let reason = format!("The board no longer gives this task to you ({why}).");
        if let Some(held) = local.get(id) {
            held.dir.queue().update(&held.task.id, |task| {
                if live(task.status) {
                    task.status = Status::Blocked;
                    task.result = reason.clone();
                }
                Ok(())
            })?;
        }
        say!("{}", ui::warn(format!("{id} was taken back: {why}")));
    }
    if !nudged.is_empty() {
        notify(home, setup, Level::Warning, "tasks moved", nudged);
    }
    // Every claimed task that no queue has yet, also one that an earlier crash left behind.
    for item in &board.items {
        if item.state != State::Claimed || item.claimed_by != me {
            continue;
        }
        let Some(queue) = setup.queues.get(&item.queue).filter(|q| !unknown(q)) else {
            continue;
        };
        match local.get(&item.id) {
            None => {
                let dir = queue_job(home, setup, &item.queue, queue)?;
                if let Err(error) = links::check_worker_knows_links(&dir) {
                    say!("{}", ui::warn(format!("{}: {error:#}", item.id)));
                    continue;
                }
                add_item(home, &dir, &board, item)?;
                say!(
                    "{}",
                    ui::ok(format!("Took {} into {}: {}", item.id, dir.id, item.title))
                );
            }
            Some(held) if held.task.status == Status::Blocked && taken.contains(&item.id) => {
                held.dir
                    .queue()
                    .reopen(&held.task.id, "Given to this computer again by the board.")?;
                say!(
                    "{}",
                    ui::ok(format!("Took {} again: {}", item.id, item.title))
                );
            }
            Some(_) => {}
        }
    }
    // A worker that the user paused or stopped stays so.
    let mut started = Vec::new();
    for held in held_here(home, setup)?.0.into_values() {
        let held_back = matches!(
            held.dir.load_state()?.status,
            JobStatus::Paused | JobStatus::Stopped
        );
        if live(held.task.status)
            && !held_back
            && !held.dir.is_running()
            && !started.contains(&held.dir.id)
        {
            started.push(held.dir.id.clone());
            if let Err(error) = start(home, &held.dir) {
                say!(
                    "{}",
                    ui::warn(format!("job {} did not start: {error:#}", held.dir.id))
                );
            }
        }
    }
    Ok(board)
}

/// The job that does this queue's board tasks.
fn queue_job(home: &Home, setup: &Setup, name: &str, queue: &Joined) -> Result<JobDir> {
    match &queue.trunk {
        Some(trunk) => super::board::ensure_job(
            home,
            &queue.path,
            &Link {
                remote: REMOTE.to_string(),
                trunk: trunk.clone(),
                who: setup.who.clone(),
            },
        ),
        None => links::target_job(home, name, &queue.path, LEAD_JOB),
    }
}

fn add_item(home: &Home, dir: &JobDir, board: &Board, item: &Item) -> Result<()> {
    let mut details = item.details.clone();
    if !details.is_empty() {
        details.push_str("\n\n");
    }
    details.push_str(&format!(
        "This task is {} of the team board, given by {}.",
        item.id, item.created_by
    ));
    // What it builds on is done: the task is told what came of it.
    let after: Vec<store::Link> = item
        .depends_on
        .iter()
        .filter_map(|id| board.get(id).ok())
        .filter(|needed| needed.state == State::Done)
        .map(|needed| {
            let met: Met = team::met(home, needed);
            store::Link {
                name: format!("{}:{}", links::TEAM, needed.id),
                job: String::new(),
                task: needed.id.clone(),
                met: Some(met),
            }
        })
        .collect();
    let taken = dir.queue().get(&item.id).is_ok();
    dir.queue().add(NewTask {
        id: (!taken).then(|| item.id.clone()),
        title: item.title.clone(),
        details,
        acceptance: item.acceptance.clone(),
        verify: item.verify.clone(),
        priority: item.priority,
        links: after,
        team: item.id.clone(),
        ..Default::default()
    })?;
    Ok(())
}

fn lead_job(home: &Home) -> Result<JobDir> {
    if home.has_job(LEAD_JOB)? {
        return home.open_job(LEAD_JOB);
    }
    let folder: PathBuf = team::folder(home).join("lead");
    std::fs::create_dir_all(&folder)?;
    let plan = serde_json::json!({
        "id": LEAD_JOB,
        "title": "Lead of the team",
        "goal": "Split the team's goals into tasks and steer them until they are met.",
        "acceptance": "Each goal is declared met.",
        "standing": {},
        "perforce": "off",
        "auto_decide": false,
        "limits": { "max_sessions": "unlimited", "max_hours": "unlimited" },
        "rules": ["Change no files: you give out work with `autopilot team` commands."],
        "tasks": []
    });
    let file = team::folder(home).join("lead.json");
    store::write_json(&file, &plan)?;
    let made = super::create_job(home, &file, &folder);
    let _ = std::fs::remove_file(&file);
    made
}

/// The tasks of a goal that have ended, one way or another.
fn ended(board: &Board, goal: &str) -> String {
    board
        .items
        .iter()
        .filter(|item| item.goal == goal)
        .filter(|item| !matches!(item.state, State::Todo | State::Claimed))
        .map(|item| format!("{}:{}", item.id, item.state.label()))
        .collect::<Vec<_>>()
        .join(",")
}

/// What the lead's session is told about a goal.
fn brief(board: &Board, goal: &Goal) -> String {
    let mut text = format!("Goal {}: {}\n", goal.id, goal.text);
    if !goal.acceptance.is_empty() {
        text.push_str(&format!("It is met when: {}\n", goal.acceptance));
    }
    text.push_str("\n### People and their queues\n");
    for (email, member) in &board.members {
        text.push_str(&format!("- {email}: {}\n", member.queues.join(", ")));
    }
    text.push_str("\n### Tasks of this goal so far\n");
    let mut none = true;
    for item in board.items.iter().filter(|item| item.goal == goal.id) {
        none = false;
        text.push_str(&format!(
            "- {} [{}] queue {}, for {}: {}",
            item.id,
            item.state.label(),
            item.queue,
            item.assignee,
            item.title
        ));
        if !item.result.is_empty() {
            text.push_str(&format!(" — {}", first_line(&item.result)));
        }
        if !item.commit.is_empty() {
            text.push_str(&format!(" ({})", item.commit));
        }
        text.push('\n');
    }
    if none {
        text.push_str("None yet.\n");
    }
    text
}

/// The lead's part: asks its agent to plan each goal of this computer when something ended.
fn lead_goals(home: &Home, setup: &Setup, board: &Board) -> Result<()> {
    let goals: Vec<&Goal> = board
        .goals
        .iter()
        .filter(|goal| goal.state == GoalState::Active && goal.created_by == setup.who)
        .collect();
    if goals.is_empty() {
        return Ok(());
    }
    let dir = lead_job(home)?;
    for goal in goals {
        let title = format!("Plan goal {}", goal.id);
        let planning = dir
            .queue()
            .tasks()?
            .iter()
            .any(|task| live(task.status) && task.title == title);
        if planning {
            continue;
        }
        // Read now, after the planning is seen to be over: what it added must be counted.
        let fresh = team::read(home, setup)?;
        let Some(goal) = fresh
            .goals
            .iter()
            .find(|g| g.id == goal.id && g.state == GoalState::Active)
        else {
            continue;
        };
        let ended = ended(&fresh, &goal.id);
        let open = fresh
            .items
            .iter()
            .any(|i| i.goal == goal.id && matches!(i.state, State::Todo | State::Claimed));
        let due = goal.rounds == 0 || ended != goal.seen;
        let stop = if due && goal.rounds >= MAX_ROUNDS {
            Some(format!("it was planned {MAX_ROUNDS} times"))
        } else if !due && !open {
            Some("the lead added nothing and did not declare it met".to_string())
        } else {
            None
        };
        if let Some(why) = stop {
            team::change(home, setup, "Stop a goal", |board| {
                for found in board.goals.iter_mut().filter(|g| g.id == goal.id) {
                    found.state = GoalState::Stopped;
                    found.summary = why.clone();
                }
                Ok(())
            })?;
            notify(
                home,
                setup,
                Level::Warning,
                &format!("goal {} stopped", goal.id),
                vec![why.clone(), goal.text.clone()],
            );
            continue;
        }
        if !due {
            continue;
        }
        dir.queue().add(NewTask {
            title,
            kind: Kind::Lead,
            details: brief(&fresh, goal),
            ..Default::default()
        })?;
        team::change(home, setup, "Plan a goal", |board| {
            for found in board.goals.iter_mut().filter(|g| g.id == goal.id) {
                found.rounds += 1;
                found.seen = ended.clone();
            }
            Ok(())
        })?;
    }
    let waiting = dir.queue().tasks()?.iter().any(|task| live(task.status));
    let held_back = matches!(
        dir.load_state()?.status,
        JobStatus::Paused | JobStatus::Stopped
    );
    if waiting && !held_back && !dir.is_running() {
        start(home, &dir)?;
    }
    Ok(())
}

fn notify(home: &Home, setup: &Setup, level: Level, title: &str, lines: Vec<String>) {
    let Some(folder) = setup.queues.values().next().map(|q| q.path.clone()) else {
        return;
    };
    let Ok(config) = Config::for_project(home, &store::Project::new(&folder)) else {
        return;
    };
    let note = Note {
        level,
        title: format!("team: {title}"),
        lines,
    };
    for (channel, result) in Notifier::from_config(&config, &folder).send(&note) {
        if let Err(error) = result {
            say!("{}", ui::warn(format!("{}: {error}", channel.name())));
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Sent {
    at: String,
    lines: Vec<String>,
}

/// A summary for the team, from the lead, now and then when something changed.
fn digest(home: &Home, setup: &Setup, board: &Board) -> Result<()> {
    let hours = Config::load(home)?
        .team
        .digest_hours
        .unwrap_or(DIGEST_HOURS);
    if hours == 0 || !board.is_lead(&setup.who) || board.items.is_empty() {
        return Ok(());
    }
    let file = team::folder(home).join("digest.json");
    let before: Sent = store::read_json(&file)?.unwrap_or_default();
    let now = Utc::now();
    let lines = summary(board, now);
    if lines == before.lines || !older_than(&before.at, (hours * 60) as i64, now) {
        return Ok(());
    }
    // The first look notes where things stand, without a message.
    if !before.at.is_empty() {
        notify(home, setup, Level::Info, "digest", lines.clone());
    }
    store::write_json(
        &file,
        &Sent {
            at: now.to_rfc3339(),
            lines,
        },
    )
}

fn summary(board: &Board, now: DateTime<Utc>) -> Vec<String> {
    let count = |items: &[&Item], state| items.iter().filter(|i| i.state == state).count();
    let mut lines = Vec::new();
    let all: Vec<&Item> = board.items.iter().collect();
    lines.push(format!(
        "{} done, {} in work, {} waiting, {} blocked",
        count(&all, State::Done),
        count(&all, State::Claimed),
        count(&all, State::Todo),
        count(&all, State::Blocked)
    ));
    for goal in board.goals.iter().filter(|g| g.state == GoalState::Active) {
        lines.push(format!("Goal {}: {}", goal.id, first_line(&goal.text)));
    }
    for item in &board.items {
        match item.state {
            State::Claimed if board.stale(item, now) => lines.push(format!(
                "Quiet: {} with {}: {}",
                item.id, item.claimed_by, item.title
            )),
            State::Claimed => lines.push(format!(
                "{} works on {} ({}): {}",
                item.claimed_by, item.id, item.queue, item.title
            )),
            State::Blocked => lines.push(format!(
                "Blocked: {} of {}: {}",
                item.id,
                item.claimed_by,
                first_line(&item.result)
            )),
            _ => {}
        }
    }
    lines
}

fn status(home: &Home, watch: Option<u64>) -> Result<()> {
    loop {
        let setup = team::current(home)?;
        let board = team::read(home, &setup)?;
        if watch.is_some() {
            super::view::clear_screen();
        }
        show(home, &setup, &board)?;
        let Some(seconds) = watch else {
            return Ok(());
        };
        say!(
            "  {}",
            paint(
                DIM,
                format!("refreshes every {seconds} s · Ctrl+C to leave")
            )
        );
        thread::sleep(std::time::Duration::from_secs(seconds.max(2)));
    }
}

fn show(home: &Home, setup: &Setup, board: &Board) -> Result<()> {
    let now = Utc::now();
    let you = |email: &str| if email == setup.who { " (you)" } else { "" };
    say!("{}  lead {}", paint(BOLD, "Team"), board.leads.join(", "));
    for goal in &board.goals {
        let state = match goal.state {
            GoalState::Active => "open",
            GoalState::Done => "met",
            GoalState::Stopped => "stopped",
        };
        say!("\n{} [{state}] {}", goal.id, first_line(&goal.text));
        if !goal.summary.is_empty() {
            say!("  {}", paint(DIM, first_line(&goal.summary)));
        }
    }
    if !board.members.is_empty() {
        say!("\n{}", paint(BOLD, "People"));
    }
    for (email, member) in &board.members {
        let quiet = if older_than(&member.seen, board.lease_minutes, now) {
            "  quiet"
        } else {
            ""
        };
        let limited = DateTime::parse_from_rfc3339(&member.limited_until)
            .ok()
            .filter(|until| until.with_timezone(&Utc) > now)
            .map(|until| {
                format!(
                    "  out of usage until {}",
                    until.with_timezone(&chrono::Local).format("%H:%M")
                )
            })
            .unwrap_or_default();
        say!(
            "  {email}{}  {}{limited}{quiet}",
            you(email),
            member.queues.join(", ")
        );
    }
    let local = held_here(home, setup)?.0;
    say!("\n{}", paint(BOLD, "Tasks"));
    if board.items.is_empty() {
        say!("  None yet.");
    }
    for item in &board.items {
        let state = match item.state {
            State::Claimed if board.stale(item, now) => "stale",
            state => state.label(),
        };
        let who = if item.claimed_by.is_empty() {
            &item.assignee
        } else {
            &item.claimed_by
        };
        let who = if who == ANYONE {
            "anyone".to_string()
        } else {
            format!("{who}{}", you(who))
        };
        let mut note = String::new();
        let needed: Vec<&str> = item
            .depends_on
            .iter()
            .filter(|id| {
                board
                    .get(id)
                    .is_ok_and(|i| !matches!(i.state, State::Done | State::Cancelled))
            })
            .map(String::as_str)
            .collect();
        if item.state == State::Todo && !needed.is_empty() {
            note = format!("waits for {}", needed.join(","));
        }
        if item.state == State::Blocked {
            note = first_line(&item.result);
        }
        if let Some(held) = local.get(&item.id)
            && item.state == State::Claimed
        {
            let waits: Vec<&str> = held
                .task
                .after
                .iter()
                .filter(|link| link.met.is_none())
                .map(|link| link.name.as_str())
                .collect();
            note = match waits.is_empty() {
                true => format!("in job {}", held.dir.id),
                false => format!("in job {}, waits for {}", held.dir.id, waits.join(",")),
            };
        }
        if item.state == State::Done {
            note = item.commit.clone();
        }
        say!(
            "  {:<5} {:<9} {:<10} {who}  {}  {}",
            item.id,
            state,
            item.queue,
            item.title,
            paint(DIM, note)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEAD: &str = "lead@example.com";
    const ADA: &str = "ada@example.com";
    const BOB: &str = "bob@example.com";

    fn member(queue: &str, now: DateTime<Utc>) -> Member {
        Member {
            queues: vec![queue.into()],
            seen: now.to_rfc3339(),
            ..Default::default()
        }
    }

    /// Ada holds a task of the queue `art`, given to her by name.
    fn board(now: DateTime<Utc>) -> Board {
        let mut board = Board::new(LEAD, "");
        board.members.insert(ADA.into(), member("art", now));
        board.members.insert(BOB.into(), member("art", now));
        let new = NewItem {
            title: "paint".into(),
            queue: "art".into(),
            to: Some(ADA.into()),
            ..Default::default()
        };
        board.assign(LEAD, &[new], now).unwrap();
        board.claim("B1", ADA, now).unwrap();
        board
    }

    #[test]
    fn a_working_member_keeps_the_task() {
        let now = Utc::now();
        assert!(nudge(&mut board(now), LEAD, now).is_empty());
    }

    #[test]
    fn a_task_of_a_quiet_or_limited_member_moves_to_one_who_serves_the_queue() {
        let now = Utc::now();
        let mut quiet = board(now);
        let later = now + Duration::minutes(quiet.lease_minutes + 1);
        quiet.members.insert(BOB.into(), member("art", later));
        assert_eq!(nudge(&mut quiet, LEAD, later).len(), 1);
        assert_eq!(quiet.items[0].assignee, BOB);
        assert_eq!(quiet.items[0].state, State::Todo);

        let mut limited = board(now);
        limited.members.get_mut(ADA).unwrap().limited_until =
            (now + Duration::hours(3)).to_rfc3339();
        assert_eq!(nudge(&mut limited, LEAD, now).len(), 1);
        assert_eq!(limited.items[0].assignee, BOB);
    }

    #[test]
    fn a_task_stays_when_nobody_else_can_take_it() {
        let now = Utc::now();
        let mut alone = board(now);
        alone.members.insert(BOB.into(), member("game", now));
        alone.members.get_mut(ADA).unwrap().limited_until = (now + Duration::hours(3)).to_rfc3339();
        assert!(nudge(&mut alone, LEAD, now).is_empty());
        assert_eq!(alone.items[0].claimed_by, ADA);
    }
}
