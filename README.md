<p align="center">
  <img src="public/Autopilot-Logo.png" alt="autopilot logo" width="160">
</p>

# autopilot

Hand a task to your AI coding agent and walk away. `autopilot` runs fresh agent sessions in the background, one after another or in parallel, until the goal is met, and posts progress to Microsoft Teams, Slack or ntfy.

```
/autopilot add CSV export to the report page, with tests
```

The session you are in asks what it needs to know, writes the tasks, shows them to you and, after your yes, starts the worker. You can then close it.

> **Warning:** the worker runs agents **unattended with every tool permission approved automatically**. They can run any command on your computer with your rights, and by default they edit your project folder in place. In a Perforce workspace autopilot also **submits** their work by default. Use it only on projects and machines where you accept that.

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

## Update

```sh
autopilot update --check   # is there a newer release?
autopilot update           # install the latest one
autopilot config set auto-update true   # or install a newer release by itself, once a day
```

Nothing is replaced unless the download matches its checksum, reports the version asked for, and **can read your settings** (run it in your project folder, so that the project's settings are checked too). `--version v0.2.1` picks a release; `--force` installs the same or an older one. Installed skills are renewed. A running worker (0.7.1 or newer) starts the new version by itself as soon as none of its sessions runs, so no task is interrupted; an older worker needs `autopilot pause`, a wait until it ends, then `autopilot resume`. `AUTOPILOT_RELEASES` names a mirror (`https` only).

Version 0.2.0 has no `update` command: run the installer above once to get a version that has it.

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

## Orchestrator

A strong model can lead while cheaper ones do the work:

```sh
autopilot config set orchestrator claude/opus          # all jobs
autopilot config set orchestrator claude/opus --project # the jobs of this project
autopilot orchestrator claude/fable <job> <job>        # these jobs
autopilot orchestrator off <job>                       # not this one
autopilot config unset orchestrator                    # off again
```

A plan can also say `"orchestrator": "claude/opus"`. The orchestrator then:

- runs the planning sessions, and chooses the agent and model of each task;
- **checks every finished task** in a session of its own (`Check T1`, right behind it): it adds tasks for what is wrong and updates the tasks that wait;
- runs the final review.

Work tasks keep their own agent and model, else those of the job (`"roles": {"work": {"model": "sonnet"}}`). Set those to a cheaper model, or the work runs on your agent's default.

- **It costs about one more session per task**, and these count toward `limits.max_sessions` (50 unless the job says more).
- A check runs after the task is delivered, so a fix is a new task. Tasks of other lanes do not wait for it.
- A worker that already runs takes the setting after `pause` and `resume`.

## Blocked tasks are decided for you

A session blocks a task when it needs a decision or information. Instead of stopping the job with "needs input", autopilot adds a `Decide` task first. A session of another model (the orchestrator if there is one, else the job's planning agent) reads each blocked task, decides as the user would, and opens it again with the decision written into its details (`autopilot task reopen <id> --note "..."`). It leaves a task blocked only when it needs something that only you can give, such as a password or an account. Each task is decided at most twice, so the job cannot loop.

Turn it off with `autopilot config set auto-decide false` (`--project` for one project), or `"auto_decide": false` in a plan. `auto-decide` unset means on.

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

## Team board: one lead, many autopilots

For a team on one git repository with trunk-based development. **One lead assigns tasks; each developer's own autopilot takes its tasks, works on them on their own computer, and puts the result on trunk.** The work runs in parallel, on many computers.

autopilot hosts no server. The board is a file, `board.json`, on a branch of **your own repository** (`autopilot-board`, with no code on it). Whoever can push to the repository can use the board, and every change to it is a push that git refuses if someone else pushed first. So two autopilots can never both claim one task.

```sh
# the lead, once, in the repository
autopilot board init                       # trunk is the branch you are on; `--trunk main` names it
autopilot board assign "Add CSV export" --to ada@example.com --verify "cargo test export"
autopilot board assign "Update the docs" --depends-on B1       # any free autopilot takes it
autopilot board assign --from tasks.json                       # many at once
autopilot board list

# every developer, including the lead, in their own clone
autopilot board work --background          # looks every 30 s, `--slots 2` for two tasks at once
autopilot board stop
```

How a task travels:

1. **Assign.** The lead's agent can run `autopilot board assign` itself, as it would `task add`. `--to` is an email, or `any`. `--depends-on` waits for board tasks to be done; `--priority` goes first.
2. **Claim.** A developer's `board work` finds tasks that are theirs (or `any`) and ready, and claims one by pushing the board. Their email comes from `AUTOPILOT_DEVELOPER_EMAIL`, else `git config user.email`.
3. **Work.** The task goes into a standing job called `board` (with a suffix when another project of this computer has that one) that works in its own git worktree, which starts each task from the newest trunk. It is an ordinary job: `autopilot status`, `watch`, `pause`, notes in Teams, limits and fallback agents all work.
4. **Deliver.** After the task's `verify` passes, the worker commits, rebases onto trunk, runs `verify` again if trunk moved, and pushes to trunk. If someone pushed first, it starts again. If the same files changed on trunk, the open merge goes back to the agent as a failed attempt to resolve.
5. **Report.** `board work` marks the task done on the board, with the commit. A blocked task shows as blocked, with the reason.

The lead can `board release B3 [--to email]` (take a task back from whoever holds it), `board cancel B3`, and `board lead <email>` (let another developer assign). A task that its holder's computer stops working on for 2 hours (no sign of life) is free again if it was for `any`; one for a named person stays theirs until the lead releases it. `board list` shows these as `stale`.

- **Work lands on trunk without a pull request**, after your `verify` and, if you set one, the `[policy]` review of the project. Without a good `verify`, the agents' work is as good as their own checking. Branch protection that forbids direct pushes to trunk stops delivery with a refused push.
- **The lead check is a safeguard, not security.** Git cannot say who changed which line of `board.json`. Autopilots ignore tasks that were not assigned by a lead, but someone who can push the board branch can change it. Restrict that branch in your Git host if that matters.
- **No network:** agents go on with what they have. Their delivery to trunk and their reports are tried again.
- The board job needs a git remote (`--remote` if it is not `origin`) and runs agents with every permission, like any autopilot job.

**When the remote does not answer**, a finished task waits and is delivered later; no attempt is counted. A git command that hangs is ended (10 minutes for `fetch`, `push`, `clone` and `ls-remote`, 60 for the others).

## Linked queues

Two projects (or two jobs of one project) can depend on each other. Name the other project once, then a task waits for one of its tasks, and a session can ask it for work.

```sh
autopilot link add art W:/Art                  # also `link list`, `link remove art`
autopilot task add --title "Use the new tree model" --after art:T3
```

- **References:** `art:T3` (the running job of that project, else the one with work, else the newest), `art:<job>:T3`, or `<job>:T3` for another job of the same project. They work in `--after`, `task set --after`, and a plan's `depends_on`.
- **Waiting:** other tasks of the queue go on. A task counts as done for the other side only when it is delivered and the orchestrator's check and fixes of it are done too. Circles are refused.
- **The other worker** is started when it does not run, unless you paused or stopped it.
- **Results:** the waiting task is told what the other one reported, its changelist or commit, and where its project is. autopilot syncs nothing for it: in Perforce it reads files of another workspace with `p4 print`.
- **A cancelled task** (or a removed job) blocks what waits for it, and the usual decide step rewrites or cancels that task.
- **Requests:** a session runs `autopilot link request art --title "..." --details "..."`. The task goes to the running job of `art`, else to a standing one, else to a new `art-inbox` job. The asking task runs again when it is done. At most 3 per task, and never back to a project that asked for it. `link add --no-requests` allows waiting only.
- **One folder, two queues:** linked queues take turns in a shared folder, and let go of it while they only wait.

A request gives the other project's agents work that they do with every permission, under that project's settings (in Perforce by default they **submit**). A job that is run by a version before 0.8.0 takes no links until you `pause` and `resume` it.

## Team across projects and computers

The [team board](#team-board-one-lead-many-autopilots) needs one git repository. This one keeps the board in a repository of its own, so it serves several projects, Perforce ones too.

```sh
autopilot team init <git-url>                  # once, by the lead: an empty repository of the team
autopilot team join <git-url> --queue cherry=W:/Cherry --queue art=W:/Art
autopilot team work --background               # every member; `team stop` ends it
autopilot team lead "Ship the forest level" --acceptance "It loads and passes the tests"
autopilot team status --watch
```

- **The lead is automatic.** `team lead` gives a goal to a session of your orchestrator (else your agent). It writes the tasks, chooses queue and person, orders them, and plans again when tasks end, until it declares the goal met. **Nothing asks you first.** It stops at 50 tasks or 10 rounds; `team lead --stop` ends it sooner. `team assign`, `release` and `cancel` do the same by hand.
- **Without a repository**, `team lead` uses your linked queues on this computer: one lead over Cherry and Art.
- **Work** goes into the queue's running or standing job (such as a long-running queue), and is delivered as that job delivers. A git project with a remote works in a worktree and pushes to the branch it was on when you joined.
- **A quiet or limited member** (no sign of life for 2 hours, or every agent at its limit) loses the task to another member of that queue, also if it was given by name.
- **Collisions** are left to Perforce and git: the board claims tasks, not files.
- **Digest:** the lead's computer posts a summary to your notes channel every 4 hours when something changed (`[team] digest_hours`, 0 for none).

Whoever can push to the board's repository can make members' agents run tasks and `verify` commands with every permission. Keep it private and limited to the team.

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

### API credit first, then your plan

Claude Max, Ultra and Team plans include [monthly API credit](https://platform.claude.com/docs/en/about-claude/api-credits-for-subscribers). Claim it, make an API key in the linked Console organization, and give autopilot the key:

```sh
autopilot config set claude-api-key -                      # paste the key
autopilot config set claude-api-key-command "<command>"    # or: a command that prints it
autopilot config unset claude-api-key                      # off again
```

Wherever a job would run `claude`, it now runs `claude-api` first: Claude Code with that key. When the credit is used up, the work goes to `claude` on your plan's limits, and `claude-api` is tried again a day later (`autopilot limits clear claude-api` tries at once). This also happens with `"on_limit": "wait"`.

- **To never pay extra**, keep auto-reload off in the Console and buy no credits.
- **The sessions can read the key**, as can the commands they run, because it is in their `ANTHROPIC_API_KEY`.
- **Only your own settings** can hold the key. The plain `claude` agent uses your plan only if you have not set `ANTHROPIC_API_KEY` for your whole account.

## Watching

```sh
autopilot status           # progress, who works on what, the latest output
autopilot status --watch   # the same, refreshed (also --live)
autopilot watch            # follow what the agents do, as it happens
autopilot watch --task T2  # the last session of one task
autopilot logs -f          # what the worker does
```

Every session writes a readable transcript to `logs/session-NNNN.log` in the job folder: what the agent says, the tools it calls and the start of their results. Live output works with `claude`, `agy` and `cursor`; other agents are shown as they print. Colors are left out in pipes and with `NO_COLOR`.

## Perforce

In a Perforce workspace, a job works in place. **Each task gets its own numbered changelist before its session starts, every file goes into it as it changes, and autopilot delivers it itself.** Sessions never submit.

| `perforce` | What autopilot does with a task that passed its checks |
|---|---|
| `submit` (default in a workspace) | Submits its changelist. |
| `changelist` | Leaves its changelist pending for you to review and submit. |
| `off` | Does not use Perforce. |

Set it in the plan, with `job create --perforce changelist`, or with `autopilot config set perforce changelist [--project]`.

> **Changed:** until now, sessions ran `p4 sync`, `p4 resolve` and `p4 submit` themselves. Now autopilot does.

### How files get into the changelist

- **The worker creates each task's changelist**, empty. The usual `p4 change -o | p4 change -i` would move every file of your default changelist into it.
- **Claude Code** gets hooks for each session. Before its file tools write a file, the file is opened in the task's changelist; a new file is added right after.
- **Shell commands, scripts and other agents** use `autopilot p4 edit`, `add`, `delete` and `move`. Sessions are told to open a file before they change it.
- A file is **refused** when it may hold someone else's work: it is open in another changelist, it was changed or deleted without being opened, or Perforce does not know it and it is older than the session. An outdated locked binary is synced safely before it is opened.
- With Claude Code, shell commands that would lose work or fill the default changelist are refused too: a plain or forced `p4 sync`, `p4 clean`, `p4 edit` without the task's changelist, `p4 submit`, `cbt submit` and the like.
- Review sessions have no changelist, so they can open nothing.

### When the server is down or the login has expired

The queue keeps working. Sessions get no changelist: before a file is written, autopilot keeps its content, and tasks that depend on an offline task start right away. The worker asks Perforce about once a minute. When it answers, it:

1. checks that each file held the synced revision before the task wrote it, and did not change after the task's session;
2. opens the files in a changelist (tasks that share a file share one changelist);
3. delivers as usual: sync, merge, `verify` again if needed, submit.

A file that already held changes of yours that were not opened, or that is open in another changelist, blocks its task. Nothing of it is submitted, and the message says where the copy from before is.

Know the limits:

- A file that a script changed without `autopilot p4 edit` is found by time when the server is back, and the task's next session has to claim it. A file deleted that way stays for you to open.
- A move made offline is delivered as a delete and an add, so its history is not carried over.
- A review of an offline change sees each file whole, before and after, not a diff.
- Creating a job still needs the server.

`perforce_offline = false` makes the queue wait for the server instead.

**Before the login ends.** From 3 days before, `autopilot status` and `autopilot status --all` say in red when the Perforce login expires. A day before, a running worker sends a note and a desktop pop-up, once for each ticket. With no worker running, nothing is sent. Renew with `p4 login`.

### Changes that nobody opened

Where files are always writable, a script, build or tool can change one without opening it, and Perforce says nothing. So autopilot runs `p4 reconcile -n` (a preview that changes nothing) before and after each session of a task, and before and after command tasks.

- What differed **before** the session is yours. It is never delivered and can never be claimed. If it changes during the session, the worker log says so.
- What is **new** afterwards was missed. The task is not accepted. Its next session takes each file with `autopilot p4 claim --why "..."` or rejects it with `disclaim --why "..."`; both are noted in the job's `p4-<task>.json`. autopilot cannot know who wrote such a file, so **a file that you made during a session shows up too**.
- If the preview fails or times out, nothing is delivered.

The preview reads the whole of each scope. In a large workspace, name what matters and check how long it takes:

```toml
perforce_scopes = ["Source/...", "Content/...", "README.md"]   # default: ["./..."]
perforce_check_seconds = 900
```

A change outside the scopes, or in an ignored file, is not seen.

### How autopilot delivers

After the task's `verify` (and the review of your policy, if it has one), the worker:

1. checks that the changelist still is as the session left it, and holds nothing that was open before the session;
2. closes unchanged files, and writes the description. The session writes it to a file named in its instructions; lines that credit a tool or model are removed;
3. in `submit` mode: syncs **only the files of the changelist**, merges with `p4 resolve -am`, runs `verify` again if that changed anything, and submits. A conflict sends the task back to a session.

A step before each submit, such as a version bump, belongs in the policy. Its files are synced and opened only then, so that a delivery that waits does not keep them from others:

```toml
[policy.perforce.before_submit]
command = "python tools/bump_version.py"
files = ["version.txt"]          # the command must change no others
```

**When a delivery has to wait** (the server is down, a login expired, the `before_submit` command fails), the task shows as `delivering`, its files stay in its changelist, you get one note, and the worker tries again with a growing delay. Other tasks go on, with two limits: deliveries keep the order in which tasks were checked, and a task that needs a file of a waiting changelist waits for it without losing an attempt. The job does not complete before everything is delivered.

When the server is down or needs a login before a session, no agent starts; the worker tries again.

autopilot never moves files to the default changelist and never deletes a changelist that holds files.

### Limits and warnings

- **Where text files have the Perforce type `text+w`, a plain `p4 sync` can silently overwrite a change that was never opened**, even with `noclobber` (seen on a 2025.2 test server with default settings). `p4 sync -s` kept such changes there. autopilot never runs a plain or forced sync.
- `verify` sees your own unfinished files too, so passing it does not prove that the submitted state works by itself.
- An edit that you make to a file **while a session works on that same file** cannot be told apart from the session's.
- The check of shell commands only catches mistakes; the agents have full permissions. Claude Code runs a tool when its hook times out (a hook that crashes or is missing refuses the tool). Tools that write files in other ways, such as MCP servers, get no hook: the check after the session finds what they leave.
- For a file that Perforce does not know, "older than the session" goes by its time of last change.
- Lanes and `--worktree` use git worktrees, so Perforce jobs cannot use them. Log in with `p4 login` before you start; autopilot never tries to log in.

An agent of your own that reads Claude Code's settings format can take the hooks with `hook_args = ["--settings", "{settings}"]`.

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

`protected`, `review` and `deliver` need a git repository or a Perforce job. In a Perforce job, the task's changelist says what changed. These checks stop mistakes; they are not a sandbox. An agent with full permissions can run any command.

## Commands

| Command | Purpose |
|---|---|
| `autopilot init` | Create `.autopilot/` in a project. |
| `autopilot about` | Show the version, the author and the repository link. |
| `autopilot update [--check]` | Install the latest release, or only look for one. |
| `autopilot job create --from plan.json [--start] [--worktree]` | Create a job. `autopilot schema` prints an example plan. |
| `autopilot status [--all] [--watch|--live]` | How far the job is. Tasks are shown in separate sections: being delivered, open in the order they run, blocked, and done with the newest first. A long section shows its first few. |
| `autopilot status --open` / `--blocked` / `--done` | One section in full (they can be combined). |
| `autopilot watch [--task T2]` / `logs [-f]` | The agents' output / the worker log. |
| `autopilot pause` / `resume` | Stop after the running sessions, and go on. `pause --all` for every job. |
| `autopilot stop [--all]` | End the worker and its sessions now. |
| `autopilot task order "also update the docs"` | Add work that runs next; the newest order first. `--id`, `--acceptance`, `--plan`. `--after <id>` runs it right behind that task, when that is done, instead of before all open tasks. |
| `autopilot p4 edit` / `add` / `delete` / `move` | For sessions of a Perforce job: open files in the task's changelist. |
| `autopilot task list` / `add` / `move` / `rename` / `set` / `reopen <id>` | Manage the queue. See [The order of tasks](#the-order-of-tasks). |
| `autopilot task import --from queue.json [--dry-run]` | Take over another loop's queue. The file holds `items` with `id`, `title`, `kind` (`implement`, `plan`, `command`), `status` (`open`, `active`, `done`, `parked`), `owner`, `acceptance`, `result` and `command` (its arguments, after `--command-prefix`). Ids stay. The active item runs first, then the owner's, then the others; parked ones become blocked. |
| `autopilot limits [clear]` | Usage limits of the agents. |
| `autopilot orchestrator <agent[/model]\|off\|default> [jobs]` | Who leads these jobs. See [Orchestrator](#orchestrator). |
| `autopilot clean [--dry-run] [--finished]` | Delete old logs, left-over worktrees and old jobs. |
| `autopilot board init` / `assign` / `list` / `work` | The team board. See [Team board](#team-board-one-lead-many-autopilots). |
| `autopilot link add` / `list` / `remove` / `request` | [Linked queues](#linked-queues). |
| `autopilot team init` / `join` / `work` / `lead` / `status` | A [team across projects and computers](#team-across-projects-and-computers). |
| `autopilot job list` / `remove <id>` | All jobs; delete one. |
| `autopilot start [job]` / `run [job]` | Start in the background, or run in this terminal. |

Commands without a job id use the running or newest job of the current project. The same words work in chat: `/autopilot status`, `/autopilot pause`, `/autopilot add ...`.

## Plan file

Beyond the title, goal, acceptance and tasks, a plan can set:

- `agent`, `model`, and `roles` for a different agent or model to `plan`, `work` and `review`.
- Per task: `agent`, `model`, `lane`, `depends_on` (earlier task ids), `verify`, and `kind`: `work` (default), `plan` (investigate and write tasks) or `command` (a shell command the worker runs without an agent).
- `fallback` and `on_limit` (`reassign` or `wait`).
- `worktree`, `keep_worktree`, `temp_dir`, `perforce`.
- `phase_rules`: more rules for `plan`, `work` or `review` sessions. A rule, here or in `rules`, is a sentence or `{ "file": "docs/rules/work.md" }`. A rule file is read for each session, from the project folder, so a change counts without a new job; while a file is missing, no session starts. `[policy]` takes `rules` and `[policy.phase_rules]` in the same form (`autopilot trust` covers the names of rule files, not what is in them: protect them).
- `roles.<phase>.session_minutes`: how long a session of a phase may take, over `limits.session_minutes`.
- `id`: the id of the job (`job create --id`). A taken id is refused. Task ids of the plan and of `task add --id` are kept and must be unique.
- `standing`: the job waits for new tasks when its queue is empty, and never completes. Waiting starts no session; `task add` and `task order` wake it within seconds. With `"standing": { "review": true }` it reviews the goal each time the queue runs empty after finished work. A blocked task does not end it. `max_no_progress` still does.
- `state_dir`: where jobs, notes and logs are, instead of `.autopilot` (also `job create --state-dir`, or the `state-dir` setting). Temporary files go below it too, unless `temp_dir` says otherwise. A job then writes nothing in `.autopilot`. Your autopilot home still keeps the list of jobs, locks, limits and trust.
- `limits.max_sessions` and `max_hours` can be `"unlimited"`. They count from one start of the worker.
- `rules`: instructions for every session. By default sessions do not commit or push (outside Perforce and job worktrees), and do not discard changes they did not make. These are instructions to the agent, not a sandbox.
- `verify`: a command that must pass before the job is complete.
- `auto_decide`: `false` makes a job with blocked tasks wait for you.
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

### Desktop pop-ups

When a task is blocked, a job needs your input or fails, or an agent reaches a usage limit, the worker also shows a pop-up on the computer where it runs (a Windows toast, a macOS notification, or `notify-send` on Linux). It is on by default and sends nothing anywhere.

```sh
autopilot config set desktop-notifications false   # turn it off
```

`AUTOPILOT_DESKTOP=off` turns it off for one run.

`AUTOPILOT_TEAMS_WEBHOOK`, `AUTOPILOT_SLACK_WEBHOOK`, `AUTOPILOT_NTFY_URL` and `AUTOPILOT_NTFY_TOKEN` override the config file. The worker keeps these secrets out of job folders and logs and removes the variables from agent sessions. An agent with full permissions can still read your files, including `config.toml`.

Notes contain task titles, results and short error output. Do not point them at a channel that must not see these. On the public ntfy server, anyone who knows a topic name can read it.

## Bots

A bot is another way to get the same notes, for a team or company that runs its own Azure Bot or Slack app. For one channel, a webhook above is less work. autopilot hosts no bot: yours talks to Microsoft or Slack straight from your computer.

You set a bot up **once**. Every project can share it, and each can have its own channel, another bot or none:

```sh
autopilot bot add company --type teams --tenant <tenant id> --app-id <app id> --channel "<channel link or id>"
autopilot bot add chat --type slack --channel C0123456789      # both ask for the secret

autopilot bot use company                        # every project shares it
autopilot bot use company --channel "<link>" --project   # this project: same bot, its own channel
autopilot bot use chat --project                 # this project: another bot
autopilot bot use none --project                 # this project: no bot
autopilot bot unset --project                    # this project: back to the shared one

autopilot bot list
autopilot notify test                            # run it in the project folder
```

- **Where it is kept:** bots and all choices are in **your own** config, also those made with `--project`. A project's `config.toml` cannot set or choose a bot. So each person who clones a project makes their own choice.
- **Secrets:** `bot add` reads the secret from standard input. `--secret-command "<command>"` (and `--storage-key-command`) gets it from the output of a command instead, such as `sops decrypt --extract '["bot_secret"]' secrets/bots.enc.yaml` or the command of another secret manager. The command runs where the worker runs, with 30 seconds, and once when the worker starts: restart the worker after a rotation. If it fails, the note says so and shows nothing that the command printed. To keep it out of the config file, use `--secret-env AUTOPILOT_BOT_<NAME>` and set that variable where the worker runs, also for a worker that starts at logon. The name must start with `AUTOPILOT_BOT_`: agent sessions get no such variable. A secret in the config file is hidden by `config show`, but an agent with full permissions can still read the file.
- **With other channels:** a bot adds to the webhooks, ntfy and notify command that are set. It does not replace them, so remove those that would post the same note twice.
- **Limits:** bots do not read replies. A Teams bot can show pictures (below). A Slack bot sends text only; for pictures there, use a notify command.
- A worker that runs reads the settings when it starts: `pause` and `resume` it after a change.

**Setting up a Teams bot** (your organization may need an administrator for these steps):

1. In Azure, create an **Azure Bot** of the type *Single Tenant*, and a client secret for its app registration. Note the tenant id, app id and secret.
2. Under the bot's **Channels**, add **Microsoft Teams**.
3. Run `autopilot bot add`, then `autopilot bot teams-app <name>`. It makes the app file, with the autopilot logo. Teams shows who made the app: give your company with `--developer`, `--website`, `--privacy-url` and `--terms-url` (https addresses). To update an app that Teams has, raise `--version`. In Teams, upload it (**Apps** → **Manage your apps** → **Upload an app**) and add it to each team that gets notes. A bot cannot post to a team that does not have it.
4. In Teams, choose **Get link to channel** and give that link as `--channel`.

The public addresses are used unless you give `--service-url` (such as a regional or government cloud address) or `--login-url`.

**Who sent a note.** Every note says which developer's computer sent it, so that it can be traced back: the name
and the email, as a line at the end (`Sent by Ada Lovelace (ada@example.com)`). They come from the variables
`AUTOPILOT_DEVELOPER_NAME` and `AUTOPILOT_DEVELOPER_EMAIL`, else from `git config user.name` and `user.email` of
the project, else from the sign-in of the Azure CLI. Teams has no field for data of our own in a message, so a
card also holds a hidden element, `autopilot-sender`, with the name, email and computer as JSON, that a program can read
from the message. A Slack bot puts them in the message's `metadata` (`autopilot_note`), a notify command gets them
as `developer` in the note file, and ntfy gets the line at the end.

**Sharing a setup with a team.** A project can keep the setup of its bot in `autopilot-bot.json` in the project
folder. It holds no secret, only the commands that get them:

```json
{
  "bot": { "name": "autopilot", "type": "teams", "tenant": "<tenant id>", "app_id": "<app id>",
           "secret_command": "sops decrypt --extract '[\"bot_secret\"]' \"{folder}/secrets/project.sops.yaml\"" },
  "project": { "channel": "<channel link or id>",
               "storage": { "account": "<account>", "container": "<container>",
                            "key_command": "sops decrypt --extract '[\"storage_key\"]' \"{folder}/secrets/project.sops.yaml\"" } }
}
```

`{folder}` is the project folder of whoever uses the file. When you run `autopilot init` or `autopilot job create` in
that project, or `autopilot bot import autopilot-bot.json`, autopilot shows the channel and **the commands that it
will run**, and asks once. If you say yes, it sets up the bot and the choice for the project in **your own** settings.
With `sops` and a sign-in that opens the secrets, that is all.

- A file that comes with a clone makes autopilot run commands, so it never does this on its own. It remembers the file
  by its hash: the same file you approved is kept in place without a question, a changed file is asked about again, and
  one you turned down is left alone.
- Without a terminal (a script, a session of an agent) nothing is set up, and a line says how to. `bot import --yes`
  skips the question, for a script that you have read.
- Put `autopilot-bot.json` among the files that sessions may not change (`protected` in the policy of the project).

**Pictures in Teams.****Pictures in Teams.** A Teams bot cannot upload files to a channel. So it puts each picture into a **private** Azure Blob container of yours, and the note's card shows it through a link that can only read that picture:

```sh
autopilot bot add company --type teams --tenant <tenant id> --app-id <app id> --channel "<link>" \
  --storage-account <account> --storage-container <container>    # asks for the secret, then the account key
autopilot notify test --picture shot.png
```

- Projects that share a bot can each have their own storage: give the same options to `autopilot bot use <name> --project`. A later `bot use` without them goes back to the bot's storage.
- `--storage-key-env AUTOPILOT_BOT_<NAME>` keeps the account key out of the config file.
- A link works for 30 days (`--link-days`). **Anyone who has the link can see the picture until then.**
- autopilot deletes nothing. To remove old pictures, add a lifecycle rule to the storage account.
- Which pictures go, and how often, is as for a notify command: see `picture_dir`, `picture_hours` and `max_pictures` below. A picture that cannot be uploaded does not keep the note back, and is offered again.

**Setting up a Slack bot:** create a Slack app, give it the bot scope `chat:write`, install it, and use its bot token (`xoxb-...`). Invite it to each channel that gets notes (`/invite @yourbot`). For its picture, upload [the autopilot logo](public/Autopilot-Logo.png) in the app's settings.

## Your own notify command and pictures

```sh
autopilot config set notify-command "python tools/send.py"   # your own settings only
autopilot notify test
```

The command runs for every note, in the project folder, with `AUTOPILOT_NOTE_FILE` naming a JSON file: `level`, `title`, `lines`, `pictures` (copies of new PNG files) and `picture_folder` (the folder that holds just those). It has 120 seconds. A failure is logged and never stops the worker.

When a notify command or a Teams bot with storage takes pictures, sessions are told to save proof pictures in `pictures` in the job's temp folder, or in `picture_dir` (`[notify]`; a project may name only a folder inside it). Pictures go at most every `picture_hours` (4) hours, the newest `max_pictures` (2); older new ones are passed over. A picture counts as sent only when the command exits with 0, so one that a failing command did send can come again.

## Start at logon

```sh
autopilot autostart [job]            # at logon: start the worker again and open a Claude Code session
autopilot autostart --status [job]   # is it on?
autopilot autostart --remove [job]
```

`autopilot status` shows it too, in the `startup` line. At logon, the worker starts again if it was running or waiting when the computer stopped. A job that you stopped or paused, or that ended, is not started. None of this needs an administrator.

| System | What is written | Notes |
|---|---|---|
| Windows | An entry in your own `Run` registry key | `--status` also sees an entry that you turned off in Task Manager (Startup apps) |
| macOS | A LaunchAgent in `~/Library/LaunchAgents` | |
| Linux | A systemd user service in `~/.config/systemd/user` | Needs systemd. It runs when you log in; `loginctl enable-linger` runs it when the computer starts |

### A session for your phone

At logon, the entry also opens an interactive Claude Code session in the project folder, with [Remote Control](https://code.claude.com/docs/en/remote-control) on, so that you can use it from your phone or the web. It opens whatever state the job is in.

```sh
autopilot autostart                       # a random name such as myapp-3f9a, kept from then on
autopilot autostart --session myapp-main  # your own name
autopilot autostart --open                # open it now too
autopilot autostart --new-session         # give up the conversation and start another
autopilot autostart --auto                # Claude Code's auto mode
autopilot autostart --skip-permissions    # no permission checks at all
autopilot autostart --no-session          # only start the worker again
```

- A project has **one session**. autopilot makes its id and name once, and **resumes it by the id**, so a session with a similar name cannot be taken for it. After `/clear` or `/resume` inside it, the conversation in use is the one resumed next time (a hook of the session notes it). Until you send a first message there is nothing to resume, so it starts empty with the same id.
- A session that is open already is not opened twice.
- Permissions are as your own Claude Code settings say, and you can answer its questions from your phone. `--auto` starts it in auto mode, where Claude Code checks each action itself and stops risky ones. `--skip-permissions` turns the checks off: **whoever controls the session can then run any command on your computer**.
- To choose once, use the `session-permissions` setting: `usual`, `auto` or `skip`. With `--project` it counts for the current project only. Both are kept in **your own** config: a project's file cannot set them, as it can arrive with a repository. The setting is read each time the session opens. An option of `autostart` goes over it until you run `autostart` without one.

  ```sh
  autopilot config set session-permissions auto            # every project
  autopilot config set session-permissions skip --project  # this project only
  autopilot config unset session-permissions --project
  ```
- It needs Claude Code, signed in to an account that has Remote Control, and a project folder that you have trusted in it. On Windows it opens in Windows Terminal (or a console window), on macOS in Terminal, and on Linux in a detached tmux session (`tmux attach -t <name shown by --open>`), so Linux needs tmux. When Claude Code (or tmux) is not found, `autostart` warns and sets up the worker only.
- An entry made by an older version opens no session until you run `autostart` again.

On macOS and Linux the entry keeps your `PATH` as it was, so that the agents are found; run `autostart` again after you install one elsewhere. `--status` asks the system, and warns when the entry runs another copy of autopilot.

## The order of tasks

The worker takes the active task first, then a priority task, then the first open task of the list. These
commands change the list. They are the only way to change it: every change takes a lock, so they are safe
beside the worker and the sessions, and `tasks.json` never needs a hand edit.

```sh
autopilot task add --title "..." --before T9          # right before T9
autopilot task add --title "..." --after T4           # waits for T4 and stands right behind it
autopilot task add --title "..." --after T4,T6        # waits for both, behind the later one
autopilot task add --title "..." --priority           # runs before all other open tasks, as an order does
autopilot task order "..." --after T4                 # right behind T4, when it is done, not before everything
autopilot task move T9 --before T2                    # move an open task
autopilot task move T9 --after T4
autopilot task move T9 T10 T11 --after T4             # several at once, they keep the order given
autopilot task move T9 --before T2 --drop-dependency  # the task forgets what it waited for, then moves
```

Read and change one task, without touching `tasks.json`:

```sh
autopilot task show T9                                # status, kind, agent, model, depends_on, details, result ...
autopilot task show T9 --field result                 # one field, raw text (also --json for the whole task)
autopilot task set T9 --after T4,T6                   # what it waits for (--no-dependency clears it)
autopilot task set T9 --append-details "more text"    # added after a blank line (--append-details-file PATH)
autopilot task set T9 --details-file notes.md         # also --title and --acceptance-file; "-" reads standard input
autopilot task rename T9 FIX-9                        # change the id and update what waits for it (also --title)
autopilot task rename T9 --title "New title"          # or `autopilot task retitle T9 "New title"`
autopilot task cancel T9 --reason "not needed"        # closed, not counted as done
```

Short answers for a script or a session that pays for every line:

```sh
autopilot task order --from T9 --limit 20 [--json]    # the open tasks as they run: id, status, model, title, depends_on
autopilot status --compact [--json]                   # the progress line and the tasks that run
autopilot task list --done --since 12h [--json]       # also --blocked, --running, --id-prefix CR-lights
autopilot wait T9 --timeout 30m                       # returns when T9 is done (0), blocked or cancelled (2), or at the timeout (3)
```

- A task without these options goes to the end. `--before` and `--priority` are for you, not for sessions.
- A priority task does not take a place: it runs first. A task that is moved, or that has a place, runs when
  its place comes, so a priority task that is moved loses its priority.
- Refused, with nothing changed: a task that would stand before a task of its own lane that it waits for
  (the lane would wait for ever), moving a task behind one that waits for it, and moving a task next to itself.
- **While a worker runs:** the worker reads the queue each time it takes its next task, so a change counts
  when the current session ends. A task that runs, or waits to be checked or delivered, is never moved. A
  finished task cannot be moved: open it again first.
- `autopilot task add --command "<shell command>"` makes a task that only runs the command. No agent session
  starts. For example, a build after a task:
  `autopilot task add --id SDK-BUILD --after T6 --command "cbt sdk build-all --no-publish" --title "SDK build"`.

## Priority (Windows)

- `autopilot priority low` runs everything the worker starts at below-normal CPU priority and the idle GPU class, applied again every 5 seconds; `priority normal` restores it, also while the worker runs. `config set low-priority true` makes it the default. A process that leaves the worker's process tree is not covered.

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

The project's `config.toml` goes over yours. Because it can arrive with a repository, it **cannot define agents, set Teams, Slack or ntfy addresses, set or choose bots, or choose the permissions of the startup session**, and a job folder that is not on this computer's list is never run. To share the project settings: `git add -f .autopilot/config.toml`.

### Cleanup

Two more rules are off until you set them. `notes-max-kb` (40 is a good size): between sessions, the oldest sections of a job's notes move to `notes.archive.md`, which sessions are told to search, not to read whole; the text before the first section stays. `temp-days`: between sessions, older files of the job's temp folder are deleted, except those that the notes or the archive name (a named folder keeps what is in it). Links and junctions are never followed or removed. With parallel lanes, no new session starts while the notes wait to be cut.

Old logs do not pile up. The worker keeps the logs of the last 30 sessions of a job for up to 14 days, caps each transcript at 5 MB (plus one older part), rotates its own log, removes left-over worktrees that hold no uncommitted changes, and deletes completed jobs after 30 days. Branches that are not merged are never deleted.

```sh
autopilot config set keep-sessions 10   # also: log-days, job-days, max-transcript-mb; 0 turns a rule off
autopilot clean --dry-run
```

A worker does not restart after a reboot by itself: use `autopilot autostart`, or run `autopilot resume`.

## Build from source

```sh
cargo build --release
cargo test
```

The Perforce tests run when `AUTOPILOT_TEST_P4D` names a `p4d` program (and `p4` is on `PATH`). They use a throwaway server over `rsh:`, which opens no port.

A tag such as `v0.1.0` that matches `Cargo.toml` builds Windows, Linux and macOS binaries (x86_64 and arm64) and publishes them as a GitHub Release.

## License

MIT
