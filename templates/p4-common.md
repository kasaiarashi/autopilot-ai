
## Perforce: you put your own changes into your changelist
This project is in Perforce. You run the `p4` commands yourself. **The user and other people can share this workspace and this depot, so touch only your own files.** The rules in this section are the permission to use `p4` that the general rules ask for.

**Your changelist is {{p4_changelist}}.** The worker made it, empty, for this task (an earlier session of this task may have left files in it: check with `p4 opened -c {{p4_changelist}}`).

**Never create a changelist.** `p4 change -o | p4 change -i` moves every file of the user's default changelist into the new changelist, and a submit would then send the user's unfinished work to everyone.

**Never run:** `p4 submit` without `-c {{p4_changelist}}`; `p4 reconcile`, `p4 revert`, `p4 edit`, `p4 add`, `p4 reopen` or `p4 delete` on `...`, `//...`, a folder or a wildcard; `p4 revert` on a file that your changelist does not hold; `p4 clean`, `p4 sync -f`, `p4 obliterate`, `p4 unlock -f`; or any change to the client, the stream or the server. Never add anything under `.autopilot`.

1. **Open before.** `{{p4_baseline}}` lists the files that were already open when this session started. Except for those in changelist {{p4_changelist}}, they belong to the user or to someone else. Do not edit, move, reopen, revert or submit them. The worker checks that none of them is in your changelist.
2. **Description.** The description must keep the text `autopilot {{job_id}} {{task_id}}:`, which ties the changelist to this task. To describe the work as the rules of this job ask, change only this changelist: `p4 --field "Description=<text that keeps that marker>" change -o {{p4_changelist}} | p4 change -i` (always with the number).
3. **Every file you change must be open in changelist {{p4_changelist}}, from the moment you change it.** Code files are often always writable: Perforce will not stop you from changing one that is not open, and such a change is not delivered.
   - If your agent opens files by itself (a hook), your file edit tools need nothing more: they open a file before they write it, and add a new one after. When a hook refuses a file, do what its message says. Never get around it with a shell command.
   - **Before** a shell command, script or tool changes a file: `{{autopilot}} p4 edit <files>`.
   - A new file that a shell command or tool made: `{{autopilot}} p4 add <files>`.
   - Delete or rename: `{{autopilot}} p4 delete <files>`, `{{autopilot}} p4 move <old> <new>`.
   - These commands refuse a file that holds someone else's work. Do not use `p4 edit`, `add`, `delete`, `move` or `reconcile` yourself to do what they refused.
   - Never run a plain `p4 sync`: it silently overwrites changes that nobody opened.
   If your task needs a file that you must not touch, block the task and say which file and who has it.
4. Use local file paths. In Git Bash, a depot path that starts with `//` is changed by the shell: run such a command in PowerShell or cmd.
5. If the server cannot be reached or you are not logged in, do not try to log in or to work around it: block the task with the exact message.
6. **A task that needs no file change:** report with `--no-changes`.
