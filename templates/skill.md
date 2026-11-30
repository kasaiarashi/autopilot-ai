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
| `status` | `autopilot status` |
| `stop` (ends the running session now) | `autopilot stop` |
| `pause` (ends after the current session) | `autopilot pause` |
| `resume` or `start` | `autopilot resume` |
| `logs` | `autopilot logs -n 40` |
| `add <text>` (new work, done next) | `autopilot task order "<text>"` |

An empty request: ask what the user wants done.

## New job

### 1. Understand
Look at the project far enough to write precise tasks: its instruction files, layout, build and test commands, and the code that the request touches. Run `autopilot status` to see whether a job already runs in this folder.

Then ask the user about what you cannot find out yourself and what would change the work: the scope, what "done" means, anything that must not change, whether sessions may commit. Ask everything now. Nobody can answer questions once the worker runs.

### 2. Write the plan
Write a JSON file in a temporary folder, not in the project. `autopilot schema` prints every field. The shape:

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
- Use `"roles"` for a different agent or model per phase (`plan`, `work`, `review`), and `"fallback"` for agents that take over at a usage limit. Add them only when the user wants them.

### 3. Get approval
Show the user the goal, the acceptance, the numbered tasks with their verify commands, and any hooks. Say clearly, before they approve:

- The worker runs agents **unattended with all tool permissions approved automatically**. They can run any command on this computer with the user's rights.
- They edit the project folder **in place** (unless the job uses `--worktree`, which gives it a separate git worktree and branch and leaves uncommitted changes behind).
- The sessions use the user's agent subscription or API credit.

**Wait for a clear yes.** Do not start without it. Change the plan if the user asks, and ask again.

### 4. Start
```
autopilot job create --from <plan file> --start
```
Add `--worktree` if the user chose it. Then run `autopilot status` and tell the user the job id, that the worker runs in the background (closing this session does not stop it), and how to follow it: `{{invoke}} status`, `pause`, `stop`.

If `autopilot doctor` shows no Teams or Slack webhook, tell the user once that notes are off and that they can run `autopilot config set teams-webhook -` or `autopilot config set slack-webhook -` in their own terminal and paste the URL there. Do not ask them to paste a webhook URL into this chat.

Then end your reply. Do not wait for the worker and do not check on it again unless the user asks.
