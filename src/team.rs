//! The team board across projects and computers. It is the board of [`crate::board`], kept in a
//! repository of its own, so that it serves projects of any kind, Perforce ones too. Each of its tasks
//! names a queue: a project that the members' autopilots work on.
//!
//! Without such a repository the board is a file in the autopilot home. Then it serves one computer: a
//! lead over several linked queues.

use crate::board::{self, Board, Hub, NewItem, State};
use crate::links::{self, Upstream};
use crate::store::{self, Delivery, Home, Met};
use crate::who;
use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// The remote of a git queue that finished work goes to.
pub const REMOTE: &str = "origin";

/// Ends a `team work` that runs, and keeps workers from starting one.
pub const STOP_FILE: &str = "stop";

/// Held by the `team work` that runs.
pub const WORK_LOCK: &str = "work.lock";

/// Who a computer is on a board of its own, when it has no email.
const LOCAL_USER: &str = "me@localhost";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Setup {
    /// The repository of the team's board. Unset: a board of this computer only.
    pub url: Option<String>,
    pub who: String,
    /// The queues that this computer works on for the team.
    pub queues: BTreeMap<String, Joined>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Joined {
    pub path: PathBuf,
    /// Set for a git project: finished work goes to this branch.
    #[serde(default)]
    pub trunk: Option<String>,
}

pub fn folder(home: &Home) -> PathBuf {
    home.root().join("teams")
}

fn setup_file(home: &Home) -> PathBuf {
    folder(home).join("team.json")
}

/// The board of this computer, or the last read copy of the team's.
fn copy_file(home: &Home) -> PathBuf {
    folder(home).join("board.json")
}

pub fn load(home: &Home) -> Result<Option<Setup>> {
    store::read_json(&setup_file(home))
}

pub fn save(home: &Home, setup: &Setup) -> Result<()> {
    store::write_json(&setup_file(home), setup)
}

/// The email this computer goes by on a board.
pub fn identity(folder: &Path) -> String {
    who::find(folder)
        .map(|who| board::normal(&who.email))
        .filter(|email| !email.is_empty())
        .unwrap_or_else(|| LOCAL_USER.to_string())
}

/// The setup of this computer: the joined team, else one of its own over the linked queues.
pub fn current(home: &Home) -> Result<Setup> {
    if let Some(setup) = load(home)?
        && setup.url.is_some()
    {
        return Ok(setup);
    }
    let queues: BTreeMap<String, Joined> = links::all(home)?
        .into_iter()
        .map(|(name, queue)| {
            (
                name,
                Joined {
                    path: queue.path,
                    trunk: None,
                },
            )
        })
        .collect();
    if queues.is_empty() {
        bail!(
            "there is no team here: join one (`autopilot team join <url> --queue name=folder`) or link queues (`autopilot link add <name> <folder>`)"
        );
    }
    let first = queues
        .values()
        .next()
        .map(|q| q.path.clone())
        .unwrap_or_default();
    Ok(Setup {
        url: None,
        who: identity(&first),
        queues,
    })
}

/// Reads the board. A team's board is fetched, and its copy kept for the workers.
pub fn read(home: &Home, setup: &Setup) -> Result<Board> {
    match &setup.url {
        Some(url) => {
            let board = Hub::at(home, url, &setup.who).read()?;
            store::write_json(&copy_file(home), &board)?;
            Ok(board)
        }
        None => {
            let _guard = store::lock(&folder(home).join("board.lock"))?;
            local_board(home, setup)
        }
    }
}

fn local_board(home: &Home, setup: &Setup) -> Result<Board> {
    Ok(store::read_json(&copy_file(home))?.unwrap_or_else(|| Board::new(&setup.who, "")))
}

/// Changes the board. `change` can run more than once, when someone else pushed first.
pub fn change<T>(
    home: &Home,
    setup: &Setup,
    message: &str,
    mut change: impl FnMut(&mut Board) -> Result<T>,
) -> Result<T> {
    match &setup.url {
        Some(url) => {
            let mut after = None;
            let value = Hub::at(home, url, &setup.who).change(message, |board| {
                let value = change(board)?;
                after = Some(board.clone());
                Ok(value)
            })?;
            if let Some(board) = after {
                store::write_json(&copy_file(home), &board)?;
            }
            Ok(value)
        }
        None => {
            let _guard = store::lock(&folder(home).join("board.lock"))?;
            let mut board = local_board(home, setup)?;
            // The one person of this computer is its lead.
            if !board.is_lead(&setup.who) {
                board.leads.push(setup.who.clone());
            }
            let value = change(&mut board)?;
            store::write_json(&copy_file(home), &board)?;
            Ok(value)
        }
    }
}

/// The number of a changelist that a result names, as `CL 123`.
pub fn changelist_of(commit: &str) -> Option<u32> {
    commit.strip_prefix("CL ")?.parse().ok()
}

/// Where an item of the board stands, by the last copy of it. `team work` keeps the copy fresh.
pub fn upstream(home: &Home, id: &str) -> Upstream {
    let Ok(Some(board)) = store::read_json::<Board>(&copy_file(home)) else {
        return Upstream::Waiting;
    };
    let Ok(item) = board.get(id) else {
        return Upstream::Waiting;
    };
    match item.state {
        State::Cancelled => Upstream::Broken(format!("the lead cancelled {id}")),
        State::Done => Upstream::Done(Box::new(met(home, item))),
        _ => Upstream::Waiting,
    }
}

/// The work of a done item, for a task that builds on it.
pub fn met(home: &Home, item: &board::Item) -> Met {
    let changelist = changelist_of(&item.commit);
    let mut result = item.result.clone();
    if changelist.is_none() && !item.commit.is_empty() {
        result = format!("{} (on trunk: {})", result.trim(), item.commit);
    }
    let folder = current(home)
        .ok()
        .and_then(|setup| setup.queues.get(&item.queue).cloned())
        .map(|joined| joined.path.display().to_string())
        .unwrap_or_default();
    Met {
        title: item.title.clone(),
        result,
        changelist,
        delivery: if changelist.is_some() {
            Delivery::Submit
        } else {
            Delivery::Off
        },
        folder,
    }
}

/// The queues of the team that are not on this computer: a request to one goes through the board.
pub fn other_queues(home: &Home) -> Vec<String> {
    let joined = load(home).ok().flatten().filter(|s| s.url.is_some());
    let (Some(setup), Ok(Some(board))) = (joined, store::read_json::<Board>(&copy_file(home)))
    else {
        return Vec::new();
    };
    let here = links::all(home).unwrap_or_default();
    let mut names: Vec<String> = board
        .members
        .values()
        .flat_map(|member| member.queues.iter())
        .filter(|name| !setup.queues.contains_key(*name) && !here.contains_key(*name))
        .cloned()
        .collect();
    names.sort();
    names.dedup();
    names
}

/// Puts a task that a session asked for on the board. Returns its id.
pub fn request(
    home: &Home,
    queue: &str,
    title: &str,
    details: &str,
    acceptance: &str,
) -> Result<String> {
    let setup = load(home)?
        .filter(|setup| setup.url.is_some())
        .with_context(|| format!("there is no queue '{queue}'"))?;
    let new = NewItem {
        title: title.to_string(),
        details: details.to_string(),
        acceptance: acceptance.to_string(),
        queue: queue.to_string(),
        ..Default::default()
    };
    change(home, &setup, "Ask for work", |board| {
        board.request(&setup.who, &new, Utc::now())
    })
}

/// Starts `team work` in the background when a task waits for the board and nothing keeps its copy
/// fresh. Not after `team stop`.
pub fn keep_working(home: &Home) -> Result<()> {
    let stopped = folder(home).join(STOP_FILE).exists();
    if stopped || load(home)?.is_none_or(|setup| setup.url.is_none()) {
        return Ok(());
    }
    if store::try_lock(&folder(home).join(WORK_LOCK))?.is_some() {
        start_worker(&["team", "work"])?;
    }
    Ok(())
}

/// Starts the program in the background for `team work`, from the user's home folder: on Windows a
/// folder that a process works in cannot be removed or renamed.
pub fn start_worker(arguments: &[&str]) -> Result<()> {
    crate::worker::detach::start(&std::env::current_exe()?, arguments, &store::user_home()?)?;
    Ok(())
}

/// Does this computer still hold the item? A board that cannot be read says nothing.
pub fn still_holds(home: &Home, id: &str) -> bool {
    let Ok(setup) = current(home) else {
        return true;
    };
    read(home, &setup)
        .map(|board| board::still_holds(&board, id, &setup.who))
        .unwrap_or(true)
}
