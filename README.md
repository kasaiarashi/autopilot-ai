# autopilot

Hand a task to your AI coding agent and walk away. `autopilot` runs fresh agent sessions in the background, one after another or in parallel, until the goal is met, and posts progress to Microsoft Teams, Slack or ntfy.

```
/autopilot add CSV export to the report page, with tests
```

The session you are in asks what it needs to know, writes the tasks, shows them to you and, after your yes, starts the worker. You can then close it.

> **Warning:** the worker runs agents **unattended with every tool permission approved automatically**. They can run any command on your computer with your rights, and by default they edit your project folder in place. In a Perforce workspace they also **submit** by default. Use it only on projects and machines where you accept that.

## Install

Windows (PowerShell):

```powershell
irm https://github.com/kasaiarashi/autopilot-ai/releases/latest/download/install.ps1 | iex
```

Linux and macOS:

```sh
curl -fsSL https://github.com/kasaiarashi/autopilot-ai/releases/latest/download/install.sh | sh
```

The installer downloads the binary for your system, checks its SHA-256 checksum, installs it for your user only, adds it to your `PATH` and installs the `/autopilot` skill into the agent CLIs it finds. The comments at the top of each script list its options. Then run:

```
autopilot doctor
```

You need at least one supported agent CLI, installed and signed in.

## Supported agents

| Name | CLI | Run the skill with | State |
|---|---|---|---|
| `claude` | Claude Code | `/autopilot` | Worker and skill run for real on Windows |
| `agy` | Antigravity CLI | `/autopilot` | Worker and skill run for real on Windows |
| `cursor` | Cursor CLI | `/autopilot` | Worker and skill run for real on Windows |
| `codex` | OpenAI Codex CLI | `$autopilot` | Experimental: from documentation, never run |
| `copilot` | GitHub Copilot CLI | `/autopilot` | Experimental: from documentation, never run |

Install or remove the skill yourself with `autopilot integrate [names] [--uninstall]`.

### Any other agent

Describe it in `~/.autopilot/config.toml`. The same table changes a built-in agent.

```toml
[agents.myagent]
commands = ["myagent"]
args = ["--headless", "--yes", "{prompt}"]   # also {job_dir} and {workdir}
model_args = ["--model", "{model}"]

[agents.claude]
extra_args = ["--effort", "high"]
```

The agent must be able to read a file and run shell commands without asking.

## How it works

1. A **job** has a goal, an acceptance text and a queue of **tasks**.
2. The worker gives each task to a fresh agent session, with the goal, the task and shared notes.
3. The session reports with `autopilot task done`, `block` or `add`. It can report only its own task.
4. A report is only a claim: the task shows as **reported** until the worker has checked it. If the worker dies first, the task runs again. If a task has a **verify** command, the worker runs it. A failure opens the task again with the output attached. After 3 failed attempts the task is blocked and you are told.
5. When nothing is waiting, a **review session** checks the goal. It adds tasks or completes the job.

The job ends as **completed**, **needs input** (only you can unblock what is left), **failed** (a limit was reached), **paused** or **stopped**. Limits on sessions, hours, review rounds and sessions without progress keep it from running forever.

You can run one job per project at the same time, in as many projects as you like. `autopilot status --all` lists them.

## Agent and model per task

Each task can name its own agent and model:

```json
{ "title": "Write the API", "agent": "claude", "model": "opus" },
{ "title": "Write the docs", "agent": "agy" }
```

Change it later with `autopilot task set T2 --agent cursor`.

## Parallel work

Tasks run in **lanes**. Tasks of one lane run one after another and **share one folder**. Different lanes run **at the same time**, each in its own git worktree.

```json
"tasks": [
  { "id": "T1", "title": "API", "lane": "api", "agent": "claude" },
  { "id": "T2", "title": "UI",  "lane": "ui",  "agent": "agy" },
  { "id": "T3", "title": "Connect them", "depends_on": ["T1", "T2"] }
]
```

- Tasks without a lane form the main lane.
- A plan with lanes needs a git repository. The whole job then works in its own worktree on the branch `autopilot/<job>`, so your checkout is never merged into. Uncommitted changes are not carried over.
- The worker commits after each task. When all tasks of a lane are done, it merges the lane into the job branch and **removes the lane's worktree and branch**. A merge conflict becomes a task that an agent resolves.
- When the job is complete, its worktree is removed. The branch stays: `git merge autopilot/<job>` takes the work over.
- A lane with a blocked task is not merged, and its worktree stays so that nothing is lost.
- `limits.max_parallel` (default 4) caps the sessions that run at once. The hook `worktree_setup` runs in each new worktree.

Without lanes (and without `--worktree`) a job works **in place**.

## Usage limits

The worker reads a limit from the agent's stream (Claude Code reports it with its reset time) or from its error output. Then:

- the limit is **recorded for all jobs**, so no other job tries that agent;
- the task **moves to the next fallback agent**, which is told to check the partial work;
- without a free fallback, or with `"on_limit": "wait"`, the work waits until the reset.

A refused session costs no attempt. Set fallbacks per job (`"fallback"`) or for all jobs:

```sh
autopilot config set fallback-agents agy,cursor
autopilot limits               # who is limited, until when
autopilot limits clear claude  # your quota came back early
```

Custom agents can add their own patterns with `limit_patterns = ["regex"]`.

## Watching

```sh
autopilot status           # progress, who works on what, the latest output
autopilot status --watch   # the same, refreshed
autopilot watch            # follow what the agents do, as it happens
autopilot watch --task T2  # the last session of one task
autopilot logs -f          # what the worker does
```

Every session writes a readable transcript to `logs/session-NNNN.log` in the job folder: what the agent says, the tools it calls and the start of their results. Live output works with `claude`, `agy` and `cursor`; other agents are shown as they print. Colors are left out in pipes and with `NO_COLOR`.

## Perforce

In a Perforce workspace, a job works in place and **the agents run the `p4` commands themselves**: they open their files in the task's changelist, verify, sync, resolve and **submit**.

| `perforce` | What a session does |
|---|---|
| `submit` (default in a workspace) | Submits each task's changelist once its work is verified. |
| `changelist` | Leaves each changelist pending for you to review and submit. |
| `off` | Does not use Perforce. |

Set it in the plan, with `job create --perforce changelist`, or with `autopilot config set perforce changelist [--project]`.

**Files go into the task's changelist as they change**, so nothing has to be collected later and nothing lands in your default changelist:

- **Claude Code** gets hooks for each session. Before its file tools write a file, the file is opened in the task's changelist; a new file is added right after.
- **Shell commands, scripts and other agents** use `autopilot p4 edit`, `add`, `delete` and `move`. Sessions are told to open a file before they change it.
- A file is **refused** when it may hold someone else's work: it is open in another changelist, it was changed or deleted without being opened, or Perforce does not know it and it is older than the session. An outdated locked binary is synced safely before it is opened.
- With Claude Code, shell commands that would lose work or fill the default changelist are refused too: a plain or forced `p4 sync`, `p4 clean`, `p4 edit` without the task's changelist, `cbt submit` and the like.
- Review sessions have no changelist, so they can open nothing.

**Warning:** where text files have the Perforce type `text+w`, a plain `p4 sync` can silently overwrite a change that was never opened, even with `noclobber` (seen on a 2025.2 test server with default settings). `p4 sync -s` kept such changes there.

Limits of this:

- The check of shell commands only catches mistakes. A script or tool can still change files, and **autopilot does not yet look for changes that were never opened.**
- Claude Code runs a tool when its hook times out. A hook that crashes or is missing refuses the tool.
- Tools that write files in other ways, such as MCP servers, are not covered.
- For a file that Perforce does not know, "older than the session" goes by its time of last change.

An agent of your own that reads Claude Code's settings format can take the hooks with `hook_args = ["--settings", "{settings}"]`.

Safeguards:

- **The worker creates each task's changelist**, empty. The usual `p4 change -o | p4 change -i` would move every file of your default changelist into it.
- The session gets the list of files that were open before it started, and rules that forbid reverting, cleaning or submitting anything but its own changelist.
- The worker asks the server whether the reported changelist is really submitted (or pending), and whether it belongs to the task. **If it holds a file that was open before the session, the task is blocked and you are alerted.** In `submit` mode that check comes after the submit: it tells you, it cannot take it back. The rules are instructions to an agent with full permissions, not a sandbox. Use `changelist` if you want to look first.
- A task's `verify` command is your best guard: sessions are told to run it before they submit.

Lanes and `--worktree` use git worktrees, so Perforce jobs cannot use them. Log in with `p4 login` before you start; sessions never try to log in.

## Safeguards

A project can hold every job to its own rules with a `[policy]` in `.autopilot/config.toml`:

```toml
[policy]
rules = ["Do not commit."]                      # told to every session
protected = ["AGENTS.md", "docs/rules/**"]      # only a person changes these
env_remove = ["P4*"]                            # taken from every session and command
[policy.env]
P4PORT = "invalid.invalid:1"                    # given to every session and command
[policy.review]
paths = ["server/**"]                           # a change here needs a second agent's approval
prompt = "tools/review.md"                      # what the reviewer rejects
agent = "cursor"                                # default: the review agent
[policy.hooks]
before_session = "..."
deliver = "python tools/deliver.py"             # for example: commit and push
```

- **A policy counts only after `autopilot trust`**, run by you in the project. It can run commands, so a new or changed policy stops the worker until you trust it. Sessions cannot trust one.
- **Protected files** are checked after every session, planning and review sessions too. A task that changed one is not accepted; a review session that changed one ends the job.
- **Review:** after the task's `verify`, a fresh agent gets the difference and must run `autopilot review approve`. No verdict, a rejection, or files that change during the review mean the task is not accepted.
- **Delivery:** `deliver` runs after verify and review. If it fails, the task is not done and the next session gets its output. It finds the task and its files in `$AUTOPILOT_TEMP/deliver-$AUTOPILOT_TASK.json` (`files`, `excluded`, `base`, `title`, `result`). Files that were already modified before the task's first session are listed as `excluded`.

`protected`, `review` and `deliver` need a git repository. These checks stop mistakes; they are not a sandbox. An agent with full permissions can run any command.

## Commands

| Command | Purpose |
|---|---|
| `autopilot init` | Create `.autopilot/` in a project. |
| `autopilot job create --from plan.json [--start] [--worktree]` | Create a job. `autopilot schema` prints an example plan. |
| `autopilot status [--all] [--watch]` | How far the job is. |
| `autopilot watch [--task T2]` / `logs [-f]` | The agents' output / the worker log. |
| `autopilot pause` / `resume` | Stop after the running sessions, and go on. `pause --all` for every job. |
| `autopilot stop [--all]` | End the worker and its sessions now. |
| `autopilot task order "also update the docs"` | Add work that runs next. |
| `autopilot p4 edit` / `add` / `delete` / `move` | For sessions of a Perforce job: open files in the task's changelist. |
| `autopilot task list` / `add` / `set` / `reopen <id>` | Manage the queue. |
| `autopilot limits [clear]` | Usage limits of the agents. |
| `autopilot clean [--dry-run] [--finished]` | Delete old logs, left-over worktrees and old jobs. |
| `autopilot job list` / `remove <id>` | All jobs; delete one. |
| `autopilot start [job]` / `run [job]` | Start in the background, or run in this terminal. |

Commands without a job id use the running or newest job of the current project. The same words work in chat: `/autopilot status`, `/autopilot pause`, `/autopilot add ...`.

## Plan file

Beyond the title, goal, acceptance and tasks, a plan can set:

- `agent`, `model`, and `roles` for a different agent or model to `plan`, `work` and `review`.
- Per task: `agent`, `model`, `lane`, `depends_on` (earlier task ids), `verify`, and `kind`: `work` (default), `plan` (investigate and write tasks) or `command` (a shell command the worker runs without an agent).
- `fallback` and `on_limit` (`reassign` or `wait`).
- `worktree`, `keep_worktree`, `temp_dir`, `perforce`.
- `rules`: instructions for every session. By default sessions do not commit or push (outside Perforce and job worktrees), and do not discard changes they did not make. These are instructions to the agent, not a sandbox.
- `verify`: a command that must pass before the job is complete.
- `limits`: `max_sessions`, `max_hours`, `session_minutes`, `max_attempts`, `max_review_rounds`, `max_no_progress`, `verify_minutes`, `max_parallel`.
- `hooks`: `worktree_setup`, `before_session`, `after_task`, `after_job`. When a `before_session` hook exits with a code other than 0, no agent starts. The worker sends one note with the end of the hook's output and tries again, after 1 minute at first and then after growing delays of up to 30 minutes. Such a try costs no session, attempt or session number. It ends when the hook succeeds, you stop the job, or the job reaches `max_hours`.

Verify commands, command tasks and hooks run with `cmd` on Windows and `sh` elsewhere. Like sessions, they get these variables, with the `[policy]` environment on top:

| Variable | Value |
|---|---|
| `AUTOPILOT_JOB` | The job id |
| `AUTOPILOT_TASK` | The task id. Empty for the review and for job-wide commands |
| `AUTOPILOT_SESSION` | The session number |
| `AUTOPILOT_LANE` | The lane. Empty for the main lane |
| `AUTOPILOT_TEMP` | The job's temp folder, also set as `TEMP`, `TMP` and `TMPDIR` |
| `AUTOPILOT_HOME`, `AUTOPILOT_BIN` | The autopilot home and program |

## Teams, Slack and ntfy

Notes go out when a job starts, finishes, pauses or fails, when a task is done or blocked, at usage limits and merge conflicts, and every 30 minutes while sessions run. They are one-way.

- **Teams:** in the channel, open **…** → **Workflows** and create a flow from the template *Send webhook alerts to a channel*. Copy its URL.
- **Slack:** create an app with [incoming webhooks](https://api.slack.com/messaging/webhooks) and copy the URL.
- **ntfy:** pick a topic name that nobody can guess and subscribe to it in the [ntfy](https://ntfy.sh) app. The setting is the topic URL, such as `https://ntfy.sh/<topic>`; your own server works too.

```sh
autopilot config set teams-webhook -     # paste the URL, press Enter
autopilot config set slack-webhook -
autopilot config set ntfy-url -
autopilot config set ntfy-token -        # only for a protected topic
autopilot config set heartbeat-minutes 15
autopilot notify test
```

`AUTOPILOT_TEAMS_WEBHOOK`, `AUTOPILOT_SLACK_WEBHOOK`, `AUTOPILOT_NTFY_URL` and `AUTOPILOT_NTFY_TOKEN` override the config file. The worker keeps these secrets out of job folders and logs and removes the variables from agent sessions. An agent with full permissions can still read your files, including `config.toml`.

Notes contain task titles, results and short error output. Do not point them at a channel that must not see these. On the public ntfy server, anyone who knows a topic name can read it.

## Files and settings

A project's data is in the project:

```
<project>/.autopilot/
  config.toml      settings of this project
  .gitignore       keeps the whole folder out of git
  jobs/<job>/      tasks.json, notes.md, state, worker.log, logs/
  temp/<job>/      the agents' temporary files, removed when the job completes
```

Sessions are told to put every temporary file in `temp/<job>/`, and it is also their `TEMP` and `TMPDIR`. To use another place: `--temp-dir`, `"temp_dir"` in the plan, or `autopilot config set temp-dir <path> [--project]`.

`~/.autopilot/` (or `AUTOPILOT_HOME`) holds your own `config.toml`, the list of jobs created on this computer, usage limits, locks and git worktrees (`worktree-dir` moves those).

The project's `config.toml` goes over yours. Because it can arrive with a repository, it **cannot define agents or set Teams, Slack or ntfy addresses**, and a job folder that is not on this computer's list is never run. To share the project settings: `git add -f .autopilot/config.toml`.

### Cleanup

Old logs do not pile up. The worker keeps the logs of the last 30 sessions of a job for up to 14 days, caps each transcript at 5 MB (plus one older part), rotates its own log, removes left-over worktrees that hold no uncommitted changes, and deletes completed jobs after 30 days. Branches that are not merged are never deleted.

```sh
autopilot config set keep-sessions 10   # also: log-days, job-days, max-transcript-mb; 0 turns a rule off
autopilot clean --dry-run
```

A worker does not restart after a reboot. Run `autopilot resume`.

## Build from source

```sh
cargo build --release
cargo test
```

The Perforce tests run when `AUTOPILOT_TEST_P4D` names a `p4d` program (and `p4` is on `PATH`). They use a throwaway server over `rsh:`, which opens no port.

A tag such as `v0.1.0` that matches `Cargo.toml` builds Windows, Linux and macOS binaries (x86_64 and arm64) and publishes them as a GitHub Release.

## License

MIT
