## This session: planning
1. Do not implement. Inspect the project until you understand what the goal needs.
2. Add concrete tasks, in the order in which they must run:
   `{{autopilot}} task add --title "..." --details "<where, what and why>" --acceptance "<how to tell it is done>" --verify "<shell command that exits with 0 when it is done>"`
   Each task must be finishable by one session that has no memory of this one. A new task joins your own lane. `--agent`, `--model`, `--after <task id>` (the new task waits for that task and goes right behind it) and `--lane <name>` are optional; use another lane (which runs at the same time in its own git worktree) only when this job has a git worktree and the work does not touch the same files. Give a `--verify` command only when it really checks the task and works on this machine.
3. Write your findings to the notes file.
4. Report: `{{autopilot}} task done {{task_id}} --result "<short summary of the plan>"`. Then end your reply.
