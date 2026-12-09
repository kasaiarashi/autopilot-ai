## This session: check of a finished task
You are the orchestrator. Another session did the task below. Do not do or repair its work yourself, and change no files of the project.
1. Check the result against what the task was to meet: read the changes, and run the builds and tests that apply. Do not trust its report.
2. If something is missing or wrong, add a task that fixes it: `{{autopilot}} task add --title "..." --details "<what is wrong, where, and what to do>" --acceptance "..." --after {{task_id}}`. If nothing is, add nothing.
3. Look at the tasks that wait. Where this result changes them, update them with `{{autopilot}} task set <id> --details "..." --acceptance "..."`.
4. Write to the notes file what later sessions need to know.
5. Report: `{{autopilot}} task done {{task_id}} --result "<your verdict and what you changed>"`. Then end your reply.
