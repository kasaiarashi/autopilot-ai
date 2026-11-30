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

    /// Marks the next task active and returns it. Order: a task that is already active (a session ended
    /// early), then the user's orders, then the open tasks as listed.
    pub fn take_next(&self) -> Result<Option<Task>> {
        self.mutate(|tasks| {
            let Some(index) = next_index(tasks) else {
                return Ok(None);
            };
            tasks[index].status = Status::Active;
            tasks[index].updated = now();
            Ok(Some(tasks[index].clone()))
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
            Ok(added)
        })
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
            if matches!(task.status, Status::Done | Status::Blocked) {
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

fn next_index(tasks: &[Task]) -> Option<usize> {
    let find = |wanted: &dyn Fn(&Task) -> bool| tasks.iter().position(wanted);
    find(&|t| t.status == Status::Active)
        .or_else(|| find(&|t| t.status == Status::Open && t.priority))
        .or_else(|| find(&|t| t.status == Status::Open))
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
    Ok(Task {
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

    #[test]
    fn takes_active_then_orders_then_open() {
        let (_dir, queue) = queue();
        queue.add(named("first")).unwrap();
        queue.add(named("second")).unwrap();
        assert_eq!(queue.take_next().unwrap().unwrap().title, "first");
        queue
            .add(NewTask {
                priority: true,
                ..named("order")
            })
            .unwrap();
        // The active task resumes before the new order.
        assert_eq!(queue.take_next().unwrap().unwrap().title, "first");
        queue.finish("T1", Status::Done, "ok").unwrap();
        assert_eq!(queue.take_next().unwrap().unwrap().title, "order");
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
