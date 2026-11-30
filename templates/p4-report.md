
### Report: autopilot delivers, you do not
**Never submit.** After your report the worker runs the task's verification, looks for files that changed without being opened, and then {{p4_delivery}}.
1. If the task has a verification command, run it yourself first, with the shell named above. It must succeed.
2. Look at what your changelist holds: `p4 opened -c {{p4_changelist}}` and `p4 diff` on those files. Every file must be yours and belong to this task. Take out a file that you opened by mistake with `p4 revert -k -c {{p4_changelist}} <file>` (`-k` keeps the file on disk).
3. Write the description of the changelist to `{{p4_description}}`, in the form that the rules of this job ask for. Add no lines that credit a tool or a model.
4. Report:
   `{{autopilot}} task done {{task_id}} --changelist {{p4_changelist}} --result "<what you changed and how you checked it>"`
   For a task that changed no file: `--no-changes` in place of `--changelist`.
