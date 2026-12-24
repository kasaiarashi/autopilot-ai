//! The team board: how one lead's autopilot hands tasks to the autopilots of other developers.
//!
//! autopilot hosts no server. The board is one file, `board.json`, on a branch of the project's own git
//! repository (`autopilot-board`, with no history in common with the code). Everybody who can push to the
//! repository can read and change it, and every change is a push that git refuses when somebody else pushed
//! first. So two people can never both claim one task: the second push fails, reads the board again and
//! takes the next task.
//!
//! The lead assigns tasks. A member's worker claims the tasks that are for them (or for anybody), works on
//! them in a git worktree, puts the result on trunk and marks the task done.
//!
//! Limits: git cannot tell who changed which line, so the lead check below stops mistakes. It does not stop
//! someone who can push to the board branch. Protect that branch if that matters.

use crate::git;
use crate::store::{self, Home};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration as Wait;

pub const BRANCH: &str = "autopilot-board";
const FILE: &str = "board.json";
/// For a task that anybody may take.
pub const ANYONE: &str = "any";
const PUSH_TRIES: u32 = 8;

/// Where a job of a board worker delivers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Link {
    pub remote: String,
    pub trunk: String,
    /// The developer whose claims the job works on. The worker's own environment may name another.
    #[serde(default)]
    pub who: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Todo,
    Claimed,
    Done,
    Blocked,
    Cancelled,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Todo => "todo",
            State::Claimed => "claimed",
            State::Done => "done",
            State::Blocked => "blocked",
            State::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Item {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub details: String,
    #[serde(default)]
    pub acceptance: String,
    #[serde(default)]
    pub verify: Option<String>,
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Runs before the other tasks that are ready.
    #[serde(default)]
    pub priority: bool,
    /// The email of the developer, or `any`.
    pub assignee: String,
    pub created_by: String,
    pub created: String,
    pub state: State,
    #[serde(default)]
    pub claimed_by: String,
    /// The last sign of life of the worker, in UTC. A claim without one for the lease is free again.
    #[serde(default)]
    pub heartbeat: String,
    #[serde(default)]
    pub commit: String,
    #[serde(default)]
    pub result: String,
    /// On a team board: the queue (project) that the task belongs to.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub queue: String,
    /// The goal that the lead added the task for.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub goal: String,
}

/// What a developer's computer says about itself on a team board.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Member {
    /// The queues that this developer's autopilot works on.
    pub queues: Vec<String>,
    /// The last sign of life, in UTC.
    pub seen: String,
    /// The board tasks that run or wait there now.
    pub tasks: Vec<String>,
    /// Set while every agent of the developer is at its usage limit, in UTC.
    pub limited_until: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalState {
    #[default]
    Active,
    Done,
    Stopped,
}

/// A goal that the lead's autopilot splits into tasks by itself.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Goal {
    pub id: String,
    pub text: String,
    pub acceptance: String,
    pub created_by: String,
    pub state: GoalState,
    /// How often the lead has planned it.
    pub rounds: u32,
    /// The tasks that had ended when the lead last planned.
    pub seen: String,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Board {
    pub version: u32,
    /// Who may assign. Emails, in lower case.
    pub leads: Vec<String>,
    /// The branch that finished work goes to.
    pub trunk: String,
    /// Minutes without a heartbeat after which a claim is free again.
    pub lease_minutes: i64,
    #[serde(default)]
    pub items: Vec<Item>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub members: BTreeMap<String, Member>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub goals: Vec<Goal>,
}

/// What the lead gives for a new task.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NewItem {
    pub id: Option<String>,
    pub title: String,
    pub details: String,
    pub acceptance: String,
    pub verify: Option<String>,
    pub depends_on: Vec<String>,
    pub priority: bool,
    /// An email, or `any`. Default: `any`.
    pub to: Option<String>,
    /// The queue, on a team board.
    pub queue: String,
    pub goal: String,
}

pub fn normal(email: &str) -> String {
    email.trim().to_lowercase()
}

impl Board {
    pub fn new(lead: &str, trunk: &str) -> Self {
        Self {
            version: 1,
            leads: vec![normal(lead)],
            trunk: trunk.to_string(),
            lease_minutes: 120,
            items: Vec::new(),
            members: BTreeMap::new(),
            goals: Vec::new(),
        }
    }

    /// Adds a task that a member's session asked for. Any member may.
    pub fn request(&mut self, by: &str, new: &NewItem, at: DateTime<Utc>) -> Result<String> {
        let by = normal(by);
        if !self.is_lead(&by) && !self.members.contains_key(&by) {
            bail!("{by} is not a member of this board");
        }
        // Checked and built as the lead's tasks are, under the member's name.
        let mut as_lead = self.clone();
        as_lead.leads.push(by.clone());
        let id = as_lead
            .assign(&by, std::slice::from_ref(new), at)?
            .remove(0);
        self.items = as_lead.items;
        Ok(id)
    }

    pub fn is_lead(&self, who: &str) -> bool {
        self.leads.contains(&normal(who))
    }

    pub fn get(&self, id: &str) -> Result<&Item> {
        self.items
            .iter()
            .find(|item| item.id.eq_ignore_ascii_case(id))
            .with_context(|| format!("the board has no task '{id}'"))
    }

    fn get_mut(&mut self, id: &str) -> Result<&mut Item> {
        self.items
            .iter_mut()
            .find(|item| item.id.eq_ignore_ascii_case(id))
            .with_context(|| format!("the board has no task '{id}'"))
    }

    fn next_id(&self) -> String {
        let highest = self
            .items
            .iter()
            .filter_map(|item| item.id.strip_prefix('B')?.parse::<u32>().ok())
            .max()
            .unwrap_or(0);
        format!("B{}", highest + 1)
    }

    /// Adds tasks, all or none. Only a lead may.
    pub fn assign(&mut self, by: &str, new: &[NewItem], at: DateTime<Utc>) -> Result<Vec<String>> {
        if !self.is_lead(by) {
            bail!(
                "only the lead can assign tasks ({}); you are {by}",
                self.leads.join(", ")
            );
        }
        let mut added = self.clone();
        let mut ids = Vec::new();
        for task in new {
            if task.title.trim().is_empty() {
                bail!("a task needs a title");
            }
            let id = match &task.id {
                Some(id) => id.trim().to_string(),
                None => added.next_id(),
            };
            let valid = !id.is_empty()
                && id.len() <= 32
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
            if !valid
                || added
                    .items
                    .iter()
                    .any(|item| item.id.eq_ignore_ascii_case(&id))
            {
                bail!("task id '{id}' is taken or not valid");
            }
            let to = task
                .to
                .as_deref()
                .map_or_else(|| ANYONE.to_string(), normal);
            if to != ANYONE && !to.contains('@') {
                bail!("`to` is an email or `any`, not '{to}'");
            }
            for dependency in &task.depends_on {
                if !added
                    .items
                    .iter()
                    .any(|item| item.id.eq_ignore_ascii_case(dependency))
                {
                    bail!("task {id} depends on '{dependency}', which is not on the board");
                }
            }
            added.items.push(Item {
                id: id.clone(),
                title: task.title.trim().to_string(),
                details: task.details.clone(),
                acceptance: task.acceptance.clone(),
                verify: task.verify.clone().filter(|v| !v.trim().is_empty()),
                depends_on: task.depends_on.clone(),
                priority: task.priority,
                assignee: to,
                created_by: normal(by),
                created: at.to_rfc3339(),
                state: State::Todo,
                claimed_by: String::new(),
                heartbeat: String::new(),
                commit: String::new(),
                result: String::new(),
                queue: task.queue.clone(),
                goal: task.goal.clone(),
            });
            ids.push(id);
        }
        *self = added;
        Ok(ids)
    }

    /// Is the claim older than the lease?
    pub fn stale(&self, item: &Item, at: DateTime<Utc>) -> bool {
        item.state == State::Claimed
            && DateTime::parse_from_rfc3339(&item.heartbeat)
                .map(|beat| at - beat.with_timezone(&Utc) > Duration::minutes(self.lease_minutes))
                .unwrap_or(true)
    }

    /// The tasks that `who` may claim now, in the order to take them. Only tasks that a lead assigned:
    /// nobody else can hand out work.
    pub fn open_for(&self, who: &str, at: DateTime<Utc>) -> Vec<&Item> {
        let who = normal(who);
        // A cancelled task is not waited for, as in a local queue.
        let done = |id: &String| {
            self.items.iter().any(|item| {
                item.id.eq_ignore_ascii_case(id)
                    && matches!(item.state, State::Done | State::Cancelled)
            })
        };
        let mut found: Vec<&Item> = self
            .items
            .iter()
            .filter(|item| {
                let free =
                    item.state == State::Todo || (item.assignee == ANYONE && self.stale(item, at));
                free && (item.assignee == ANYONE || item.assignee == who)
                    && (self.is_lead(&item.created_by)
                        || self.members.contains_key(&item.created_by))
                    && item.depends_on.iter().all(done)
            })
            .collect();
        // A stable sort: priority first, the board's order otherwise.
        found.sort_by_key(|item| !item.priority);
        found
    }

    /// Takes a task. It fails when the task is not free for `who`.
    pub fn claim(&mut self, id: &str, who: &str, at: DateTime<Utc>) -> Result<()> {
        if !self
            .open_for(who, at)
            .iter()
            .any(|item| item.id.eq_ignore_ascii_case(id))
        {
            bail!("task {id} is not free for {who}");
        }
        let item = self.get_mut(id)?;
        item.state = State::Claimed;
        item.claimed_by = normal(who);
        item.heartbeat = at.to_rfc3339();
        Ok(())
    }

    /// A sign of life for the tasks `who` holds. Returns whether anything changed.
    pub fn beat(&mut self, who: &str, ids: &[String], at: DateTime<Utc>) -> bool {
        let who = normal(who);
        let mut changed = false;
        for item in &mut self.items {
            if item.state == State::Claimed
                && item.claimed_by == who
                && ids.iter().any(|id| id.eq_ignore_ascii_case(&item.id))
            {
                item.heartbeat = at.to_rfc3339();
                changed = true;
            }
        }
        changed
    }

    /// The holder says how the task ended. Returns whether anything changed.
    pub fn finish(
        &mut self,
        id: &str,
        who: &str,
        state: State,
        commit: &str,
        result: &str,
    ) -> Result<bool> {
        let who = normal(who);
        let item = self.get_mut(id)?;
        if item.claimed_by != who {
            bail!("task {id} is held by '{}', not by {who}", item.claimed_by);
        }
        if item.state == state && item.commit == commit && item.result == result {
            return Ok(false);
        }
        if !matches!(item.state, State::Claimed | State::Blocked) {
            bail!("task {id} is {}", item.state.label());
        }
        item.state = state;
        item.commit = commit.to_string();
        item.result = result.to_string();
        Ok(true)
    }

    /// The lead frees a task, for anybody or for `to`.
    pub fn release(&mut self, by: &str, id: &str, to: Option<&str>) -> Result<()> {
        if !self.is_lead(by) {
            bail!("only the lead can release or reassign a task");
        }
        let assignee = to.map(|to| {
            if to == ANYONE {
                to.to_string()
            } else {
                normal(to)
            }
        });
        if assignee
            .as_deref()
            .is_some_and(|a| a != ANYONE && !a.contains('@'))
        {
            bail!("`--to` is an email or `any`");
        }
        let item = self.get_mut(id)?;
        if item.state == State::Done {
            bail!("task {id} is done");
        }
        item.state = State::Todo;
        item.claimed_by.clear();
        item.heartbeat.clear();
        item.result.clear();
        if let Some(assignee) = assignee {
            item.assignee = assignee;
        }
        Ok(())
    }

    pub fn cancel(&mut self, by: &str, id: &str) -> Result<()> {
        if !self.is_lead(by) {
            bail!("only the lead can cancel a task");
        }
        let item = self.get_mut(id)?;
        if item.state == State::Done {
            bail!("task {id} is done");
        }
        item.state = State::Cancelled;
        Ok(())
    }

    pub fn add_lead(&mut self, by: &str, email: &str) -> Result<()> {
        if !self.is_lead(by) {
            bail!("only a lead can add a lead");
        }
        let email = normal(email);
        if !email.contains('@') {
            bail!("a lead is an email");
        }
        if !self.leads.contains(&email) {
            self.leads.push(email);
        }
        Ok(())
    }
}

/// A local clone of the board branch. A lock keeps two autopilot programs on this computer from using
/// it together.
pub struct Hub {
    folder: PathBuf,
    remote: String,
    who: String,
}

impl Hub {
    /// The clone of this repository's board. `repo` is any folder of the project's repository.
    pub fn open(home: &Home, repo: &Path, remote: &str, who: &str) -> Result<Self> {
        let url = git::run(repo, &["remote", "get-url", remote])
            .with_context(|| format!("the repository has no remote '{remote}'"))?;
        Ok(Self::at(home, &url, who))
    }

    /// The clone of the board of the repository at `url`.
    pub fn at(home: &Home, url: &str, who: &str) -> Self {
        Self {
            folder: home.root().join("boards").join(digest(url)),
            remote: url.to_string(),
            who: who.to_string(),
        }
    }

    fn lock(&self) -> Result<store::Lock> {
        std::fs::create_dir_all(self.folder.parent().unwrap_or(&self.folder))?;
        store::lock(&self.folder.with_extension("lock"))
    }

    /// Creates the board branch on the remote. Fails when it exists.
    pub fn create(&self, board: &Board) -> Result<()> {
        let _guard = self.lock()?;
        let dir = self.folder.with_extension("new");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)?;
        let result = (|| -> Result<()> {
            git::run(&dir, &["init", "-q"])?;
            self.identify(&dir)?;
            write_board(&dir, board)?;
            git::run(&dir, &["add", FILE])?;
            git::run(&dir, &["commit", "-q", "-m", "Start the autopilot board"])?;
            // Without --force, git refuses when the branch exists.
            git::run(
                &dir,
                &[
                    "push",
                    "-q",
                    &self.remote,
                    &format!("HEAD:refs/heads/{BRANCH}"),
                ],
            )
            .context("the board branch could not be created (does it exist already?)")?;
            Ok(())
        })();
        let _ = std::fs::remove_dir_all(&dir);
        result
    }

    fn identify(&self, dir: &Path) -> Result<()> {
        git::run(dir, &["config", "user.name", &self.who])?;
        git::run(dir, &["config", "user.email", &self.who])?;
        git::run(dir, &["config", "core.autocrlf", "false"])?;
        git::run(dir, &["config", "commit.gpgsign", "false"])?;
        Ok(())
    }

    /// Makes the clone equal to the remote branch.
    fn sync(&self) -> Result<()> {
        if !self.folder.join(".git").exists() {
            let _ = std::fs::remove_dir_all(&self.folder);
            let parent = self.folder.parent().unwrap_or(&self.folder);
            let name = self
                .folder
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let cloned = git::run(
                parent,
                &[
                    "clone",
                    "-q",
                    "--branch",
                    BRANCH,
                    "--single-branch",
                    "--no-tags",
                    &self.remote,
                    &name,
                ],
            );
            if let Err(error) = cloned {
                let _ = std::fs::remove_dir_all(&self.folder);
                return Err(error)
                    .context("there is no board yet (the lead runs `autopilot board init`)");
            }
            return self.identify(&self.folder);
        }
        git::run(&self.folder, &["fetch", "-q", "origin", BRANCH])?;
        git::run(&self.folder, &["reset", "-q", "--hard", "FETCH_HEAD"])?;
        Ok(())
    }

    pub fn read(&self) -> Result<Board> {
        let _guard = self.lock()?;
        self.sync()?;
        read_board(&self.folder)
    }

    /// Changes the board and pushes it. If somebody pushed first, the board is read again and `change`
    /// runs again on it. An error from `change` ends it with nothing pushed. A change that changes nothing
    /// pushes nothing.
    pub fn change<T>(
        &self,
        message: &str,
        mut change: impl FnMut(&mut Board) -> Result<T>,
    ) -> Result<T> {
        let _guard = self.lock()?;
        let mut last = String::new();
        for attempt in 0..PUSH_TRIES {
            self.sync()?;
            let mut board = read_board(&self.folder)?;
            let before = serde_json::to_string(&board)?;
            let value = change(&mut board)?;
            if serde_json::to_string(&board)? == before {
                return Ok(value);
            }
            write_board(&self.folder, &board)?;
            git::run(&self.folder, &["add", FILE])?;
            git::run(&self.folder, &["commit", "-q", "-m", message])?;
            let target = format!("HEAD:refs/heads/{BRANCH}");
            match git::output(&self.folder, &["push", "-q", "origin", &target])? {
                (true, _) => return Ok(value),
                (false, text) => last = text,
            }
            thread::sleep(Wait::from_millis(200 * u64::from(attempt + 1)));
        }
        bail!("the board could not be pushed after {PUSH_TRIES} tries: {last}")
    }
}

fn digest(text: &str) -> String {
    let hash = Sha256::digest(text.as_bytes());
    hash.iter()
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn read_board(folder: &Path) -> Result<Board> {
    let text = std::fs::read_to_string(folder.join(FILE)).context("the board file is missing")?;
    serde_json::from_str(&text).context("the board file is not valid")
}

fn write_board(folder: &Path, board: &Board) -> Result<()> {
    let mut text = serde_json::to_string_pretty(board)?;
    text.push('\n');
    std::fs::write(folder.join(FILE), text)?;
    Ok(())
}

/// Does `who` still hold this task? A task that is not on the board, such as a local fix, is theirs.
pub fn still_holds(board: &Board, id: &str, who: &str) -> bool {
    board.get(id).map_or(true, |item| {
        item.claimed_by == normal(who) && matches!(item.state, State::Claimed | State::Blocked)
    })
}

/// Brings the worktree up to date with trunk: fetch, then rebase. A rebase that conflicts is undone and a
/// merge is made instead, which stays open with its conflicts for an agent to resolve. `Ok(Ok(true))`: the
/// folder changed. `Ok(Err(text))`: the agent has something to resolve.
pub fn integrate(folder: &Path, link: &Link) -> Result<std::result::Result<bool, String>> {
    git::run(folder, &["fetch", "-q", &link.remote, &link.trunk])
        .with_context(|| format!("cannot fetch {} from {}", link.trunk, link.remote))?;
    if git::succeeds(
        folder,
        &["merge-base", "--is-ancestor", "FETCH_HEAD", "HEAD"],
    ) {
        return Ok(Ok(false));
    }
    let (rebased, _) = git::output(folder, &["rebase", "FETCH_HEAD"])?;
    if rebased {
        return Ok(Ok(true));
    }
    let _ = git::output(folder, &["rebase", "--abort"]);
    let message = format!("Merge {} into the task", link.trunk);
    let (merged, text) = git::output(
        folder,
        &["merge", "--no-edit", "-m", &message, "FETCH_HEAD"],
    )?;
    if merged {
        return Ok(Ok(true));
    }
    let files = git::run(folder, &["diff", "--name-only", "--diff-filter=U"]).unwrap_or_default();
    Ok(Err(format!(
        "Trunk ({}) changed the same files. The merge is open in this folder; resolve the conflicts in:\n{files}\nRemove every conflict marker and keep what both sides meant. Do not commit: autopilot does.\n{text}",
        link.trunk
    )))
}

/// What a push to trunk came to.
pub enum Pushed {
    Sha(String),
    /// Somebody pushed first: integrate again.
    Raced,
    /// The remote refused for another reason.
    Refused(String),
}

pub fn push(folder: &Path, link: &Link) -> Result<Pushed> {
    let target = format!("HEAD:refs/heads/{}", link.trunk);
    let (ok, text) = git::output(folder, &["push", "-q", &link.remote, &target])?;
    if ok {
        return Ok(Pushed::Sha(git::run(folder, &["rev-parse", "HEAD"])?));
    }
    let lower = text.to_lowercase();
    // Two pushes at the same moment: the second one finds the ref locked or moved.
    let raced = [
        "non-fast-forward",
        "fetch first",
        "cannot lock ref",
        "incorrect old value",
        "failed to lock",
    ];
    if raced.iter().any(|sign| lower.contains(sign)) {
        Ok(Pushed::Raced)
    } else {
        Ok(Pushed::Refused(text))
    }
}

/// Before a session: puts a clean worktree on the newest trunk. A failure changes nothing.
pub fn refresh(folder: &Path, link: &Link) -> Result<()> {
    if git::is_dirty(folder)?
        || git::succeeds(folder, &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"])
    {
        return Ok(());
    }
    git::run(folder, &["fetch", "-q", &link.remote, &link.trunk])?;
    if git::succeeds(
        folder,
        &["merge-base", "--is-ancestor", "FETCH_HEAD", "HEAD"],
    ) {
        return Ok(());
    }
    if !git::succeeds(folder, &["rebase", "FETCH_HEAD"]) {
        let _ = git::output(folder, &["rebase", "--abort"]);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(title: &str, to: &str) -> NewItem {
        NewItem {
            title: title.into(),
            to: Some(to.into()),
            ..Default::default()
        }
    }

    fn board() -> Board {
        Board::new("Lead@Example.com", "main")
    }

    const LEAD: &str = "lead@example.com";

    #[test]
    fn only_a_lead_assigns() {
        let mut board = board();
        let at = Utc::now();
        assert!(
            board
                .assign("ada@example.com", &[new("x", "any")], at)
                .is_err()
        );
        assert_eq!(board.assign(LEAD, &[new("x", "any")], at).unwrap(), ["B1"]);
        assert!(board.assign(LEAD, &[new("", "any")], at).is_err());
        assert!(board.assign(LEAD, &[new("y", "nobody")], at).is_err());
        // All or none.
        assert!(
            board
                .assign(LEAD, &[new("ok", "any"), new("", "any")], at)
                .is_err()
        );
        assert_eq!(board.items.len(), 1);
    }

    #[test]
    fn a_task_goes_to_its_person_or_to_anyone() {
        let mut board = board();
        let at = Utc::now();
        board
            .assign(
                LEAD,
                &[new("mine", "ada@example.com"), new("pool", "any")],
                at,
            )
            .unwrap();
        let ids = |who: &str, board: &Board| -> Vec<String> {
            board
                .open_for(who, at)
                .iter()
                .map(|i| i.id.clone())
                .collect()
        };
        assert_eq!(ids("ada@example.com", &board), ["B1", "B2"]);
        assert_eq!(ids("bob@example.com", &board), ["B2"]);
        board.claim("B2", "bob@example.com", at).unwrap();
        assert!(board.claim("B2", "ada@example.com", at).is_err());
        assert_eq!(ids("ada@example.com", &board), ["B1"]);
    }

    #[test]
    fn a_task_waits_for_its_dependencies_and_priority_goes_first() {
        let mut board = board();
        let at = Utc::now();
        board.assign(LEAD, &[new("a", "any")], at).unwrap();
        let mut second = new("b", "any");
        second.depends_on = vec!["B1".into()];
        let mut urgent = new("c", "any");
        urgent.priority = true;
        board.assign(LEAD, &[second, urgent], at).unwrap();
        let ready = |board: &Board| -> Vec<String> {
            board
                .open_for("x@example.com", at)
                .iter()
                .map(|i| i.id.clone())
                .collect()
        };
        assert_eq!(ready(&board), ["B3", "B1"]);
        board.claim("B1", "x@example.com", at).unwrap();
        board
            .finish("B1", "x@example.com", State::Done, "abc", "ok")
            .unwrap();
        assert_eq!(ready(&board), ["B3", "B2"]);
        let mut unknown = new("d", "any");
        unknown.depends_on = vec!["B9".into()];
        assert!(board.assign(LEAD, &[unknown], at).is_err());
    }

    #[test]
    fn a_dead_claim_of_a_pool_task_is_free_again_but_a_personal_one_is_not() {
        let mut board = board();
        let at = Utc::now();
        board
            .assign(
                LEAD,
                &[new("pool", "any"), new("mine", "ada@example.com")],
                at,
            )
            .unwrap();
        board.claim("B1", "bob@example.com", at).unwrap();
        board.claim("B2", "ada@example.com", at).unwrap();
        let later = at + Duration::minutes(board.lease_minutes + 1);
        assert!(board.stale(board.get("B1").unwrap(), later));
        let free: Vec<_> = board
            .open_for("cy@example.com", later)
            .iter()
            .map(|i| i.id.clone())
            .collect();
        assert_eq!(free, ["B1"]);
        // Ada may take the pool task, but her own claimed task stays hers.
        let ada: Vec<_> = board
            .open_for("ada@example.com", later)
            .iter()
            .map(|i| i.id.clone())
            .collect();
        assert_eq!(ada, ["B1"]);
        // A sign of life keeps the claim.
        assert!(board.beat("bob@example.com", &["B1".into()], later));
        assert!(board.open_for("cy@example.com", later).is_empty());
    }

    #[test]
    fn only_the_holder_finishes_and_only_a_lead_releases() {
        let mut board = board();
        let at = Utc::now();
        board.assign(LEAD, &[new("a", "any")], at).unwrap();
        board.claim("B1", "ada@example.com", at).unwrap();
        assert!(
            board
                .finish("B1", "bob@example.com", State::Done, "", "")
                .is_err()
        );
        assert!(board.release("ada@example.com", "B1", None).is_err());
        board.release(LEAD, "B1", Some("Bob@Example.com")).unwrap();
        assert_eq!(board.get("B1").unwrap().assignee, "bob@example.com");
        assert!(board.open_for("ada@example.com", at).is_empty());
        board.claim("B1", "bob@example.com", at).unwrap();
        assert!(
            board
                .finish("B1", "bob@example.com", State::Done, "abc", "ok")
                .unwrap()
        );
        assert!(
            !board
                .finish("B1", "bob@example.com", State::Done, "abc", "ok")
                .unwrap()
        );
        assert!(board.cancel(LEAD, "B1").is_err());
    }

    #[test]
    fn work_that_nobody_with_authority_assigned_is_ignored() {
        let mut board = board();
        let at = Utc::now();
        board.assign(LEAD, &[new("a", "any")], at).unwrap();
        board.items[0].created_by = "mallory@example.com".into();
        assert!(board.open_for("ada@example.com", at).is_empty());
    }

    fn git_in(folder: &Path, arguments: &[&str]) -> String {
        git::run(folder, arguments).unwrap()
    }

    fn clone_of(remote: &Path, root: &Path, name: &str) -> PathBuf {
        let folder = root.join(name);
        git_in(root, &["clone", "-q", remote.to_str().unwrap(), name]);
        for (key, value) in [
            ("user.name", name),
            ("user.email", "a@example.com"),
            ("commit.gpgsign", "false"),
        ] {
            git_in(&folder, &["config", key, value]);
        }
        folder
    }

    fn commit_file(folder: &Path, file: &str, text: &str) {
        std::fs::write(folder.join(file), text).unwrap();
        git_in(folder, &["add", "-A"]);
        git_in(folder, &["commit", "-q", "-m", file]);
    }

    #[test]
    fn work_is_put_on_trunk_after_trunk_moved_and_a_conflict_is_left_for_the_agent() {
        let root = tempfile::tempdir().unwrap();
        let remote = root.path().join("remote.git");
        git_in(
            root.path(),
            &[
                "init",
                "-q",
                "--bare",
                "-b",
                "main",
                remote.to_str().unwrap(),
            ],
        );
        let first = clone_of(&remote, root.path(), "first");
        git_in(&first, &["checkout", "-q", "-b", "main"]);
        commit_file(
            &first,
            "shared.txt",
            "start
",
        );
        git_in(&first, &["push", "-q", "origin", "main"]);
        let second = clone_of(&remote, root.path(), "second");
        let link = Link {
            remote: "origin".into(),
            trunk: "main".into(),
            who: String::new(),
        };

        // Trunk moves; a separate file rebases cleanly and pushes.
        commit_file(
            &first, "a.txt", "a
",
        );
        git_in(&first, &["push", "-q", "origin", "main"]);
        commit_file(
            &second, "b.txt", "b
",
        );
        assert!(matches!(push(&second, &link).unwrap(), Pushed::Raced));
        assert_eq!(integrate(&second, &link).unwrap(), Ok(true));
        assert!(matches!(push(&second, &link).unwrap(), Pushed::Sha(_)));
        assert_eq!(integrate(&second, &link).unwrap(), Ok(false));

        // The same file changes on both sides: the merge stays open, naming the file.
        commit_file(
            &first,
            "shared.txt",
            "from first
",
        );
        git_in(&first, &["pull", "-q", "--rebase", "origin", "main"]);
        git_in(&first, &["push", "-q", "origin", "main"]);
        commit_file(
            &second,
            "shared.txt",
            "from second
",
        );
        let Err(text) = integrate(&second, &link).unwrap() else {
            panic!("a conflict must be reported");
        };
        assert!(text.contains("shared.txt"), "{text}");
        assert!(git::succeeds(
            &second,
            &["rev-parse", "--verify", "--quiet", "MERGE_HEAD"]
        ));
        // The agent resolves; autopilot's commit finishes the merge, and then the push works.
        std::fs::write(
            second.join("shared.txt"),
            "both
",
        )
        .unwrap();
        assert!(git::commit_all(&second, "T: resolved").unwrap());
        assert!(matches!(push(&second, &link).unwrap(), Pushed::Sha(_)));
        assert_eq!(
            std::fs::read_to_string(first.join("shared.txt"))
                .map(|t| t.trim().to_string())
                .unwrap(),
            "from first"
        );
        git_in(&first, &["pull", "-q", "origin", "main"]);
        assert_eq!(
            std::fs::read_to_string(first.join("shared.txt"))
                .unwrap()
                .trim(),
            "both"
        );
    }

    #[test]
    fn a_cancelled_task_blocks_nothing_and_a_lost_claim_is_seen() {
        let mut board = board();
        let at = Utc::now();
        let mut second = new("second", "any");
        second.depends_on = vec!["B1".into()];
        board
            .assign(LEAD, &[new("first", "any"), second], at)
            .unwrap();
        board.cancel(LEAD, "B1").unwrap();
        let free: Vec<&str> = board
            .open_for(LEAD, at)
            .iter()
            .map(|i| i.id.as_str())
            .collect();
        assert_eq!(free, ["B2"]);
        board.claim("B2", LEAD, at).unwrap();
        assert!(still_holds(&board, "B2", "Lead@example.com"));
        assert!(
            still_holds(&board, "T9", LEAD),
            "a local fix is nobody else's"
        );
        board.release(LEAD, "B2", None).unwrap();
        assert!(!still_holds(&board, "B2", LEAD));
    }
}
