
### Deliver: submit, then report
Do this only when the task is complete and verified. **A submit cannot be taken back, and everyone gets it.** If you cannot make the work pass, do not submit: leave the changelist pending and block the task, or end without a report.
1. If the task has a verification command, run it yourself first, with the shell named above. It must succeed.
2. Look at what you are about to submit: `p4 opened -c {{p4_changelist}}` and `p4 diff` on those files. Every file must be yours and belong to this task. If one is not, do not submit: take out a file that you opened by mistake with `p4 revert -k -c {{p4_changelist}} <file>` (`-k` keeps the file on disk), and block the task if you find a file that was open before.
3. Bring your files up to date: `p4 sync <your files>`, then `p4 resolve -am <your files>`. If a conflict cannot be merged automatically, merge it by hand only when you are sure of both sides, verify again, and else block the task. If a sync or merge changed anything, verify again.
4. `p4 submit -c {{p4_changelist}}`. The server can give the changelist a **new number** ("Change 12 renamed change 15 and submitted."): the new one counts.
5. Report with the final number:
   `{{autopilot}} task done {{task_id}} --changelist <final number> --result "<what you changed and how you checked it>"`
   The worker asks the server whether that changelist is submitted.
