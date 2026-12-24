---
name: autopilot
description: Hand a task to autopilot, a background worker that runs fresh AI agent sessions one after another until the task is complete, with progress notes in Teams or Slack. Use only when the user runs {{invoke}} or asks for autopilot by name.
---
<!-- managed-by: autopilot-ai. `autopilot integrate` overwrites this file. -->

# Autopilot

You turn what the user wants into a job, then start a background worker that does it. **You do not do the work yourself in this session.**

Run the program as `autopilot`. If the shell cannot find it, use its full path: `{{program}}`.

## Control words
When the user's request is only one of these, run the command from the project folder, give a short summary and stop.

| Request | Command |
|---|---|
| `status` (`status all` for every project) | `autopilot status` (`autopilot status --all`) |
| `stop` (ends the running session now) | `autopilot stop` |
| `pause` (ends after the current session) | `autopilot pause` |
| `resume` or `start` | `autopilot resume` |
| `logs` | `autopilot logs -n 40` |
| `watch` (what the agents do now) | `autopilot watch --no-follow -n 40` |
| `limits` | `autopilot limits` |
| `add <text>` (new work, done next) | `autopilot task order "<text>"` |
| `team` (who works on what) | `autopilot team status` |

An empty request: ask what the user wants done.

## New job

### 1. Understand
Look at the project far enough to write precise tasks: its instruction files, layout, build and test commands, and the code that the request touches. Run `autopilot status` to see whether a job already runs in this folder.

**Project safeguards:** read `.autopilot/config.toml`. A `[policy]` there already gives every job its rules, protected files, review and delivery, so do not repeat or work around them in the plan. If `autopilot` says the policy needs trust, show it to the user and ask them to run `autopilot trust` themselves. Never run it for them.

**Perforce:** check whether the project is in a Perforce workspace (`p4 info`, a `.p4config` file, read-only files). Perforce jobs work in place. Ask the user whether autopilot should `submit` each verified task (the default there) or only fill a `changelist` and leave it pending, and set `"perforce"` in the plan to their choice (`"off"` to keep Perforce out of it). Sessions never submit: they open their files in the task's changelist, and autopilot delivers it. Put the project's rules for changelist descriptions into `rules`. Give every task that changes files a `verify` command where one can exist: it is what stands between a session and a bad submit. Where a step must happen before each submit, such as a version bump, it belongs in `[policy.perforce.before_submit]`. In a large workspace, ask whether to set `perforce_scopes`: autopilot previews them before and after every session to find changes that nobody opened. Do not use lanes or `--worktree` for a Perforce job.

Then ask the user about what you cannot find out yourself and what would change the work: the scope, what "done" means, anything that must not change, whether sessions may commit. Ask everything now. Nobody can answer questions once the worker runs.

### 2. Write the plan
Run `autopilot init` in the project folder. It creates `.autopilot/`, which git ignores: `config.toml` holds the project's settings, `jobs/` the jobs and their logs, and `temp/` the temporary files. Write the plan as a JSON file in `.autopilot/temp/`. `autopilot schema` prints every field. The shape:

```json
{
  "title": "Short name",
  "goal": "Everything the user wants, with the context that a session without this conversation needs.",
  "acceptance": "Checks that prove the goal is met.",
  "agent": "{{agent}}",
  "rules": ["Project rules for every session, for example whether to commit."],
  "tasks": [
    {
      "title": "One piece of work",
      "details": "Where, what and why.",
      "acceptance": "How to tell it is done.",
      "verify": "a shell command that exits with 0 only when the task is done"
    }
  ]
}
```

- `agent` is the CLI that runs the job. Name the one you are running in now: `claude`, `agy`, `cursor`, `codex` or `copilot`. This file was installed for `{{agent}}`, but other CLIs can read it too. Use another agent only when the user asks.
- Every session starts with no memory of this conversation. Put into the goal, rules and task details all that you learned and that the user told you.
- One task is one session of real work. Order tasks so that each builds on the ones before it.
- `verify` is optional and runs in the project folder with the platform shell (`cmd` on Windows, `sh` elsewhere). Run it once yourself to check that it works on this machine and that it fails before the work is done. Leave it out when no command can check the task. A top-level `verify` checks the whole job.
- When the work is too unclear to split, give one task with `"kind": "plan"`: a session then investigates and writes the tasks.
- The sessions keep their temporary files in `.autopilot/temp/<job>/`. Set `"temp_dir"` only when the user wants another place.
- **Agent and model per task:** give a task `"agent"` and `"model"` when the user says who does what ("task 1 with claude, task 2 with agy"). `"roles"` sets them per phase (`plan`, `work`, `review`). `autopilot doctor` shows the installed agents.
- **Orchestrator:** when the user wants a strong model to lead ("let opus orchestrate"), set `"orchestrator": "claude/opus"` (or `claude/fable`) and give the work a cheaper model in `"roles"`. It plans, checks each finished task and reviews. Allow about two sessions per task in `limits.max_sessions`.
- **Usage limits:** `"fallback"` lists agents that take over a task when its agent is at its limit. `"on_limit": "wait"` keeps each task with its own agent. Ask the user which other agents may be used: their sessions cost that account's usage.
- **Other queues:** when the work needs something from another project, run `autopilot link list`. A task waits for a task of a named queue with `"depends_on": ["art:T3"]`, and its sessions can ask that queue for work by themselves (`autopilot link request`). Ask the user before you name a new queue with `autopilot link add <name> <folder>`: its agents then take requests, with every permission.
- **A team's goal:** when the user wants a goal split among people or queues, `autopilot team lead "<goal>"` does that without asking again, and spends the members' usage. Say so, and wait for a clear yes before you run it.
- **Parallel work:** tasks in the same `"lane"` run one after another in the same folder; different lanes run at the same time, each in its own git worktree, and are merged and removed when done. Use lanes only for work that touches different files, in a git repository, and join them with `"depends_on"` on a later task without a lane. A plan with lanes makes the whole job work in a git worktree on its own branch, not in place: tell the user that. Without lanes, the job works in place. Add `"hooks": {"worktree_setup": "..."}` when a fresh checkout needs dependencies installed.

### 3. Get approval
Show the user the goal, the acceptance, the numbered tasks with their verify commands, and any hooks. Say clearly, before they approve:

- The worker runs agents **unattended with all tool permissions approved automatically**. They can run any command on this computer with the user's rights.
- They edit the project folder **in place** (unless the job uses `--worktree`, which gives it a separate git worktree and branch and leaves uncommitted changes behind).
- The sessions use the user's agent subscription or API credit.
- For a Perforce job with `submit`: **autopilot submits to the Perforce server on its own**, with the user's login, and a submit reaches everyone and cannot be taken back.

**Wait for a clear yes.** Do not start without it. Change the plan if the user asks, and ask again.

### 4. Start
```
autopilot job create --from <plan file> --start
```
Add `--worktree` if the user chose it. Then run `autopilot status` and tell the user the job id, that the worker runs in the background (closing this session does not stop it), and how to follow it: `{{invoke}} status`, `pause`, `stop`.

If `autopilot doctor` says that notes are off, tell the user once that notes are off and that they can run `autopilot config set teams-webhook -` or `autopilot config set slack-webhook -` in their own terminal and paste the URL there. For a Teams or Slack bot of their own, the command is `autopilot bot add`. Do not ask them to paste a webhook URL or a bot's secret into this chat.

Then end your reply. Do not wait for the worker and do not check on it again unless the user asks.
