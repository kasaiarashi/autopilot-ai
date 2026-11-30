
### Deliver: leave the changelist pending
**Do not submit.** The user reviews and submits.
1. Check what it holds: `p4 opened -c {{p4_changelist}}`. Every file must be yours and belong to this task.
2. Report:
   `{{autopilot}} task done {{task_id}} --changelist {{p4_changelist}} --result "<what you changed and how you checked it>"`
The files of this changelist stay open. A later task that needs one of them cannot take it: it blocks and says so, unless a rule of this job says otherwise.
