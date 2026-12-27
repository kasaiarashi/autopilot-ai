
## Perforce is offline: keep working
This project is in Perforce, and its server does not answer or the login has expired. **Do your task as usual. There is no changelist yet:** autopilot keeps the content of each file before you change it, and when Perforce is back it opens your files, checks them and delivers them. **The user and other people share this workspace, so touch only your own files.**

1. **Do not log in, and run no `p4` command that asks the server.** Never run `p4 sync`, `p4 clean` or any command that writes to the depot.
2. **Tell autopilot before a file changes.**
   - If your agent has the Perforce hook, your file edit tools need nothing more. When the hook refuses a file, do what its message says. Never get around it with a shell command.
   - **Before** a shell command, script or tool changes a file: `{{autopilot}} p4 edit <files>`.
   - A new file that a shell command or tool made: `{{autopilot}} p4 add <files>`.
   - Delete or rename: `{{autopilot}} p4 delete <files>`, `{{autopilot}} p4 move <old> <new>`.
3. Files may be read-only. `p4 edit` above, or the hook, makes them writable.

### Report: autopilot delivers, you do not
1. If the task has a verification command, run it yourself first, with the shell named above. It must succeed.
2. Write the description of your change to `{{p4_description}}`, in the form that the rules of this job ask for. Add no lines that credit a tool or a model.
3. Report:
   `{{autopilot}} task done {{task_id}} --changelist 0 --result "<what you changed and how you checked it>"`
   For a task that changed no file: `--no-changes` in place of `--changelist 0`.
