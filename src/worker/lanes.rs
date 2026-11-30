//! The worktrees of a job. The main lane works in the project folder or in the job's worktree. Each side
//! lane has one worktree that all its tasks reuse. When its tasks are done, the lane is merged into the
//! job branch and its worktree and branch are removed.

use super::process::End;
use super::session::{Place, Shared};
use crate::git;
use crate::notify::Level;
use crate::store::{Job, JobState, LaneState, NewTask, Status, Task, Worktree, is_waiting};
use anyhow::{Context, Result, bail};
use std::path::PathBuf;

fn worktree(job: &Job) -> Result<&Worktree> {
    job.worktree.as_ref().context(
        "this job has no git worktree, so it cannot run lanes (create the job again with --worktree)",
    )
}

/// The folder of a side lane's worktree: beside the job's worktree.
fn lane_root(shared: &Shared, tree: &Worktree, lane: &str) -> PathBuf {
    let mut name = tree
        .root
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| shared.job.id.clone().into());
    name.push(format!("--{lane}"));
    tree.root.with_file_name(name)
}

fn setup(shared: &Shared, place: &Place) -> Result<()> {
    let Some(hook) = &shared.job.hooks.worktree_setup else {
        return Ok(());
    };
    let (end, output) = shared.run_shell("worktree_setup", hook, place, None)?;
    if !end.succeeded() && end != End::Interrupted {
        bail!(
            "the worktree_setup hook failed ({}): {output}",
            end.describe()
        );
    }
    Ok(())
}

/// Makes sure that the job's own worktree exists. It is removed when a job completes, and comes back from
/// the branch when the job gets more work.
pub fn ensure_base(shared: &Shared, number: u32) -> Result<()> {
    let Some(tree) = &shared.job.worktree else {
        return Ok(());
    };
    if tree.root.exists() {
        return Ok(());
    }
    {
        let _guard = shared.git.lock();
        git::add_worktree(&tree.repo, &tree.root, &tree.branch, "HEAD")?;
    }
    shared.log(&format!(
        "worktree of the job: {} on {}",
        tree.root.display(),
        tree.branch
    ));
    setup(
        shared,
        &Place {
            number,
            lane: String::new(),
            folder: shared.job.workdir.clone(),
        },
    )
}

/// The folder that a lane works in, creating its worktree on first use. Also returns a note for the
/// session when the lane could not take in new work of the main lane by itself.
pub fn folder(
    shared: &Shared,
    state: &mut JobState,
    lane: &str,
    number: u32,
) -> Result<(PathBuf, String)> {
    if lane.is_empty() {
        return Ok((shared.job.workdir.clone(), String::new()));
    }
    let tree = worktree(&shared.job)?;
    // Not `autopilot/<job>/<lane>`: git cannot have a branch inside a branch name.
    let known = state.lanes.get(lane).cloned().unwrap_or_else(|| LaneState {
        root: lane_root(shared, tree, lane),
        branch: format!("{}--{lane}", tree.branch),
        conflict_task: None,
    });
    let folder = known.root.join(&tree.subdir);
    if !known.root.exists() {
        {
            let _guard = shared.git.lock();
            git::add_worktree(&tree.repo, &known.root, &known.branch, &tree.branch)?;
        }
        shared.log(&format!(
            "worktree of lane {lane}: {} on {}",
            known.root.display(),
            known.branch
        ));
        state.lanes.insert(lane.to_string(), known);
        setup(
            shared,
            &Place {
                number,
                lane: lane.to_string(),
                folder: folder.clone(),
            },
        )?;
        return Ok((folder, String::new()));
    }
    state.lanes.insert(lane.to_string(), known);
    // Takes in what the main lane finished since. Uncommitted work of an unfinished task stays as it is.
    let _guard = shared.git.lock();
    let behind = !git::succeeds(
        &folder,
        &["merge-base", "--is-ancestor", &tree.branch, "HEAD"],
    );
    if behind
        && let Err(reason) = git::merge(
            &folder,
            &tree.branch,
            &format!("Merge {} into lane {lane}", tree.branch),
        )?
    {
        let note = format!(
            "The branch `{}` has new work that could not be merged into this lane automatically:\n{reason}\nMerge it yourself if your task needs it.",
            tree.branch
        );
        return Ok((folder, note));
    }
    Ok((folder, String::new()))
}

/// True when every task of the lane is done.
fn finished(tasks: &[Task], lane: &str) -> bool {
    let mut of_lane = tasks.iter().filter(|t| t.lane == lane).peekable();
    of_lane.peek().is_some() && of_lane.all(|t| t.status == Status::Done)
}

fn remove_lane(shared: &Shared, state: &mut JobState, lane: &str) -> Result<()> {
    let tree = worktree(&shared.job)?;
    let Some(known) = state.lanes.get(lane) else {
        return Ok(());
    };
    let _guard = shared.git.lock();
    match git::remove_worktree(&tree.repo, &known.root) {
        // The merged branch goes too; git refuses to delete a branch that is not merged.
        Ok(()) => {
            if let Err(error) = git::delete_merged_branch(&shared.job.workdir, &known.branch) {
                shared.log(&format!("lane {lane}: its branch stays: {error:#}"));
            }
        }
        // A program that still holds a file keeps the folder. `autopilot clean` removes it later.
        Err(error) => shared.log(&format!("lane {lane}: its worktree stays: {error:#}")),
    }
    state.lanes.remove(lane);
    shared.log(&format!("lane {lane}: merged and cleaned up"));
    Ok(())
}

/// Merges the finished side lanes into the job branch. Call it only while no session works in the main
/// lane. Returns the number of lanes that changed state.
pub fn integrate(shared: &Shared, state: &mut JobState, busy: &[String]) -> Result<usize> {
    let Some(tree) = &shared.job.worktree else {
        return Ok(0);
    };
    let tasks = shared.dir.queue().tasks()?;
    let mut changed = 0;
    for lane in state.lanes.keys().cloned().collect::<Vec<_>>() {
        if busy.contains(&lane) || !finished(&tasks, &lane) {
            continue;
        }
        let known = state.lanes[&lane].clone();
        if let Some(id) = &known.conflict_task {
            // The resolve task runs in the main lane; the lane is done with when its branch is in.
            let resolved = tasks
                .iter()
                .any(|t| &t.id == id && t.status == Status::Done)
                && git::contains(&shared.job.workdir, &known.branch);
            if resolved {
                remove_lane(shared, state, &lane)?;
                changed += 1;
            }
            continue;
        }
        let merged = {
            let _guard = shared.git.lock();
            if known.root.exists() {
                git::commit_all(&known.root, &format!("Lane {lane}: remaining changes"))?;
            }
            git::commit_all(&shared.job.workdir, "Main lane: work in progress")?;
            git::merge(
                &shared.job.workdir,
                &known.branch,
                &format!("Merge lane {lane}"),
            )?
        };
        changed += 1;
        match merged {
            Ok(()) => remove_lane(shared, state, &lane)?,
            Err(reason) => {
                let branch = &known.branch;
                let task = shared.dir.queue().add(NewTask {
                    title: format!("Merge lane {lane}"),
                    priority: true,
                    details: format!(
                        "The work of lane '{lane}' could not be merged into `{}`:\n{reason}\nRun `git merge {branch}`, resolve every conflict so that both sides keep their purpose, and commit the merge yourself. This task is the exception to the rule about commits.",
                        tree.branch
                    ),
                    acceptance: format!(
                        "The branch {branch} is merged and committed, with no conflict markers left."
                    ),
                    verify: Some(format!("git merge-base --is-ancestor {branch} HEAD")),
                    ..Default::default()
                })?;
                shared.log(&format!(
                    "lane {lane}: merge conflict, task {} added",
                    task.id
                ));
                shared.notify(
                    Level::Warning,
                    &format!("lane {lane} has a merge conflict"),
                    vec![format!("Task {} resolves it.", task.id), reason],
                );
                if let Some(entry) = state.lanes.get_mut(&lane) {
                    entry.conflict_task = Some(task.id);
                }
            }
        }
    }
    Ok(changed)
}

/// Lanes whose work has not reached the job branch, as text for the user.
pub fn unmerged(state: &JobState) -> Vec<String> {
    state
        .lanes
        .iter()
        .map(|(lane, known)| {
            format!(
                "lane {lane} is not merged: branch {} in {}",
                known.branch,
                known.root.display()
            )
        })
        .collect()
}

/// Ends the worktree of a completed job. The branch stays: it holds the result. Returns what to tell the
/// user.
pub fn close(shared: &Shared, state: &mut JobState) -> Result<Vec<String>> {
    let Some(tree) = &shared.job.worktree else {
        return Ok(Vec::new());
    };
    // Lanes without work left can exist when their tasks were removed by hand.
    let tasks = shared.dir.queue().tasks()?;
    for lane in state.lanes.keys().cloned().collect::<Vec<_>>() {
        if !tasks.iter().any(|t| t.lane == lane && is_waiting(t)) {
            let known = &state.lanes[&lane];
            if git::contains(&shared.job.workdir, &known.branch) {
                remove_lane(shared, state, &lane)?;
            }
        }
    }
    let mut lines = vec![format!(
        "The work is on the branch {} of {}. To take it over: git merge {}",
        tree.branch,
        tree.repo.display(),
        tree.branch
    )];
    lines.extend(unmerged(state));
    if !tree.root.exists() {
        return Ok(lines);
    }
    let _guard = shared.git.lock();
    git::commit_all(&shared.job.workdir, "Final changes")?;
    if tree.keep {
        lines.push(format!("The worktree stays at {}", tree.root.display()));
    } else if let Err(error) = git::remove_worktree(&tree.repo, &tree.root) {
        shared.log(&format!("the job's worktree stays: {error:#}"));
    } else {
        shared.log("the job's worktree is cleaned up");
    }
    Ok(lines)
}

/// The place of the main lane, for job-wide commands.
pub fn main_place(job: &Job, number: u32) -> Place {
    Place {
        number,
        lane: String::new(),
        folder: job.workdir.clone(),
    }
}
