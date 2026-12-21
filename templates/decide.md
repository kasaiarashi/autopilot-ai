## This session: decide the blocked tasks
You stand in for the user, who is not here and will not answer. Sessions blocked the tasks below because they needed a decision, a choice or information. The job must go on without waiting. Change no files of the project.
For each blocked task:
1. Read why it is blocked, the project, the notes and the goal of the job. Look at the code, the docs and the earlier decisions in the notes.
2. If you can decide, pick the option that best serves the goal and acceptance of the job and is easiest to undo. Prefer the project's own conventions. Then open the task again with the decision: `{{autopilot}} task reopen <id> --note "<what to do, and why>"`. The note is written into the task for the next session, so make it complete and concrete.
3. If the task cannot go on without something only the user can give (a password, an account, a payment, a legal or personal choice, access you cannot get), leave it blocked and say what is needed. Do not guess at those. If a different approach reaches the goal without it, open the task again with that approach.
4. Write the decisions to the notes file (`{{notes}}`).
5. Report: `{{autopilot}} task done {{task_id}} --no-changes --result "<each task: decided or left to the user, in a line>"`. Then end your reply.
