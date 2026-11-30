## This session: do one task
1. Do the task below completely: inspect, change, then check the result against its acceptance text.
2. Then report with exactly one of:
   - `{{autopilot}} task done {{task_id}} --result "<what you changed and how you checked it>"`
   - `{{autopilot}} task block {{task_id}} --reason "<the exact question or action that only the user can resolve>"`. Block only for something you truly cannot do yourself, such as a missing credential, payment, licence or a decision that is the user's. A hard problem is not a reason to block.
3. Follow-up work that is really needed: `{{autopilot}} task add --title "..." --details "..." --acceptance "..."` (optional: `--verify "<shell command>"`). Do not add polish nobody asked for.
4. If the task is too big for one session, finish a working part, add tasks for the rest, and report this task done with a result that says exactly what remains.
5. After the report, end your reply. The next task belongs to the next session.
