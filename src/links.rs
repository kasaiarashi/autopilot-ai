//! Linked queues: tasks of one queue that wait for tasks of another, and sessions that ask another
//! queue for work.
//!
//! A queue is named by `autopilot link add <name> <folder>`. The names live in the autopilot home, never
//! in a project's files: only the user can open a way from one project into another.

use crate::store::{
    self, Delivery, Home, JobDir, JobStatus, Link, Met, NewTask, Status, Task, normalized,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

/// How often the sessions of one task may ask another queue for work.
pub const MAX_REQUESTS: u32 = 3;

/// The name under which items of the team board are waited for: `team:B12`.
pub const TEAM: &str = "team";

/// The first version whose worker keeps what a task waits for in another queue.
const LINKS_SINCE: (u32, u32) = (0, 8);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Queue {
    pub path: PathBuf,
    /// Sessions of other queues may ask this one for work.
    #[serde(default = "yes")]
    pub requests: bool,
}

fn yes() -> bool {
    true
}

fn file(home: &Home) -> PathBuf {
    home.root().join("links.json")
}

pub fn all(home: &Home) -> Result<BTreeMap<String, Queue>> {
    Ok(store::read_json(&file(home))?.unwrap_or_default())
}

fn change<T>(home: &Home, edit: impl FnOnce(&mut BTreeMap<String, Queue>) -> T) -> Result<T> {
    let _guard = store::lock(&home.root().join("links.lock"))?;
    let mut links = all(home)?;
    let value = edit(&mut links);
    store::write_json(&file(home), &links)?;
    Ok(value)
}

pub fn valid_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && name.len() <= 24
        && name != TEAM
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_".contains(c));
    if !valid {
        bail!(
            "a queue name holds only letters, digits, '-' and '_', up to 24, and is not '{TEAM}': '{name}'"
        );
    }
    Ok(())
}

pub fn add(home: &Home, name: &str, path: &Path, requests: bool) -> Result<PathBuf> {
    valid_name(name)?;
    let path = std::path::absolute(path)?;
    if !path.is_dir() {
        bail!("the folder {} does not exist", path.display());
    }
    change(home, |links| {
        links.insert(
            name.to_string(),
            Queue {
                path: path.clone(),
                requests,
            },
        )
    })?;
    Ok(path)
}

pub fn remove(home: &Home, name: &str) -> Result<()> {
    if change(home, |links| links.remove(name))?.is_none() {
        bail!("there is no queue '{name}' (see `autopilot link list`)");
    }
    Ok(())
}

/// Is this a reference to another queue, and not the id of a task of this one?
pub fn is_reference(text: &str) -> bool {
    text.contains(':')
}

/// The jobs of a project, the newest last.
fn jobs_of(home: &Home, folder: &Path) -> Result<Vec<(JobDir, store::Job)>> {
    let wanted = normalized(folder);
    Ok(home
        .list_jobs()?
        .into_iter()
        .filter(|(_, job)| normalized(job.project()) == wanted)
        .collect())
}

/// Looks up `queue:task`, `queue:job:task` or `job:task`. `own` is the job that will wait.
pub fn resolve(home: &Home, own: &str, reference: &str) -> Result<Link> {
    let name = reference.trim().to_string();
    let parts: Vec<&str> = name.split(':').map(str::trim).collect();
    if parts.iter().any(|part| part.is_empty()) || !(2..=3).contains(&parts.len()) {
        bail!("name a task of another queue as `queue:task` or `job:task`, not '{reference}'");
    }
    let task = parts[parts.len() - 1];
    if parts[0].eq_ignore_ascii_case(TEAM) {
        return Ok(Link {
            name: format!("{TEAM}:{task}"),
            job: String::new(),
            task: task.to_string(),
            met: None,
        });
    }
    let has = |dir: &JobDir| {
        dir.queue()
            .tasks()
            .ok()
            .and_then(|tasks| tasks.into_iter().find(|t| t.id.eq_ignore_ascii_case(task)))
    };
    let links = all(home)?;
    let dir = match (parts.len(), links.get(parts[0])) {
        (2, Some(queue)) => {
            let mut found: Vec<(JobDir, store::Job)> = jobs_of(home, &queue.path)?
                .into_iter()
                .filter(|(dir, _)| dir.id != own && has(dir).is_some())
                .collect();
            // Task ids repeat from job to job: a running job is meant, else one with work, else the
            // newest.
            let rank = |dir: &JobDir| {
                let done = dir
                    .load_state()
                    .is_ok_and(|state| state.status == JobStatus::Completed);
                (dir.is_running(), !done)
            };
            found.sort_by_key(|(dir, _)| rank(dir));
            found
                .pop()
                .with_context(|| format!("no job of queue '{}' has a task '{task}'", parts[0]))?
                .0
        }
        (2, None) => home.open_job(parts[0]).with_context(|| {
            format!(
                "'{}' is neither a queue (`autopilot link list`) nor a job",
                parts[0]
            )
        })?,
        _ => {
            if !links.contains_key(parts[0]) {
                bail!(
                    "there is no queue '{}' (see `autopilot link list`)",
                    parts[0]
                );
            }
            home.open_job(parts[1])?
        }
    };
    if dir.id == own {
        bail!("'{reference}' is a task of this job: name it by its id alone");
    }
    let found = has(&dir).with_context(|| format!("job '{}' has no task '{task}'", dir.id))?;
    Ok(Link {
        name,
        job: dir.id.clone(),
        task: found.id,
        met: None,
    })
}

/// Fails when the task `task` of job `job` cannot wait for `links` and `depends_on`, because one of them
/// waits for it already, directly or through other queues.
pub fn check_circle(
    home: &Home,
    job: &str,
    task: &str,
    links: &[Link],
    depends_on: &[String],
) -> Result<()> {
    let key = |job: &str, task: &str| (job.to_string(), task.to_ascii_uppercase());
    let goal = key(job, task);
    let mut next: Vec<(String, String)> = links
        .iter()
        .filter(|link| !link.job.is_empty())
        .map(|link| key(&link.job, &link.task))
        .chain(depends_on.iter().map(|id| key(job, id)))
        .collect();
    let mut seen = HashSet::new();
    let mut queues: BTreeMap<String, Vec<Task>> = BTreeMap::new();
    while let Some((job, task)) = next.pop() {
        if (job.clone(), task.clone()) == goal {
            bail!(
                "task '{}' would wait for itself through the queues it names",
                goal.1
            );
        }
        if !seen.insert((job.clone(), task.clone())) {
            continue;
        }
        let tasks = queues.entry(job.clone()).or_insert_with(|| {
            home.open_job(&job)
                .and_then(|dir| dir.queue().tasks())
                .unwrap_or_default()
        });
        for found in tasks.iter() {
            if found.id.eq_ignore_ascii_case(&task) {
                next.extend(found.depends_on.iter().map(|id| key(&job, id)));
                next.extend(
                    found
                        .after
                        .iter()
                        .filter(|link| link.met.is_none() && !link.job.is_empty())
                        .map(|link| key(&link.job, &link.task)),
                );
            } else if found.follows.eq_ignore_ascii_case(&task) {
                // A task is done for others only when what fixes it is done.
                next.push(key(&job, &found.id));
            }
        }
    }
    Ok(())
}

/// Where the task of another queue stands.
#[derive(Debug, PartialEq, Eq)]
pub enum Upstream {
    Waiting,
    Done(Box<Met>),
    /// It will never be done: why.
    Broken(String),
}

pub fn upstream(home: &Home, link: &Link) -> Upstream {
    if link.job.is_empty() {
        return crate::team::upstream(home, &link.task);
    }
    // A job that is listed and cannot be read may sit on a drive that is away.
    match home.has_job(&link.job) {
        Ok(false) => return Upstream::Broken(format!("the job {} was removed", link.job)),
        Ok(true) => {}
        Err(_) => return Upstream::Waiting,
    }
    let Ok(dir) = home.open_job(&link.job) else {
        return Upstream::Waiting;
    };
    let (Ok(job), Ok(tasks)) = (dir.load_job(), dir.queue().tasks()) else {
        return Upstream::Waiting;
    };
    let Some(task) = tasks.iter().find(|t| t.id.eq_ignore_ascii_case(&link.task)) else {
        return Upstream::Broken(format!("job {} has no task {}", job.id, link.task));
    };
    if task.status == Status::Cancelled {
        return Upstream::Broken(format!("{} was cancelled", link.name));
    }
    if store::settled(&tasks, &task.id) != Some(true) {
        return Upstream::Waiting;
    }
    let mut result = task.result.clone();
    if let Some(tree) = &job.worktree {
        result = format!("{} (on branch {})", result.trim(), tree.branch);
    }
    Upstream::Done(Box::new(Met {
        title: task.title.clone(),
        result,
        changelist: task.changelist,
        delivery: job.perforce,
        folder: job.project().display().to_string(),
    }))
}

/// Looks at what the tasks of a job wait for in other queues. A task whose wait is over gets the work it
/// builds on; a task that waits for something that will never come is blocked. Returns what still waits.
pub fn refresh(home: &Home, dir: &JobDir) -> Result<Vec<Link>> {
    let queue = dir.queue();
    let mut waiting = Vec::new();
    for task in queue.tasks()? {
        if !matches!(task.status, Status::Open | Status::Active) {
            continue;
        }
        for link in task.after.iter().filter(|link| link.met.is_none()) {
            match upstream(home, link) {
                Upstream::Waiting => waiting.push(link.clone()),
                Upstream::Done(met) => queue.update(&task.id, |t| {
                    for found in t.after.iter_mut().filter(|l| l.name == link.name) {
                        found.met = Some((*met).clone());
                    }
                    Ok(())
                })?,
                // The link goes: a decision that opens the task again must not meet it once more.
                Upstream::Broken(why) => queue.update(&task.id, |t| {
                    t.after.retain(|l| l.name != link.name);
                    t.status = Status::Blocked;
                    t.result = format!(
                        "It waited for {} of another queue, which will not come: {why}. Decide whether this task still makes sense without it.",
                        link.name
                    );
                    Ok(())
                })?,
            }
        }
    }
    Ok(waiting)
}

/// Updates links in every other job that point to a renamed task of `job_id`.
pub fn rename_task(home: &Home, job_id: &str, old_id: &str, new_id: &str) -> Result<usize> {
    let mut updated = 0;
    for (other, _) in home.list_jobs()? {
        if other.id == job_id {
            continue;
        }
        let Ok(tasks) = other.queue().tasks() else {
            continue;
        };
        let references = tasks.iter().any(|t| {
            t.after
                .iter()
                .any(|link| link.job == job_id && link.task.eq_ignore_ascii_case(old_id))
        });
        if references {
            updated += other.queue().rename_links(job_id, old_id, new_id)?;
        }
    }
    Ok(updated)
}

/// Does the job wait for another queue, or another queue for it? Such a job takes turns in its folder
/// and does not keep it while it waits.
pub fn is_linked(home: &Home, dir: &JobDir) -> Result<bool> {
    if dir.queue().tasks()?.iter().any(|t| !t.after.is_empty()) {
        return Ok(true);
    }
    Ok(home.list_jobs()?.iter().any(|(other, _)| {
        other.id != dir.id
            && other.queue().tasks().is_ok_and(|tasks| {
                tasks
                    .iter()
                    .any(|t| t.after.iter().any(|link| link.job == dir.id))
            })
    }))
}

/// Refuses to put a link into a job whose running worker would drop it.
pub fn check_worker_knows_links(dir: &JobDir) -> Result<()> {
    if !dir.is_running() {
        return Ok(());
    }
    let version = std::fs::read_to_string(dir.version_file()).unwrap_or_default();
    let mut parts = version
        .trim()
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    if (parts.next().unwrap_or(0), parts.next().unwrap_or(0)) < LINKS_SINCE {
        bail!(
            "the worker of job {} is of an older version, which would drop the link: run `autopilot pause {}`, wait until it ends, then `autopilot resume {}`",
            dir.id,
            dir.id,
            dir.id
        );
    }
    Ok(())
}

/// What a session asks another queue for. It is written by the session and carried out by the worker.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub queue: String,
    pub title: String,
    #[serde(default)]
    pub details: String,
    #[serde(default)]
    pub acceptance: String,
}

fn requests_file(dir: &JobDir, task: &str) -> PathBuf {
    dir.root().join(format!("requests-{task}.json"))
}

pub fn requests(dir: &JobDir, task: &str) -> Result<Vec<Request>> {
    Ok(store::read_json(&requests_file(dir, task))?.unwrap_or_default())
}

pub fn drop_requests(dir: &JobDir, task: &str) {
    let _ = std::fs::remove_file(requests_file(dir, task));
}

/// The queues that the sessions of a job may ask for work.
pub fn open_to_requests(home: &Home, project: &Path) -> Vec<String> {
    let own = normalized(project);
    let mut names: Vec<String> = all(home)
        .unwrap_or_default()
        .into_iter()
        .filter(|(_, queue)| queue.requests && normalized(&queue.path) != own)
        .map(|(name, _)| name)
        .collect();
    for name in crate::team::other_queues(home) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

/// Checks a request and notes it for the worker.
pub fn record_request(home: &Home, dir: &JobDir, task: &Task, request: Request) -> Result<()> {
    if request.title.trim().is_empty() {
        bail!("say what you need with --title");
    }
    let job = dir.load_job()?;
    match all(home)?.get(&request.queue) {
        Some(queue) if !queue.requests => {
            bail!("queue '{}' takes no requests", request.queue)
        }
        Some(queue) => {
            if task.chain.contains(&normalized(&queue.path)) {
                bail!(
                    "queue '{}' asked for this task: it cannot be asked back. Report `task block` if you cannot do it without that",
                    request.queue
                );
            }
        }
        None if crate::team::other_queues(home).contains(&request.queue) => {}
        None => bail!(
            "there is no queue '{}' to ask (open to you: {})",
            request.queue,
            open_to_requests(home, job.project()).join(", ")
        ),
    }
    let mut noted = requests(dir, &task.id)?;
    if task.requests + noted.len() as u32 >= MAX_REQUESTS {
        bail!("this task asked for work {MAX_REQUESTS} times already: do without, or block it");
    }
    noted.push(request);
    store::write_json(&requests_file(dir, &task.id), &noted)
}

/// Carries out what the session of a task asked for: the work goes into the other queue, and the task
/// opens again, to wait for it. Returns whether it asked for anything.
pub fn fulfil(home: &Home, dir: &JobDir, id: &str) -> Result<bool> {
    let noted = requests(dir, id)?;
    if noted.is_empty() {
        return Ok(false);
    }
    drop_requests(dir, id);
    let job = dir.load_job()?;
    let task = dir.queue().get(id)?;
    let asker = format!(
        "Asked for by task {} \"{}\" of {}. Work in your own project only, and change nothing in theirs: your report tells them what you made and where.",
        task.id,
        task.title,
        job.project().display()
    );
    let mut chain = task.chain.clone();
    chain.push(normalized(job.project()));
    let links = all(home)?;
    let mut added = Vec::new();
    // A request that fails does not lose the ones before it.
    let ask = |request: Request| -> Result<Link> {
        let details = if request.details.trim().is_empty() {
            asker.clone()
        } else {
            format!("{}\n\n{asker}", request.details.trim())
        };
        let link = match links.get(&request.queue) {
            Some(queue) => {
                let target = target_job(home, &request.queue, &queue.path, &dir.id)?;
                check_worker_knows_links(&target)?;
                let new = target.queue().add(NewTask {
                    title: request.title.trim().to_string(),
                    details,
                    acceptance: request.acceptance,
                    chain: chain.clone(),
                    ..Default::default()
                })?;
                Link {
                    name: format!("{}:{}", request.queue, new.id),
                    job: target.id,
                    task: new.id,
                    met: None,
                }
            }
            None => {
                let item = crate::team::request(
                    home,
                    &request.queue,
                    request.title.trim(),
                    &details,
                    &request.acceptance,
                )?;
                Link {
                    name: format!("{TEAM}:{item}"),
                    job: String::new(),
                    task: item,
                    met: None,
                }
            }
        };
        Ok(link)
    };
    let mut failed = None;
    for request in noted {
        match ask(request) {
            Ok(link) => added.push(link),
            Err(error) => failed = Some(error),
        }
    }
    if added.is_empty()
        && let Some(error) = failed
    {
        return Err(error);
    }
    dir.queue().update(id, |t| {
        t.status = Status::Open;
        t.result.clear();
        t.requests += added.len() as u32;
        t.after.extend(added.clone());
        t.handoff = "An earlier session of this task asked other queues for work and stopped to wait for it. That work is done now: see what it came to below, and go on from what is already changed.".to_string();
        Ok(())
    })?;
    Ok(true)
}

/// The job of a queue that takes a request: a running one, else one that waits for tasks, else a new one
/// for requests.
pub(crate) fn target_job(home: &Home, name: &str, folder: &Path, own: &str) -> Result<JobDir> {
    let jobs: Vec<(JobDir, store::Job)> = jobs_of(home, folder)?
        .into_iter()
        .filter(|(dir, _)| dir.id != own)
        .collect();
    let running = jobs.iter().rev().find(|(dir, _)| dir.is_running());
    let standing = || jobs.iter().rev().find(|(_, job)| job.standing.is_some());
    if let Some((dir, _)) = running.or_else(standing) {
        return Ok(dir.clone());
    }
    let base = format!("{name}-inbox");
    let mut id = base.clone();
    for number in 2.. {
        if !home.has_job(&id)? {
            break;
        }
        id = format!("{base}-{number}");
    }
    standing_job(
        home,
        folder,
        &id,
        &format!("Requests to {name}"),
        "Do the work that other queues ask this one for, one task at a time.",
    )
}

/// Makes a job that waits for tasks, with none yet.
pub fn standing_job(
    home: &Home,
    folder: &Path,
    id: &str,
    title: &str,
    goal: &str,
) -> Result<JobDir> {
    let plan = serde_json::json!({
        "id": id,
        "title": title,
        "goal": goal,
        "acceptance": "Each task is done as its own text says.",
        "standing": {},
        "tasks": []
    });
    let scratch = home.root().join("temp");
    std::fs::create_dir_all(&scratch)?;
    let file = scratch.join(format!("{id}.json"));
    store::write_json(&file, &plan)?;
    let made = crate::cli::create_job(home, &file, folder);
    let _ = std::fs::remove_file(&file);
    made
}

/// A sentence for the prompt about work that another queue did for a task.
pub fn describe(link: &Link, met: &Met) -> String {
    let mut text = format!("- **{}** {}", link.name, met.title);
    if !met.result.trim().is_empty() {
        text.push_str(&format!(": {}", met.result.trim()));
    }
    if let Some(number) = met.changelist {
        let pending = if met.delivery == Delivery::Changelist {
            ", which is **pending, not submitted**"
        } else {
            ""
        };
        text.push_str(&format!(
            "\n  Perforce changelist {number}{pending}. `p4 describe -s {number}` lists its files; `p4 print -o <file> <depot file>@={number}` or `@{number}` reads one without touching a workspace."
        ));
    }
    if !met.folder.is_empty() {
        text.push_str(&format!(
            "\n  Its project folder, to read only: `{}`.",
            met.folder
        ));
    }
    text
}
