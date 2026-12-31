//! The task queue (`tasks.json`). Every change takes a file lock, so the worker, the sessions and the user
//! can change the queue at the same time.

use super::{Delivery, lock, now, read_json, write_json};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// A session that turns a vague area into concrete tasks.
    Plan,
    #[default]
    Work,
    /// A shell command that the worker runs itself, without an agent.
    Command,
    /// The orchestrator looks at a finished task and steers the work that follows.
    Check,
    /// A session decides what the blocked tasks need, so that the job does not wait for the user.
    Decide,
    /// The team's lead splits a goal into tasks of the team board.
    Lead,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Open,
    Active,
    /// A session said that the task is done. The worker has not checked that yet.
    Reported,
    /// Checked, and waiting to be delivered, for example because the server is down.
    Delivering,
    Done,
    Blocked,
    /// Closed without work. It does not count as done.
    Cancelled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: String,
    pub title: String,
    pub kind: Kind,
    pub status: Status,
    /// A user's order. It runs before the other open tasks.
    #[serde(default)]
    pub priority: bool,
    #[serde(default)]
    pub details: String,
    #[serde(default)]
    pub acceptance: String,
    /// A shell command that must exit with 0 before the task counts as done.
    #[serde(default)]
    pub verify: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    #[serde(default)]
    pub attempts: u32,
    /// The agent and model for this task, over those of the job.
    #[serde(default)]
    pub agent: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    /// Tasks of one lane run one after another in one folder. Lanes run at the same time. Empty is the main lane.
    #[serde(default)]
    pub lane: String,
    /// Tasks that must be done (and, from another lane, merged) first.
    #[serde(default)]
    pub depends_on: Vec<String>,
    /// Tasks whose delivery this one waits for, because it needs a file of theirs. Unlike `depends_on`,
    /// the lane goes on with other tasks meanwhile.
    #[serde(default)]
    pub waits_for: Vec<String>,
    /// The orchestrator has still to check this task.
    #[serde(default)]
    pub needs_check: bool,
    /// The agent of the last session on this task.
    #[serde(default)]
    pub ran_by: String,
    /// The Perforce changelist that the session reported.
    #[serde(default)]
    pub changelist: Option<u32>,
    /// Its files were written while Perforce could not be asked, and are in no changelist yet. Tasks
    /// that depend on it need not wait for that.
    #[serde(default)]
    pub offline: bool,
    /// The number of the last session on this task. 0 before the first.
    #[serde(default)]
    pub session: u32,
    /// Time that sessions spent on this task.
    #[serde(default)]
    pub seconds: u64,
    /// Why the task moved to another agent.
    #[serde(default)]
    pub handoff: String,
    /// What the session reported, or why the task is blocked.
    #[serde(default)]
    pub result: String,
    #[serde(default)]
    pub last_failure: String,
    pub updated: String,
    /// Tasks of other queues that must be done first. Kept apart from `depends_on`: they are not in this
    /// list, so their order says nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub after: Vec<Link>,
    /// The task that this one was added to fix, after its check. What waits for that task waits for this
    /// one too.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub follows: String,
    /// How often a session of this task asked another queue for work.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub requests: u32,
    /// The projects that asked for this task, the first first. A request never goes back to one of them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub chain: Vec<String>,
    /// The item of the team board that this task is.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub team: String,
}

fn is_zero(number: &u32) -> bool {
    *number == 0
}

/// A task of another queue that a task waits for.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Link {
    /// How it was named, such as `art:T3`.
    pub name: String,
    /// The job that holds it. Empty for an item of the team board.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub job: String,
    pub task: String,
    /// What the other task came to, once it is done.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub met: Option<Met>,
}

/// The work of another queue that a task builds on. Copied onto the task, so that it outlives the other
/// job.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Met {
    pub title: String,
    pub result: String,
    pub changelist: Option<u32>,
    pub delivery: Delivery,
    /// The project folder of the other queue. Empty when it is on another computer.
    pub folder: String,
}

/// Where a new task goes in the list of the queue. The worker takes tasks in the order of the list, except
/// that a priority task goes first.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Place {
    /// At the end. A priority task goes to the front, as an order does.
    Usual,
    /// Right before this task.
    Before(String),
    /// Right behind the last of these tasks in the list.
    After(Vec<String>),
}

/// What `move_task` did besides the move.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moved {
    /// The task was a priority task. Where it stands now decides when it runs.
    pub was_priority: bool,
}

/// The fields a caller gives for a new task.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NewTask {
    pub id: Option<String>,
    pub title: String,
    pub kind: Kind,
    pub priority: bool,
    pub details: String,
    pub acceptance: String,
    pub verify: Option<String>,
    pub command: Option<String>,
    pub agent: Option<String>,
    pub model: Option<String>,
    pub lane: String,
    pub depends_on: Vec<String>,
    /// Tasks of other queues, as `queue:task`. Whoever adds the task resolves them into `links`.
    pub after: Vec<String>,
    #[serde(skip)]
    pub links: Vec<Link>,
    #[serde(skip)]
    pub follows: String,
    #[serde(skip)]
    pub chain: Vec<String>,
    #[serde(skip)]
    pub team: String,
}

#[derive(Default, Serialize, Deserialize)]
struct TaskFile {
    tasks: Vec<Task>,
}

pub struct Queue {
    path: PathBuf,
}

impl Queue {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn tasks(&self) -> Result<Vec<Task>> {
        Ok(read_json::<TaskFile>(&self.path)?.unwrap_or_default().tasks)
    }

    pub fn get(&self, id: &str) -> Result<Task> {
        self.tasks()?
            .into_iter()
            .find(|task| task.id.eq_ignore_ascii_case(id))
            .with_context(|| format!("task '{id}' not found"))
    }

    /// Marks a task active and returns it.
    pub fn claim(&self, id: &str) -> Result<Task> {
        self.update(id, |task| {
            task.status = Status::Active;
            Ok(task.clone())
        })
    }

    /// Adds tasks in one change: either all are added or none. A user's orders go to the front.
    pub fn add_all(&self, new: Vec<NewTask>) -> Result<Vec<Task>> {
        self.mutate(|tasks| {
            let mut added = Vec::new();
            for item in new {
                let task = build(tasks, item)?;
                added.push(task.clone());
                if task.priority {
                    tasks.insert(0, task);
                } else {
                    tasks.push(task);
                }
            }
            check_lane_order(tasks)?;
            Ok(added)
        })
    }

    /// Adds a task at a place of the list. A task with a place is not a priority task: where it stands
    /// decides when it runs. Nothing is added when a dependency would stand behind the task.
    pub fn add_placed(&self, new: NewTask, place: Place) -> Result<Task> {
        if place != Place::Usual && new.priority {
            bail!(
                "a priority task runs before all other open tasks: it takes no place in the queue"
            );
        }
        self.mutate(|tasks| {
            let task = build(tasks, new)?;
            let at = match &place {
                Place::Usual if task.priority => 0,
                Place::Usual => tasks.len(),
                Place::Before(id) => position(tasks, id)?,
                Place::After(ids) => {
                    let mut last = 0;
                    for id in ids {
                        last = last.max(position(tasks, id)?);
                    }
                    last + 1
                }
            };
            tasks.insert(at, task.clone());
            check_ahead(tasks, &task.id)?;
            check_lane_order(tasks)?;
            Ok(task)
        })
    }

    /// Moves an open task to stand right before or behind another task. A task that runs, or that waits
    /// to be checked or delivered, stays where it is. With `drop_dependency` the task forgets what it
    /// waited for, so that it may stand in front of it.
    pub fn move_task(&self, id: &str, to: Place, drop_dependency: bool) -> Result<Moved> {
        self.mutate(|tasks| move_in(tasks, id, &to, drop_dependency))
    }

    /// Moves several open tasks in one change, all or none. They stand together in the order given.
    pub fn move_tasks(
        &self,
        ids: &[String],
        to: Place,
        drop_dependency: bool,
    ) -> Result<Vec<Moved>> {
        self.mutate(|tasks| {
            let mut moved = Vec::new();
            let mut previous: Option<String> = None;
            for id in ids {
                let place = match (&to, &previous) {
                    (Place::After(_), Some(last)) => Place::After(vec![last.clone()]),
                    _ => to.clone(),
                };
                moved.push(move_in(tasks, id, &place, drop_dependency)?);
                previous = Some(id.trim().to_string());
            }
            Ok(moved)
        })
    }

    /// Sets what a task waits for. Nothing changes when a dependency does not exist or would stand
    /// behind the task.
    pub fn set_dependencies(&self, id: &str, depends_on: Vec<String>) -> Result<()> {
        self.mutate(|tasks| {
            let at = position(tasks, id)?;
            let mut names = Vec::new();
            for other in &depends_on {
                let found = position(tasks, other)?;
                if found == at {
                    bail!("a task cannot wait for itself");
                }
                names.push(tasks[found].id.clone());
            }
            let me = tasks[at].id.clone();
            tasks[at].depends_on = names;
            tasks[at].updated = now();
            check_ahead(tasks, &me)?;
            check_lane_order(tasks)
        })
    }

    /// Closes a task that waits (or is blocked) without counting it as done work.
    pub fn cancel(&self, id: &str, reason: &str) -> Result<()> {
        self.update(id, |task| {
            match task.status {
                Status::Open | Status::Blocked => {}
                Status::Active | Status::Reported | Status::Delivering => bail!(
                    "task '{}' is running or waits to be checked or delivered: it cannot be cancelled now",
                    task.id
                ),
                Status::Done | Status::Cancelled => {
                    bail!("task '{}' is already finished", task.id)
                }
            }
            task.status = Status::Cancelled;
            task.result = reason.to_string();
            Ok(())
        })
    }

    /// Changes the id (and optionally the title) of a task that is not running, reported or
    /// delivering, and updates every reference to it inside this queue. Returns `(old_id, new_id)`.
    pub fn rename(&self, id: &str, new_id: &str, title: Option<&str>) -> Result<(String, String)> {
        let new_id = validate_id(new_id)?;
        let title = match title {
            Some(title) => {
                let title = title.trim().to_string();
                if title.is_empty() {
                    bail!("the title is empty");
                }
                Some(title)
            }
            None => None,
        };
        self.mutate(|tasks| {
            let at = position(tasks, id)?;
            match tasks[at].status {
                Status::Open | Status::Blocked | Status::Done | Status::Cancelled => {}
                Status::Active | Status::Reported | Status::Delivering => bail!(
                    "task '{}' is running or waits to be checked or delivered: it cannot be renamed now",
                    tasks[at].id
                ),
            }
            if tasks
                .iter()
                .enumerate()
                .any(|(i, t)| i != at && t.id.eq_ignore_ascii_case(&new_id))
            {
                bail!("task '{new_id}' exists already");
            }
            let old_id = tasks[at].id.clone();
            tasks[at].id = new_id.clone();
            if let Some(title) = title {
                tasks[at].title = title;
            }
            tasks[at].updated = now();
            for task in tasks.iter_mut() {
                for needed in &mut task.depends_on {
                    if needed.eq_ignore_ascii_case(&old_id) {
                        *needed = new_id.clone();
                    }
                }
                for waited in &mut task.waits_for {
                    if waited.eq_ignore_ascii_case(&old_id) {
                        *waited = new_id.clone();
                    }
                }
                if task.follows.eq_ignore_ascii_case(&old_id) {
                    task.follows = new_id.clone();
                }
            }
            Ok((old_id, new_id))
        })
    }

    /// Updates links in this queue that point to a renamed task of another job.
    pub fn rename_links(&self, job: &str, old_id: &str, new_id: &str) -> Result<usize> {
        self.mutate(|tasks| {
            let mut changed = 0;
            for task in tasks.iter_mut() {
                let mut touched = false;
                for link in &mut task.after {
                    if link.job == job && link.task.eq_ignore_ascii_case(old_id) {
                        link.task = new_id.to_string();
                        if let Some((prefix, _)) = link.name.rsplit_once(':') {
                            link.name = format!("{prefix}:{new_id}");
                        }
                        touched = true;
                        changed += 1;
                    }
                }
                if touched {
                    task.updated = now();
                }
            }
            Ok(changed)
        })
    }

    /// Adds tasks that have a history already, at the end, in one change: all or none. With `dry_run`
    /// only the checks run.
    pub fn import(&self, new: Vec<(NewTask, Status, String)>, dry_run: bool) -> Result<()> {
        let add = |tasks: &mut Vec<Task>| {
            for (item, status, result) in new {
                let mut task = build(tasks, item)?;
                task.status = status;
                task.result = result;
                tasks.push(task);
            }
            check_lane_order(tasks)
        };
        if dry_run {
            let mut tasks = self.tasks()?;
            return add(&mut tasks);
        }
        self.mutate(add)
    }

    pub fn add(&self, new: NewTask) -> Result<Task> {
        Ok(self.add_all(vec![new])?.remove(0))
    }

    pub fn update<T>(&self, id: &str, change: impl FnOnce(&mut Task) -> Result<T>) -> Result<T> {
        self.mutate(|tasks| {
            let task = tasks
                .iter_mut()
                .find(|task| task.id.eq_ignore_ascii_case(id))
                .with_context(|| format!("task '{id}' not found"))?;
            let value = change(task)?;
            task.updated = now();
            Ok(value)
        })
    }

    /// Ends a task as done or blocked.
    pub fn finish(&self, id: &str, status: Status, result: &str) -> Result<()> {
        self.update(id, |task| end(task, status, result))
    }

    /// Ends a task with the changelist that holds its work. Nothing changes when the report is refused.
    pub fn report(
        &self,
        id: &str,
        status: Status,
        result: &str,
        changelist: Option<u32>,
    ) -> Result<()> {
        self.update(id, |task| {
            end(task, status, result)?;
            task.changelist = changelist;
            Ok(())
        })
    }

    /// Puts the orchestrator's check right behind a task and notes that it is asked for, in one change.
    /// With no check, only the wish for one is dropped.
    pub fn add_check(&self, checked: &str, check: Option<NewTask>) -> Result<()> {
        self.mutate(|tasks| {
            let at = position(tasks, checked)?;
            if !tasks[at].needs_check {
                return Ok(());
            }
            tasks[at].needs_check = false;
            tasks[at].updated = now();
            if let Some(check) = check {
                let mut task = build(tasks, check)?;
                task.follows = tasks[at].id.clone();
                tasks.insert(at + 1, task);
                check_lane_order(tasks)?;
            }
            Ok(())
        })
    }

    /// Opens a finished task again, with its attempt count reset.
    pub fn reopen(&self, id: &str, note: &str) -> Result<()> {
        self.update(id, |task| {
            task.status = Status::Open;
            task.changelist = None;
            task.offline = false;
            task.waits_for.clear();
            task.attempts = 0;
            task.result.clear();
            if !note.is_empty() {
                task.last_failure = note.to_string();
            }
            Ok(())
        })
    }

    fn mutate<T>(&self, change: impl FnOnce(&mut Vec<Task>) -> Result<T>) -> Result<T> {
        let _guard = lock(&self.path.with_extension("lock"))?;
        let mut file = read_json::<TaskFile>(&self.path)?.unwrap_or_default();
        let value = change(&mut file.tasks)?;
        write_json(&self.path, &file)?;
        Ok(value)
    }
}

fn end(task: &mut Task, status: Status, result: &str) -> Result<()> {
    if matches!(
        task.status,
        Status::Reported | Status::Delivering | Status::Done | Status::Blocked | Status::Cancelled
    ) {
        bail!("task '{}' is already finished", task.id);
    }
    task.status = status;
    task.result = result.to_string();
    Ok(())
}

/// Moves one open task inside the list.
fn move_in(tasks: &mut Vec<Task>, id: &str, to: &Place, drop_dependency: bool) -> Result<Moved> {
    let from = position(tasks, id)?;
    match tasks[from].status {
        Status::Open => {}
        Status::Active | Status::Reported | Status::Delivering => bail!(
            "task '{}' is running or waits to be checked or delivered: it stays where it is",
            tasks[from].id
        ),
        Status::Done | Status::Blocked | Status::Cancelled => bail!(
            "task '{}' is finished. Open it again first (`task reopen`) to run it again",
            tasks[from].id
        ),
    }
    let mut task = tasks.remove(from);
    let anchor = |tasks: &[Task], other: &str| -> Result<usize> {
        if other.eq_ignore_ascii_case(&task.id) {
            bail!("a task cannot be moved next to itself");
        }
        position(tasks, other)
    };
    let at = match to {
        Place::Before(other) => anchor(tasks, other)?,
        Place::After(others) => {
            let mut last = 0;
            for other in others {
                last = last.max(anchor(tasks, other)?);
            }
            last + 1
        }
        Place::Usual => bail!("give the task to move it next to"),
    };
    let moved = Moved {
        was_priority: task.priority,
    };
    task.priority = false;
    if drop_dependency {
        task.depends_on.clear();
    }
    task.updated = now();
    let id = task.id.clone();
    tasks.insert(at, task);
    check_ahead(tasks, &id)?;
    Ok(moved)
}

/// Where a task stands in the list.
fn position(tasks: &[Task], id: &str) -> Result<usize> {
    tasks
        .iter()
        .position(|task| task.id.eq_ignore_ascii_case(id.trim()))
        .with_context(|| format!("task '{id}' not found"))
}

/// A lane waits for its next task and does not skip it. So a task that waits for another task of its lane
/// must stand behind it, or the lane would wait for ever. Checks the task at `id` in both directions:
/// what it waits for, and what waits for it.
fn check_ahead(tasks: &[Task], id: &str) -> Result<()> {
    let me = position(tasks, id)?;
    let task = &tasks[me];
    let same_lane = |other: &Task| other.lane == task.lane && is_waiting(other);
    for needed in &task.depends_on {
        let at = position(tasks, needed)?;
        if at > me && same_lane(&tasks[at]) {
            bail!(
                "task '{}' waits for '{}', which would stand behind it in the queue. Put it behind '{}', or drop what it waits for",
                task.id,
                tasks[at].id,
                tasks[at].id
            );
        }
    }
    if is_waiting(task) {
        for other in tasks[..me].iter().filter(|other| same_lane(other)) {
            if other.depends_on.iter().any(|d| d.eq_ignore_ascii_case(id)) {
                bail!(
                    "task '{}' waits for '{}', so '{}' cannot go behind it",
                    other.id,
                    task.id,
                    task.id
                );
            }
        }
    }
    Ok(())
}

/// The main lane has an empty name. "main" means the same.
pub fn lane_name(name: &str) -> Result<String> {
    let name = name.trim().to_ascii_lowercase();
    if name.is_empty() || name == "main" {
        return Ok(String::new());
    }
    let valid = name.len() <= 24
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-');
    if !valid {
        bail!("lane '{name}' may hold only letters, digits and '-', up to 24 characters");
    }
    Ok(name)
}

pub fn is_waiting(task: &Task) -> bool {
    matches!(
        task.status,
        Status::Open | Status::Active | Status::Reported | Status::Delivering
    )
}

/// The next task of each lane that can start now. Inside a lane the order is: a task that is already
/// active (a session ended early), then the user's orders, then the tasks as listed. A lane waits for its
/// next task; it does not skip it. `unmerged` tells whether a side lane still has work to merge.
pub fn ready(tasks: &[Task], unmerged: impl Fn(&str) -> bool) -> Vec<&Task> {
    let mut lanes: Vec<&str> = Vec::new();
    for task in tasks.iter().filter(|t| is_waiting(t)) {
        if !lanes.contains(&task.lane.as_str()) {
            lanes.push(&task.lane);
        }
    }
    let find_task = |id: &String| tasks.iter().find(|t| t.id.eq_ignore_ascii_case(id));
    let delivering =
        |id: &String| find_task(id).is_some_and(|t| t.status == Status::Delivering && !t.offline);
    // A task that waits for a delivery or for another queue is passed over: the queue goes on without it.
    let passed_over = |task: &Task| {
        waits_on_link(task)
            || task.depends_on.iter().any(delivering)
            || task.waits_for.iter().any(|id| {
                find_task(id).is_some_and(|t| !matches!(t.status, Status::Done | Status::Cancelled))
            })
    };
    let satisfied = |task: &Task, id: &String| {
        let Some(needed) = tasks.iter().find(|t| t.id.eq_ignore_ascii_case(id)) else {
            return true;
        };
        // From another lane, the work counts only after it reached the main lane.
        (matches!(needed.status, Status::Done | Status::Cancelled)
            || (needed.status == Status::Delivering && needed.offline))
            && (needed.lane == task.lane
                || needed.lane.is_empty()
                || (!unmerged(&needed.lane)
                    && !tasks.iter().any(|t| t.lane == needed.lane && is_waiting(t))))
    };
    lanes
        .into_iter()
        .filter_map(|lane| {
            let find = |wanted: &dyn Fn(&Task) -> bool| {
                tasks
                    .iter()
                    .find(|t| t.lane == lane && wanted(t) && !passed_over(t))
            };
            find(&|t| t.status == Status::Active)
                .or_else(|| find(&|t| t.status == Status::Open && t.priority))
                .or_else(|| find(&|t| t.status == Status::Open))
        })
        .filter(|task| task.depends_on.iter().all(|id| satisfied(task, id)))
        .collect()
}

/// Is the work of this task finished for good: done, checked, and every task that was added to fix it
/// too? `None`: the queue has no such task.
pub fn settled(tasks: &[Task], id: &str) -> Option<bool> {
    let task = tasks.iter().find(|t| t.id.eq_ignore_ascii_case(id))?;
    Some(
        task.status == Status::Done
            && !task.needs_check
            && tasks
                .iter()
                .filter(|t| t.follows.eq_ignore_ascii_case(&task.id))
                .all(|t| t.status == Status::Cancelled || settled(tasks, &t.id) == Some(true)),
    )
}

/// Is a task of another queue still to be done before this one?
pub fn waits_on_link(task: &Task) -> bool {
    task.after.iter().any(|link| link.met.is_none())
}

/// A side lane is merged only when all its tasks are done, and each lane takes its tasks in order. So
/// tasks of different lanes must not wait for each other, also not through the main lane.
fn check_lane_order(tasks: &[Task]) -> Result<()> {
    // Inside one lane, `check_ahead` sees to the order.
    if tasks.iter().all(|t| t.lane.is_empty()) {
        return Ok(());
    }
    let mut waiting: Vec<usize> = (0..tasks.len())
        .filter(|&i| is_waiting(&tasks[i]))
        .collect();
    // The order in which a lane takes them.
    waiting.sort_by_key(|&i| (tasks[i].status != Status::Active, !tasks[i].priority, i));
    let mut needs: Vec<Vec<usize>> = vec![Vec::new(); tasks.len()];
    for (at, &me) in waiting.iter().enumerate() {
        let lane = &tasks[me].lane;
        if let Some(&before) = waiting[..at]
            .iter()
            .rev()
            .find(|&&i| tasks[i].lane == *lane)
        {
            needs[me].push(before);
        }
        for id in &tasks[me].depends_on {
            let Ok(other) = position(tasks, id) else {
                continue;
            };
            let from = &tasks[other].lane;
            if from != lane && !from.is_empty() {
                // All of the other lane, which is merged only when it is empty.
                needs[me].extend(waiting.iter().filter(|&&i| tasks[i].lane == *from));
            } else if is_waiting(&tasks[other]) {
                needs[me].push(other);
            }
        }
    }
    if let Some(circle) = circle(&needs) {
        let lane = circle
            .iter()
            .map(|&i| tasks[i].lane.as_str())
            .find(|lane| !lane.is_empty())
            .unwrap_or("main");
        bail!(
            "the lanes depend on each other: lane '{lane}' would wait for itself. \
             Move the tasks that depend on each other into one lane"
        );
    }
    Ok(())
}

/// The nodes of one circle of a graph, when it has one.
fn circle(needs: &[Vec<usize>]) -> Option<Vec<usize>> {
    fn visit(
        node: usize,
        needs: &[Vec<usize>],
        seen: &mut [u8],
        path: &mut Vec<usize>,
    ) -> Option<Vec<usize>> {
        match seen[node] {
            1 => {
                let from = path.iter().position(|&i| i == node)?;
                return Some(path[from..].to_vec());
            }
            2 => return None,
            _ => {}
        }
        seen[node] = 1;
        path.push(node);
        for &next in &needs[node] {
            if let Some(found) = visit(next, needs, seen, path) {
                return Some(found);
            }
        }
        path.pop();
        seen[node] = 2;
        None
    }
    let mut seen = vec![0; needs.len()];
    (0..needs.len()).find_map(|node| visit(node, needs, &mut seen, &mut Vec::new()))
}

fn validate_id(id: &str) -> Result<String> {
    let id = id.trim();
    if id.is_empty() {
        bail!("a task id cannot be empty");
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
    {
        bail!("task id '{id}' may hold only letters, digits, '-', '_' and '.'");
    }
    Ok(id.to_string())
}

fn build(existing: &[Task], new: NewTask) -> Result<Task> {
    let title = new.title.trim().to_string();
    if title.is_empty() {
        bail!("a task needs a title");
    }
    let blank = |value: &Option<String>| value.as_deref().is_none_or(|v| v.trim().is_empty());
    if new.kind == Kind::Command && blank(&new.command) {
        bail!("a command task needs a command");
    }
    let taken = |id: &str| existing.iter().any(|t| t.id.eq_ignore_ascii_case(id));
    let id = match new.id.map(|id| id.trim().to_string()) {
        Some(id) if !id.is_empty() => {
            let id = validate_id(&id)?;
            if taken(&id) {
                bail!("task '{id}' exists already");
            }
            id
        }
        _ => (1..)
            .map(|n| format!("T{n}"))
            .find(|id| !taken(id))
            .expect("an unused id exists"),
    };
    let mut depends_on = Vec::new();
    for needed in &new.depends_on {
        // Only earlier tasks: this rules out a circle of tasks.
        let Some(found) = existing
            .iter()
            .find(|t| t.id.eq_ignore_ascii_case(needed.trim()))
        else {
            bail!("task '{id}' depends on '{needed}', which is not an earlier task");
        };
        depends_on.push(found.id.clone());
    }
    let named = |value: Option<String>| value.filter(|v| !v.trim().is_empty());
    if new.links.len() < new.after.len() {
        bail!("task '{id}' names tasks of other queues that were not looked up");
    }
    Ok(Task {
        after: new.links,
        follows: new.follows,
        requests: 0,
        chain: new.chain,
        team: new.team,
        agent: named(new.agent),
        model: named(new.model),
        lane: lane_name(&new.lane)?,
        depends_on,
        waits_for: Vec::new(),
        needs_check: false,
        ran_by: String::new(),
        changelist: None,
        offline: false,
        session: 0,
        seconds: 0,
        handoff: String::new(),
        id,
        title,
        kind: new.kind,
        status: Status::Open,
        priority: new.priority,
        details: new.details,
        acceptance: new.acceptance,
        verify: new.verify.filter(|v| !v.trim().is_empty()),
        command: new.command.filter(|v| !v.trim().is_empty()),
        attempts: 0,
        result: String::new(),
        last_failure: String::new(),
        updated: now(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue() -> (tempfile::TempDir, Queue) {
        let dir = tempfile::tempdir().unwrap();
        let queue = Queue::new(dir.path().join("tasks.json"));
        (dir, queue)
    }

    fn named(title: &str) -> NewTask {
        NewTask {
            title: title.into(),
            ..Default::default()
        }
    }

    fn ready_ids(queue: &Queue, unmerged: &[&str]) -> Vec<String> {
        let tasks = queue.tasks().unwrap();
        ready(&tasks, |lane| unmerged.contains(&lane))
            .iter()
            .map(|t| t.id.clone())
            .collect()
    }

    #[test]
    fn takes_active_then_orders_then_open() {
        let (_dir, queue) = queue();
        queue.add(named("first")).unwrap();
        queue.add(named("second")).unwrap();
        assert_eq!(ready_ids(&queue, &[]), ["T1"]);
        queue.claim("T1").unwrap();
        queue
            .add(NewTask {
                priority: true,
                ..named("order")
            })
            .unwrap();
        // The active task resumes before the new order.
        assert_eq!(ready_ids(&queue, &[]), ["T1"]);
        queue.finish("T1", Status::Done, "ok").unwrap();
        assert_eq!(ready_ids(&queue, &[]), ["T3"]);
    }

    #[test]
    fn a_waiting_delivery_does_not_hold_the_other_tasks() {
        let (_dir, queue) = queue();
        queue.add(named("first")).unwrap();
        queue
            .add(NewTask {
                depends_on: vec!["T1".into()],
                ..named("needs the first")
            })
            .unwrap();
        queue.add(named("needs a file of the first")).unwrap();
        queue.add(named("free")).unwrap();
        queue
            .update("T3", |t| {
                t.waits_for = vec!["T1".into()];
                Ok(())
            })
            .unwrap();
        queue
            .update("T1", |t| {
                t.status = Status::Delivering;
                Ok(())
            })
            .unwrap();
        assert_eq!(ready_ids(&queue, &[]), ["T4"]);
        queue
            .update("T1", |t| {
                t.status = Status::Done;
                Ok(())
            })
            .unwrap();
        assert_eq!(ready_ids(&queue, &[]), ["T2"]);
    }

    #[test]
    fn lanes_run_side_by_side_and_wait_for_merges() {
        let (_dir, queue) = queue();
        let task = |lane: &str, needs: &[&str]| NewTask {
            lane: lane.into(),
            depends_on: needs.iter().map(|s| s.to_string()).collect(),
            ..named("x")
        };
        queue
            .add_all(vec![
                task("api", &[]),
                task("ui", &[]),
                task("main", &["T1", "T2"]),
            ])
            .unwrap();
        assert_eq!(ready_ids(&queue, &[]), ["T1", "T2"]);
        queue.finish("T1", Status::Done, "ok").unwrap();
        queue.finish("T2", Status::Done, "ok").unwrap();
        assert!(ready_ids(&queue, &["api"]).is_empty(), "api is not merged");
        assert_eq!(ready_ids(&queue, &[]), ["T3"]);
    }

    #[test]
    fn rejects_unknown_dependencies_bad_lanes_and_lane_circles() {
        let (_dir, queue) = queue();
        let task = |id: &str, lane: &str, needs: &[&str]| NewTask {
            id: Some(id.into()),
            lane: lane.into(),
            depends_on: needs.iter().map(|s| s.to_string()).collect(),
            ..named("x")
        };
        assert!(queue.add(task("a", "", &["later"])).is_err());
        assert!(queue.add(task("a", "../x", &[])).is_err());
        let circle = vec![
            task("a1", "a", &[]),
            task("b1", "b", &["a1"]),
            task("a2", "a", &["b1"]),
        ];
        assert!(queue.add_all(circle).is_err());
        assert!(queue.tasks().unwrap().is_empty());
    }

    #[test]
    fn rejects_duplicates_and_adds_all_or_nothing() {
        let (_dir, queue) = queue();
        let first = NewTask {
            id: Some("a".into()),
            ..named("one")
        };
        let again = NewTask {
            id: Some("A".into()),
            ..named("two")
        };
        assert!(queue.add_all(vec![first, again]).is_err());
        assert!(queue.tasks().unwrap().is_empty());
    }

    fn order_of(queue: &Queue) -> Vec<String> {
        queue.tasks().unwrap().into_iter().map(|t| t.id).collect()
    }

    fn three() -> (tempfile::TempDir, Queue) {
        let (dir, queue) = queue();
        for title in ["one", "two", "three"] {
            queue.add(named(title)).unwrap();
        }
        (dir, queue)
    }

    #[test]
    fn a_task_goes_right_before_or_behind_another() {
        let (_dir, queue) = three();
        let after = NewTask {
            id: Some("x".into()),
            depends_on: vec!["T1".into()],
            ..named("behind one")
        };
        queue
            .add_placed(after, Place::After(vec!["T1".into()]))
            .unwrap();
        let before = NewTask {
            id: Some("y".into()),
            ..named("before three")
        };
        queue
            .add_placed(before, Place::Before("t3".into()))
            .unwrap();
        assert_eq!(order_of(&queue), ["T1", "x", "T2", "y", "T3"]);
        assert_eq!(queue.get("x").unwrap().depends_on, ["T1"]);
        assert!(queue.get("y").unwrap().depends_on.is_empty());
        // Behind the last of several: the lane has gone past the others already.
        let both = NewTask {
            id: Some("z".into()),
            depends_on: vec!["T1".into(), "T3".into()],
            ..named("behind one and three")
        };
        queue
            .add_placed(both, Place::After(vec!["T1".into(), "T3".into()]))
            .unwrap();
        assert_eq!(order_of(&queue), ["T1", "x", "T2", "y", "T3", "z"]);
    }

    #[test]
    fn a_place_that_would_make_a_lane_wait_for_ever_is_refused() {
        let (_dir, queue) = three();
        let blocked = NewTask {
            depends_on: vec!["T3".into()],
            ..named("waits for three")
        };
        // Before T2, but it waits for T3 that stands behind it.
        let error = queue
            .add_placed(blocked, Place::Before("T2".into()))
            .unwrap_err();
        assert!(format!("{error:#}").contains("behind it"), "{error:#}");
        assert_eq!(order_of(&queue), ["T1", "T2", "T3"], "nothing was added");
        let unknown = queue.add_placed(named("x"), Place::Before("nope".into()));
        assert!(unknown.is_err());
        let priority = NewTask {
            priority: true,
            ..named("p")
        };
        assert!(
            queue
                .add_placed(priority, Place::Before("T2".into()))
                .is_err()
        );
    }

    #[test]
    fn moving_a_task_changes_what_runs_next() {
        let (_dir, queue) = three();
        queue
            .move_task("T3", Place::Before("T1".into()), false)
            .unwrap();
        assert_eq!(order_of(&queue), ["T3", "T1", "T2"]);
        assert_eq!(ready_ids(&queue, &[]), ["T3"]);
        queue
            .move_task("T3", Place::After(vec!["T2".into()]), false)
            .unwrap();
        assert_eq!(order_of(&queue), ["T1", "T2", "T3"]);
        // A priority task that is moved stops being one: where it stands decides.
        let order = NewTask {
            priority: true,
            ..named("order")
        };
        queue.add(order).unwrap();
        assert_eq!(order_of(&queue)[0], "T4");
        let moved = queue
            .move_task("T4", Place::After(vec!["T2".into()]), false)
            .unwrap();
        assert!(moved.was_priority);
        assert!(!queue.get("T4").unwrap().priority);
        assert_eq!(order_of(&queue), ["T1", "T2", "T4", "T3"]);
    }

    #[test]
    fn a_move_never_breaks_what_waits_for_what() {
        let (_dir, queue) = queue();
        queue.add(named("one")).unwrap();
        let two = NewTask {
            depends_on: vec!["T1".into()],
            ..named("two waits for one")
        };
        queue.add(two).unwrap();
        queue.add(named("three")).unwrap();
        // Two before one: two would wait for ever.
        assert!(
            queue
                .move_task("T2", Place::Before("T1".into()), false)
                .is_err()
        );
        // One behind two: two waits for one, so one cannot go behind it.
        assert!(
            queue
                .move_task("T1", Place::After(vec!["T2".into()]), false)
                .is_err()
        );
        assert_eq!(order_of(&queue), ["T1", "T2", "T3"], "both stayed");
        assert!(
            queue
                .move_task("T3", Place::Before("T3".into()), false)
                .is_err()
        );
        // Only an open task moves.
        queue.claim("T1").unwrap();
        let error = queue
            .move_task("T1", Place::After(vec!["T3".into()]), false)
            .unwrap_err();
        assert!(
            format!("{error:#}").contains("stays where it is"),
            "{error:#}"
        );
        queue.finish("T1", Status::Done, "ok").unwrap();
        assert!(
            queue
                .move_task("T1", Place::After(vec!["T3".into()]), false)
                .is_err()
        );
    }

    #[test]
    fn a_finished_task_cannot_be_finished_again() {
        let (_dir, queue) = queue();
        queue.add(named("one")).unwrap();
        queue.finish("T1", Status::Done, "ok").unwrap();
        assert!(queue.finish("T1", Status::Blocked, "no").is_err());
        queue.reopen("T1", "verify failed").unwrap();
        assert_eq!(queue.get("T1").unwrap().status, Status::Open);
    }

    #[test]
    fn concurrent_writers_lose_nothing() {
        let (dir, queue) = queue();
        let path = dir.path().join("tasks.json");
        std::thread::scope(|scope| {
            for writer in 0..8 {
                let path = path.clone();
                scope.spawn(move || {
                    let queue = Queue::new(path);
                    for n in 0..10 {
                        queue.add(named(&format!("{writer}-{n}"))).unwrap();
                    }
                });
            }
        });
        let tasks = queue.tasks().unwrap();
        let ids: std::collections::HashSet<_> = tasks.iter().map(|t| t.id.clone()).collect();
        assert_eq!((tasks.len(), ids.len()), (80, 80));
    }

    #[test]
    fn several_tasks_move_together_in_the_order_given() {
        let (_dir, queue) = three();
        queue
            .move_tasks(
                &["T3".into(), "T2".into()],
                Place::Before("T1".into()),
                false,
            )
            .unwrap();
        assert_eq!(order_of(&queue), ["T3", "T2", "T1"]);
        queue
            .move_tasks(
                &["T1".into(), "T3".into()],
                Place::After(vec!["T2".into()]),
                false,
            )
            .unwrap();
        assert_eq!(order_of(&queue), ["T2", "T1", "T3"]);
        // All or none.
        assert!(
            queue
                .move_tasks(
                    &["T2".into(), "nope".into()],
                    Place::After(vec!["T3".into()]),
                    false
                )
                .is_err()
        );
        assert_eq!(order_of(&queue), ["T2", "T1", "T3"]);
    }

    #[test]
    fn a_dependency_can_be_changed_or_dropped_with_the_move() {
        let (_dir, queue) = three();
        queue.set_dependencies("T1", vec!["T3".into()]).unwrap_err();
        queue.set_dependencies("T3", vec!["T1".into()]).unwrap();
        assert_eq!(queue.get("T3").unwrap().depends_on, ["T1"]);
        let error = queue
            .move_task("T3", Place::Before("T1".into()), false)
            .unwrap_err();
        assert!(format!("{error:#}").contains("behind it"), "{error:#}");
        queue
            .move_task("T3", Place::Before("T1".into()), true)
            .unwrap();
        assert!(queue.get("T3").unwrap().depends_on.is_empty());
        queue.set_dependencies("T3", vec!["T2".into()]).unwrap_err();
        queue.set_dependencies("T3", vec![]).unwrap();
        assert!(queue.set_dependencies("T3", vec!["nope".into()]).is_err());
        assert!(queue.set_dependencies("T3", vec!["T3".into()]).is_err());
    }

    #[test]
    fn a_cancelled_task_does_not_count_as_done_and_frees_what_waits() {
        let (_dir, queue) = three();
        queue.set_dependencies("T2", vec!["T1".into()]).unwrap();
        queue.cancel("T1", "not needed").unwrap();
        let t1 = queue.get("T1").unwrap();
        assert_eq!(t1.status, Status::Cancelled);
        assert_eq!(t1.result, "not needed");
        assert!(queue.cancel("T1", "").is_err());
        assert_eq!(ready_ids(&queue, &[]), ["T2"]);
        queue.claim("T2").unwrap();
        assert!(
            queue.cancel("T2", "").is_err(),
            "a running task is not cancelled"
        );
    }

    #[test]
    fn a_cancelled_task_is_not_ended_and_a_refused_report_changes_nothing() {
        let (_dir, queue) = queue();
        queue.add(named("a")).unwrap();
        queue.cancel("T1", "not needed").unwrap();
        assert!(queue.finish("T1", Status::Done, "did it").is_err());
        assert!(
            queue
                .report("T1", Status::Reported, "did it", Some(7))
                .is_err()
        );
        let task = queue.get("T1").unwrap();
        assert_eq!(task.status, Status::Cancelled);
        assert_eq!(task.changelist, None);
    }

    #[test]
    fn lanes_cannot_wait_for_each_other_through_the_main_lane() {
        let (_dir, queue) = queue();
        queue.add(named("first")).unwrap();
        queue.add(named("second")).unwrap();
        let side = |title: &str, needs: &[&str]| NewTask {
            title: title.into(),
            lane: "side".into(),
            depends_on: needs.iter().map(|id| id.to_string()).collect(),
            ..Default::default()
        };
        // The side lane waits for T2, and T1, ahead of T2, for the side lane.
        queue.add(side("third", &["T2"])).unwrap();
        let error = queue
            .set_dependencies("T1", vec!["T3".into()])
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("would stand behind") || error.contains("each other"),
            "{error}"
        );
        assert!(queue.get("T1").unwrap().depends_on.is_empty());
    }

    #[test]
    fn work_is_settled_when_its_check_and_fixes_are_done() {
        let (_dir, queue) = queue();
        queue.add(named("work")).unwrap();
        queue
            .update("T1", |t| {
                t.status = Status::Done;
                t.needs_check = true;
                Ok(())
            })
            .unwrap();
        let settled_now = |queue: &Queue| settled(&queue.tasks().unwrap(), "T1").unwrap();
        assert!(!settled_now(&queue), "the check is still to come");
        queue.add_check("T1", Some(named("check"))).unwrap();
        queue.add_check("T1", Some(named("check"))).unwrap();
        assert_eq!(queue.tasks().unwrap().len(), 2, "one check only");
        assert!(!settled_now(&queue));
        let fix = queue
            .add(NewTask {
                title: "fix".into(),
                follows: "T1".into(),
                ..Default::default()
            })
            .unwrap();
        queue.finish("T2", Status::Done, "looked").unwrap();
        assert!(!settled_now(&queue));
        queue.finish(&fix.id, Status::Done, "fixed").unwrap();
        assert!(settled_now(&queue));
    }

    #[test]
    fn renaming_a_task_updates_its_id_title_and_references() {
        let (_dir, queue) = queue();
        queue.add(named("first")).unwrap();
        queue
            .add(NewTask {
                depends_on: vec!["T1".into()],
                ..named("second")
            })
            .unwrap();
        queue
            .add(NewTask {
                follows: "T1".into(),
                ..named("fix")
            })
            .unwrap();
        queue
            .update("T3", |t| {
                t.waits_for = vec!["T1".into()];
                Ok(())
            })
            .unwrap();

        let (old, new) = queue.rename("t1", "API-1", Some("Build API")).unwrap();
        assert_eq!((old.as_str(), new.as_str()), ("T1", "API-1"));
        let api = queue.get("API-1").unwrap();
        assert_eq!(api.title, "Build API");
        assert!(queue.get("T1").is_err());
        assert_eq!(queue.get("T2").unwrap().depends_on, ["API-1"]);
        assert_eq!(queue.get("T3").unwrap().follows, "API-1");
        assert_eq!(queue.get("T3").unwrap().waits_for, ["API-1"]);

        // Case-only rename is allowed and updates references.
        queue.rename("API-1", "api-1", None).unwrap();
        assert_eq!(queue.get("api-1").unwrap().id, "api-1");
        assert_eq!(queue.get("T2").unwrap().depends_on, ["api-1"]);

        // Blocked, done and cancelled tasks can be renamed.
        queue.finish("T2", Status::Blocked, "stuck").unwrap();
        queue.rename("T2", "BLK-2", None).unwrap();
        assert_eq!(queue.get("BLK-2").unwrap().status, Status::Blocked);
        queue.cancel("T3", "skip").unwrap();
        queue.rename("T3", "CAN-3", None).unwrap();
        assert_eq!(queue.get("CAN-3").unwrap().status, Status::Cancelled);
        queue.finish("api-1", Status::Done, "ok").unwrap();
        queue.rename("api-1", "DONE-1", None).unwrap();
        assert_eq!(queue.get("DONE-1").unwrap().status, Status::Done);

        // Active, reported and delivering tasks cannot be renamed.
        queue.add(named("fourth")).unwrap();
        for status in [Status::Active, Status::Reported, Status::Delivering] {
            queue
                .update("T1", |t| {
                    t.status = status;
                    Ok(())
                })
                .unwrap();
            assert!(queue.rename("T1", "LIVE-1", None).is_err(), "{status:?}");
        }
        queue
            .update("T1", |t| {
                t.status = Status::Open;
                Ok(())
            })
            .unwrap();

        // Duplicate, invalid, empty or missing ids/titles are refused.
        assert!(queue.rename("T1", "done-1", None).is_err());
        assert!(queue.rename("T1", "bad:id", None).is_err());
        assert!(queue.rename("T1", "bad id", None).is_err());
        assert!(queue.rename("T1", "  ", None).is_err());
        assert!(queue.rename("T1", "OK-1", Some("  ")).is_err());
        assert!(queue.rename("nope", "OK-1", None).is_err());
        assert_eq!(queue.get("T1").unwrap().id, "T1");
    }

    #[test]
    fn rename_links_updates_only_matching_job_and_task() {
        let (_dir, queue) = queue();
        queue
            .add(NewTask {
                links: vec![
                    Link {
                        name: "art:T1".into(),
                        job: "job-a".into(),
                        task: "T1".into(),
                        met: None,
                    },
                    Link {
                        name: "art:job-a:T1".into(),
                        job: "job-a".into(),
                        task: "T1".into(),
                        met: None,
                    },
                    Link {
                        name: "other:T1".into(),
                        job: "job-b".into(),
                        task: "T1".into(),
                        met: None,
                    },
                ],
                ..named("waiter")
            })
            .unwrap();
        let changed = queue.rename_links("job-a", "T1", "ASSET-1").unwrap();
        assert_eq!(changed, 2);
        let task = queue.get("T1").unwrap();
        assert_eq!(task.after[0].name, "art:ASSET-1");
        assert_eq!(task.after[0].task, "ASSET-1");
        assert_eq!(task.after[1].name, "art:job-a:ASSET-1");
        assert_eq!(task.after[1].task, "ASSET-1");
        assert_eq!(task.after[2].name, "other:T1");
        assert_eq!(task.after[2].task, "T1");
    }
}
