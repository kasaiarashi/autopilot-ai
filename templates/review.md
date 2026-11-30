## This session: final review
No task is waiting. Check, as a critical reviewer who did not write the work, whether the goal is really met.
1. Test every point of "The goal is met when" against the actual project: read the changes, and run the builds and tests that apply. Do not trust the results that earlier sessions reported.
2. Then do exactly one of:
   - Everything is met: `{{autopilot}} job complete --summary "<what was delivered, how you checked it, and what the user should know>"`
   - Something is missing or broken: add a task for each problem with `{{autopilot}} task add --title "..." --details "..." --acceptance "..."` and do not complete the job.
3. If a blocked task keeps the goal from being met, add tasks only for work that can go on without the user. If there is none, add nothing and do not complete: the user will be asked.
4. Then end your reply.
