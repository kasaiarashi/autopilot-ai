//! The task queue (`tasks.json`). Every change takes a file lock, so the worker, the sessions and the user
//! can change the queue at the same time.

use super::{lock, now, read_json, write_json};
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
    /// The agent of the last session on this task.
    #[serde(default)]
    pub ran_by: String,
    /// The Perforce changelist that the session reported.
    #[serde(default)]
    pub changelist: Option<u32>,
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
        self.update(id, |task| {
            if matches!(
                task.status,
                Status::Reported | Status::Delivering | Status::Done | Status::Blocked
            ) {
                bail!("task '{}' is already finished", task.id);
            }
            task.status = status;
            task.result = result.to_string();
            Ok(())
        })
    }

    /// Opens a finished task again, with its attempt count reset.
    pub fn reopen(&self, id: &str, note: &str) -> Result<()> {
        self.update(id, |task| {
            task.status = Status::Open;
            task.changelist = None;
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
    let delivering = |id: &String| find_task(id).is_some_and(|t| t.status == Status::Delivering);
    // A task that waits for a delivery is passed over: the queue goes on without it.
    let passed_over = |task: &Task| {
        task.depends_on.iter().any(delivering)
            || task
                .waits_for
                .iter()
                .any(|id| find_task(id).is_some_and(|t| t.status != Status::Done))
    };
    let satisfied = |task: &Task, id: &String| {
        let Some(needed) = tasks.iter().find(|t| t.id.eq_ignore_ascii_case(id)) else {
            return true;
        };
        // From another lane, the work counts only after it reached the main lane.
        needed.status == Status::Done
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

/// A side lane is merged only when all its tasks are done. So two lanes must not wait for each other.
fn check_lane_order(tasks: &[Task]) -> Result<()> {
    let lane_of = |id: &String| {
        tasks
            .iter()
            .find(|t| t.id.eq_ignore_ascii_case(id))
            .map(|t| t.lane.as_str())
    };
    // The side lanes that a lane waits for.
    let waits_for = |lane: &str| -> Vec<&str> {
        tasks
            .iter()
            .filter(|t| t.lane == lane)
            .flat_map(|t| t.depends_on.iter().filter_map(&lane_of))
            .filter(|other| *other != lane && !other.is_empty())
            .collect()
    };
    for task in tasks.iter().filter(|t| !t.lane.is_empty()) {
        let start = task.lane.as_str();
        let mut seen: Vec<&str> = Vec::new();
        let mut next = waits_for(start);
        while let Some(lane) = next.pop() {
            if lane == start {
                bail!(
                    "the lanes depend on each other: lane '{start}' would wait for itself. \
                     Move the tasks that depend on each other into one lane"
                );
            }
            if !seen.contains(&lane) {
                seen.push(lane);
                next.extend(waits_for(lane));
            }
        }
    }
    Ok(())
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
            if !id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c))
            {
                bail!("task id '{id}' may hold only letters, digits, '-', '_' and '.'");
            }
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
    Ok(Task {
        agent: named(new.agent),
        model: named(new.model),
        lane: lane_name(&new.lane)?,
        depends_on,
        waits_for: Vec::new(),
        ran_by: String::new(),
        changelist: None,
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
}
