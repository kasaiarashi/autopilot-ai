# autopilot

Hand a task to your AI coding agent and walk away. `autopilot` runs fresh agent sessions one after another in the background until the goal is met, and posts progress to Microsoft Teams or Slack.

```
/autopilot add CSV export to the report page, with tests
```

The session you are in asks what it needs to know, writes the tasks, shows them to you and, after your yes, starts the worker. You can then close it.

> **Warning:** the worker runs agents **unattended with every tool permission approved automatically**. They can run any command on your computer with your rights, and by default they edit your project folder in place. Use it only on projects and machines where you accept that.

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
3. The session reports with `autopilot task done`, `block` or `add`.
4. If a task has a **verify** command, the worker runs it. A failure opens the task again with the output attached. After 3 failed attempts the task is blocked and you are told.
5. When the queue is empty, a **review session** checks the goal. It adds tasks or completes the job.

The job ends as **completed**, **needs input** (only you can unblock what is left), **failed** (a limit was reached), **paused** or **stopped**. Limits on sessions, hours, review rounds and sessions without progress keep it from running forever.

At a **usage limit** the worker switches to a fallback agent, or waits for the reset time.

## Commands

| Command | Purpose |
|---|---|
| `autopilot job create --from plan.json [--start] [--worktree]` | Create a job. `autopilot schema` prints an example plan. |
| `autopilot status [--all]` | How far the job is. |
| `autopilot logs [-f]` | The worker log. |
| `autopilot pause` / `resume` | Stop after the current session, and go on. |
| `autopilot stop` | End the worker and its session now. |
| `autopilot task order "also update the docs"` | Add work that runs next. |
| `autopilot task list` / `add` / `reopen <id>` | Manage the queue. |
| `autopilot start [job]` / `run [job]` | Start in the background, or run in this terminal. |

Commands without a job id use the newest job of the current folder. The same words work in chat: `/autopilot status`, `/autopilot pause`, `/autopilot add ...`.

## Plan file

Beyond the title, goal, acceptance and tasks, a plan can set:

- `agent`, `model`, and `roles` for a different agent or model to `plan`, `work` and `review`.
- `fallback`: agents that take over at a usage limit.
- `rules`: instructions for every session. By default sessions do not commit or push, and do not discard changes they did not make. These are instructions to the agent, not a sandbox.
- `verify`: a command that must pass before the job is complete.
- `limits`: `max_sessions`, `max_hours`, `session_minutes`, `max_attempts`, `max_review_rounds`, `max_no_progress`, `verify_minutes`.
- `hooks`: `before_session`, `after_task` and `after_job` shell commands, for example for Perforce or deployment steps. A failing `before_session` hook ends the job.
- Task `kind`: `work` (default), `plan` (investigate and write tasks) or `command` (a shell command the worker runs without an agent).

Verify commands, command tasks and hooks run with `cmd` on Windows and `sh` elsewhere.

`--worktree` makes the job work in a new git worktree on the branch `autopilot/<job>` and commit there. Uncommitted changes are not carried over. Without it, one worker at a time can run in a folder.

## Teams and Slack

Notes go out when a job starts, finishes, pauses or fails, when a task is done or blocked, at usage limits, and every 30 minutes while a session runs. They are one-way.

- **Teams:** in the channel, open **…** → **Workflows** and create a flow from the template *Send webhook alerts to a channel*. Copy its URL.
- **Slack:** create an app with [incoming webhooks](https://api.slack.com/messaging/webhooks) and copy the URL.

```sh
autopilot config set teams-webhook -     # paste the URL, press Enter
autopilot config set slack-webhook -
autopilot config set heartbeat-minutes 15
autopilot notify test
```

`AUTOPILOT_TEAMS_WEBHOOK` and `AUTOPILOT_SLACK_WEBHOOK` override the config file. The worker keeps the URLs out of job folders and logs and removes these variables from agent sessions. An agent with full permissions can still read your files, including `config.toml`.

Notes contain task titles, results and short error output. Do not point them at a channel that must not see these.

## Files

Everything is in `~/.autopilot/` (or `AUTOPILOT_HOME`), outside your project: `config.toml` and one folder per job under `jobs/`, with the tasks, notes, prompts and session logs.

A worker does not restart after a reboot. Run `autopilot resume`.

## Build from source

```sh
cargo build --release
cargo test
```

A tag such as `v0.1.0` that matches `Cargo.toml` builds Windows, Linux and macOS binaries (x86_64 and arm64) and publishes them as a GitHub Release.

## License

MIT
