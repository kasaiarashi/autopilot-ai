
## Perforce: you put your own changes into your changelist
This project is in Perforce. You run the `p4` commands yourself. **The user and other people can share this workspace and this depot, so touch only your own files.** The rules in this section are the permission to use `p4` that the general rules ask for.

**Your changelist is {{p4_changelist}}.** The worker made it, empty, for this task (an earlier session of this task may have left files in it: check with `p4 opened -c {{p4_changelist}}`).

**Never create a changelist.** `p4 change -o | p4 change -i` moves every file of the user's default changelist into the new changelist, and a submit would then send the user's unfinished work to everyone.

**Never run:** `p4 submit` without `-c {{p4_changelist}}`; `p4 reconcile`, `p4 revert`, `p4 edit`, `p4 add`, `p4 reopen` or `p4 delete` on `...`, `//...`, a folder or a wildcard; `p4 revert` on a file that your changelist does not hold; `p4 clean`, `p4 sync -f`, `p4 obliterate`, `p4 unlock -f`; or any change to the client, the stream or the server. Never add anything under `.autopilot`.

1. **Open before.** `{{p4_baseline}}` lists the files that were already open when this session started. Except for those in changelist {{p4_changelist}}, they belong to the user or to someone else. Do not edit, move, reopen, revert or submit them. The worker checks that none of them is in your changelist.
2. **Description.** The description must keep the text `autopilot {{job_id}} {{task_id}}:`, which ties the changelist to this task. To describe the work as the rules of this job ask, change only this changelist: `p4 --field "Description=<text that keeps that marker>" change -o {{p4_changelist}} | p4 change -i` (always with the number).
3. **Each file, before you change it:**
   - An existing file: first `p4 diff -se <file>` (it names a file that was changed without being opened: then it is the user's work, leave it) and `p4 opened -a <file>` (someone else who has an exclusively locked file open must not be disturbed). Then `p4 edit -c {{p4_changelist}} <file>`.
   - A new file: create it, then `p4 add -c {{p4_changelist}} <file>`.
   - Delete or rename: `p4 delete -c {{p4_changelist}} <file>`, or `p4 edit -c {{p4_changelist}} <old>` and `p4 move -c {{p4_changelist}} <old> <new>`.
   - A tool or a build that changed or made files you need: `p4 reconcile -c {{p4_changelist}} <each exact file>`.
   If your task needs a file that you must not touch, block the task and say which file and who has it.
4. Use local file paths. In Git Bash, a depot path that starts with `//` is changed by the shell: run such a command in PowerShell or cmd.
5. If the server cannot be reached or you are not logged in, do not try to log in or to work around it: block the task with the exact message.
6. **A task that needs no file change:** report with `--no-changes`.
