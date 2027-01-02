//! End-to-end tests of the worker. They run the real `autopilot` binary with a scripted fake agent.
//! This test program is the fake agent too, so it has its own `main` (`harness = false`).

use autopilot::store::{Delivery, Home, JobDir, JobStatus, Status, Task};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const AUTOPILOT: &str = env!("CARGO_BIN_EXE_autopilot");
const WAIT: Duration = Duration::from_secs(60);

/// How long the grandchild of a "slow" session lives before it leaves its mark.
const SURVIVOR_DELAY: Duration = Duration::from_secs(5);

fn main() {
    if let Some(folder) = std::env::var_os("FAKE_PRIORITY") {
        watch_own_priority(Path::new(&folder));
        return;
    }
    if let Some(marker) = std::env::var_os("FAKE_SURVIVOR") {
        thread::sleep(SURVIVOR_DELAY);
        fs::write(marker, "the process tree was not ended").unwrap();
        return;
    }
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    // `doctor` asks each agent for its version, and this program is the fake agent. Without an answer it
    // would run all the tests again, and each of those once more.
    if arguments.last().is_some_and(|a| a == "--version") {
        println!("fake 1.0");
        return;
    }
    if arguments
        .first()
        .is_some_and(|a| a.starts_with("Read the file "))
    {
        std::process::exit(fake_agent(&arguments));
    }
    let tests: &[(&str, fn())] = &[
        ("completes_a_job", completes_a_job),
        (
            "a_failed_verify_reopens_the_task",
            a_failed_verify_reopens_the_task,
        ),
        (
            "silent_sessions_block_the_task",
            silent_sessions_block_the_task,
        ),
        (
            "a_usage_limit_costs_no_attempt",
            a_usage_limit_costs_no_attempt,
        ),
        ("a_fallback_agent_takes_over", a_fallback_agent_takes_over),
        (
            "the_orchestrator_checks_each_task",
            the_orchestrator_checks_each_task,
        ),
        (
            "blocked_tasks_are_decided_by_another_model",
            blocked_tasks_are_decided_by_another_model,
        ),
        (
            "the_api_key_is_used_first_then_the_plan",
            the_api_key_is_used_first_then_the_plan,
        ),
        (
            "no_credit_and_no_fallback_fails",
            no_credit_and_no_fallback_fails,
        ),
        ("the_review_can_add_work", the_review_can_add_work),
        (
            "the_job_verify_gates_completion",
            the_job_verify_gates_completion,
        ),
        (
            "command_tasks_run_without_an_agent",
            command_tasks_run_without_an_agent,
        ),
        ("limits_end_the_job", limits_end_the_job),
        (
            "start_detaches_and_stop_kills_the_session",
            start_detaches_and_stop_kills_the_session,
        ),
        (
            "stop_during_verify_costs_no_attempt",
            stop_during_verify_costs_no_attempt,
        ),
        ("pause_waits_for_the_session", pause_waits_for_the_session),
        (
            "sessions_cannot_control_workers",
            sessions_cannot_control_workers,
        ),
        ("notes_reach_the_webhook", notes_reach_the_webhook),
        (
            "a_shared_setup_is_imported_offered_and_notes_say_who_sent_them",
            a_shared_setup_is_imported_offered_and_notes_say_who_sent_them,
        ),
        (
            "tasks_are_read_edited_cancelled_and_listed_short",
            tasks_are_read_edited_cancelled_and_listed_short,
        ),
        (
            "tasks_can_be_renamed_and_linked_queues_stay_in_sync",
            tasks_can_be_renamed_and_linked_queues_stay_in_sync,
        ),
        (
            "tasks_are_placed_moved_and_given_priority",
            tasks_are_placed_moved_and_given_priority,
        ),
        (
            "notes_go_through_the_shared_or_the_projects_own_bot",
            notes_go_through_the_shared_or_the_projects_own_bot,
        ),
        (
            "each_task_runs_with_its_own_agent",
            each_task_runs_with_its_own_agent,
        ),
        (
            "lanes_run_in_parallel_and_clean_up",
            lanes_run_in_parallel_and_clean_up,
        ),
        (
            "a_merge_conflict_becomes_a_task",
            a_merge_conflict_becomes_a_task,
        ),
        (
            "a_lead_hands_tasks_to_two_developers_who_deliver_to_trunk",
            a_lead_hands_tasks_to_two_developers_who_deliver_to_trunk,
        ),
        (
            "limits_are_shared_and_can_be_cleared",
            limits_are_shared_and_can_be_cleared,
        ),
        (
            "output_is_recorded_and_can_be_watched",
            output_is_recorded_and_can_be_watched,
        ),
        (
            "a_task_waits_for_a_task_of_another_project",
            a_task_waits_for_a_task_of_another_project,
        ),
        (
            "a_session_asks_another_queue_for_work",
            a_session_asks_another_queue_for_work,
        ),
        (
            "two_queues_of_one_folder_take_turns",
            two_queues_of_one_folder_take_turns,
        ),
        (
            "a_cancelled_upstream_is_decided_and_circles_are_refused",
            a_cancelled_upstream_is_decided_and_circles_are_refused,
        ),
        (
            "a_lead_splits_a_goal_over_linked_queues",
            a_lead_splits_a_goal_over_linked_queues,
        ),
        (
            "two_computers_share_a_team_board_and_ask_each_other",
            two_computers_share_a_team_board_and_ask_each_other,
        ),
        (
            "perforce_a_linked_queue_is_told_the_changelist",
            perforce_a_linked_queue_is_told_the_changelist,
        ),
        (
            "a_git_queue_of_a_team_delivers_to_trunk",
            a_git_queue_of_a_team_delivers_to_trunk,
        ),
        (
            "perforce_a_queue_of_a_team_reports_its_changelist",
            perforce_a_queue_of_a_team_reports_its_changelist,
        ),
        (
            "an_unreachable_trunk_costs_a_task_no_attempt",
            an_unreachable_trunk_costs_a_task_no_attempt,
        ),
        (
            "a_newer_worker_counts_on_toward_the_limits_of_the_job",
            a_newer_worker_counts_on_toward_the_limits_of_the_job,
        ),
        (
            "a_job_with_broken_files_does_not_hide_the_others",
            a_job_with_broken_files_does_not_hide_the_others,
        ),
        (
            "a_session_reports_only_its_own_task",
            a_session_reports_only_its_own_task,
        ),
        ("notes_reach_ntfy", notes_reach_ntfy),
        (
            "project_data_stays_in_the_project",
            project_data_stays_in_the_project,
        ),
        (
            "a_project_file_cannot_take_over",
            a_project_file_cannot_take_over,
        ),
        (
            "old_jobs_can_be_cleaned_and_removed",
            old_jobs_can_be_cleaned_and_removed,
        ),
        (
            "perforce_tasks_are_submitted_by_autopilot",
            perforce_tasks_are_submitted_by_autopilot,
        ),
        (
            "perforce_login_that_ends_soon_is_told",
            perforce_login_that_ends_soon_is_told,
        ),
        (
            "perforce_unopened_changes_are_held",
            perforce_unopened_changes_are_held,
        ),
        (
            "perforce_deliveries_wait_their_turn",
            perforce_deliveries_wait_their_turn,
        ),
        (
            "perforce_others_changes_are_merged_or_sent_back",
            perforce_others_changes_are_merged_or_sent_back,
        ),
        (
            "perforce_changelists_can_stay_pending",
            perforce_changelists_can_stay_pending,
        ),
        (
            "perforce_others_files_are_caught",
            perforce_others_files_are_caught,
        ),
        (
            "perforce_work_goes_on_while_the_server_is_away",
            perforce_work_goes_on_while_the_server_is_away,
        ),
        (
            "perforce_a_login_lost_in_a_session_stops_nothing",
            perforce_a_login_lost_in_a_session_stops_nothing,
        ),
        (
            "perforce_offline_work_never_takes_the_users",
            perforce_offline_work_never_takes_the_users,
        ),
        (
            "a_started_worktree_job_cleans_up_and_restarts",
            a_started_worktree_job_cleans_up_and_restarts,
        ),
        ("a_policy_needs_trust", a_policy_needs_trust),
        (
            "the_system_starts_a_lost_worker_at_logon",
            the_system_starts_a_lost_worker_at_logon,
        ),
        (
            "status_keeps_the_sections_apart",
            status_keeps_the_sections_apart,
        ),
        (
            "update_installs_only_a_good_release",
            update_installs_only_a_good_release,
        ),
        (
            "a_helper_left_behind_holds_nothing_up",
            a_helper_left_behind_holds_nothing_up,
        ),
        (
            "a_notify_command_gets_every_note",
            a_notify_command_gets_every_note,
        ),
        (
            "only_a_lost_worker_starts_at_logon",
            only_a_lost_worker_starts_at_logon,
        ),
        (
            "low_priority_reaches_a_grandchild",
            low_priority_reaches_a_grandchild,
        ),
        (
            "another_queue_can_be_imported",
            another_queue_can_be_imported,
        ),
        (
            "a_state_folder_keeps_dot_autopilot_clean",
            a_state_folder_keeps_dot_autopilot_clean,
        ),
        (
            "a_standing_job_waits_without_sessions",
            a_standing_job_waits_without_sessions,
        ),
        (
            "a_large_queue_keeps_its_ids_and_its_prompts_stay_small",
            a_large_queue_keeps_its_ids_and_its_prompts_stay_small,
        ),
        (
            "rule_files_and_times_follow_the_phase",
            rule_files_and_times_follow_the_phase,
        ),
        (
            "p4_commands_take_only_files_that_are_safe",
            p4_commands_take_only_files_that_are_safe,
        ),
        (
            "p4_hooks_open_files_and_refuse_the_rest",
            p4_hooks_open_files_and_refuse_the_rest,
        ),
        (
            "a_hooked_agent_fills_its_changelist",
            a_hooked_agent_fills_its_changelist,
        ),
        (
            "a_killed_worker_leaves_no_unchecked_task_done",
            a_killed_worker_leaves_no_unchecked_task_done,
        ),
        (
            "a_failing_before_session_hook_starts_no_agent",
            a_failing_before_session_hook_starts_no_agent,
        ),
        (
            "a_before_session_hook_that_recovers_costs_nothing",
            a_before_session_hook_that_recovers_costs_nothing,
        ),
        (
            "the_policy_shapes_the_environment",
            the_policy_shapes_the_environment,
        ),
        (
            "protected_files_cannot_be_changed",
            protected_files_cannot_be_changed,
        ),
        (
            "review_and_delivery_gate_a_task",
            review_and_delivery_gate_a_task,
        ),
    ];
    let filter = arguments.iter().find(|a| !a.starts_with('-'));
    let mut failed = Vec::new();
    for (name, test) in tests {
        if filter.is_some_and(|f| !name.contains(f.as_str())) {
            continue;
        }
        let ok = std::panic::catch_unwind(test).is_ok();
        println!("test {name} ... {}", if ok { "ok" } else { "FAILED" });
        if !ok {
            failed.push(*name);
        }
    }
    if !failed.is_empty() {
        eprintln!("failed: {}", failed.join(", "));
        std::process::exit(1);
    }
}

// ---- the fake agent ----

/// Each session takes the first line of `<home>/script`: `<agent> <behaviour>`.
// One behaviour leaves a process running on purpose.
#[allow(clippy::zombie_processes)]
fn fake_agent(arguments: &[String]) -> i32 {
    let name = arguments.get(1).expect("the agent name");
    let home = PathBuf::from(std::env::var("AUTOPILOT_HOME").unwrap());
    let task = std::env::var("AUTOPILOT_TASK").unwrap();
    let prompt = arguments[0]
        .trim_start_matches("Read the file ")
        .trim_end_matches(" and follow it exactly.");
    let prompt = fs::read_to_string(prompt).expect("the prompt file exists");
    let own = home.join(format!("script-{task}"));
    let source = if own.exists() {
        own
    } else {
        home.join("script")
    };
    let script = fs::read_to_string(&source).unwrap_or_default();
    let mut lines = script.lines();
    let line = lines.next().unwrap_or("none nothing").to_string();
    fs::write(&source, lines.collect::<Vec<_>>().join("\n")).unwrap();
    println!("fake agent {name} works on '{task}'");
    if let Ok(key) = std::env::var("ANTHROPIC_API_KEY") {
        append(&home.join("keys"), &key);
    }
    let (expected, behaviour) = line.split_once(' ').unwrap();
    append(&home.join("calls"), &format!("{name} {task} {behaviour}"));
    let temp = std::env::var("AUTOPILOT_TEMP").unwrap();
    assert!(prompt.contains(&temp), "the prompt names the temp folder");
    assert!(
        !std::env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with("AUTOPILOT_BOT_")),
        "a session got the secret of a bot"
    );
    // The system's temporary folder is the same one.
    let system = std::env::temp_dir().display().to_string();
    assert_eq!(system.trim_end_matches(['/', '\\']), temp);
    fs::write(Path::new(&temp).join("scratch.txt"), "x").unwrap();
    append(&home.join("temps"), &temp);
    let folder = std::env::current_dir().unwrap();
    append(
        &home.join("folders"),
        &format!("{task}|{}", folder.display()),
    );
    if expected != name {
        eprintln!("expected the agent {expected}, got {name}");
        return 9;
    }

    let report = |arguments: &[&str]| {
        let program = std::env::var("AUTOPILOT_BIN").unwrap();
        assert!(
            Command::new(program)
                .args(arguments)
                .status()
                .unwrap()
                .success()
        );
    };
    match behaviour {
        "done" => report(&["task", "done", &task, "--result", "did it"]),
        // Does the work that the verify command looks for, then reports.
        "work" => {
            fs::write(format!("{task}.ok"), "ok").unwrap();
            report(&["task", "done", &task, "--result", "did it"]);
        }
        // Does the work, and the remote named in `<home>/remote` is gone before the delivery.
        "offline" => {
            fs::write(format!("{task}.ok"), "ok").unwrap();
            let remote = fs::read_to_string(home.join("remote")).unwrap();
            fs::rename(&remote, format!("{remote}.away")).unwrap();
            report(&["task", "done", &task, "--result", "did it"]);
        }
        // Does the task while a newer program is installed.
        "upgrade" => {
            let program = env!("CARGO_BIN_EXE_autopilot");
            fs::write(
                home.join("installed-program"),
                format!("999.0.0\n{program}\n"),
            )
            .unwrap();
            report(&["task", "done", &task, "--result", "did it"]);
        }
        "fix-job" => {
            fs::write("job.ok", "ok").unwrap();
            report(&["task", "done", &task, "--result", "fixed"]);
        }
        "block" => report(&["task", "block", &task, "--reason", "need a key"]),
        // Asks another queue for work, and leaves its own task for later.
        "ask" => {
            assert!(prompt.contains("link request <queue>") && prompt.contains("art"));
            report(&[
                "link",
                "request",
                "art",
                "--title",
                "a texture",
                "--details",
                "red, 512 pixels",
            ]);
        }
        // The lead of a team: gives out two tasks, the second on the first.
        "lead" => {
            assert!(prompt.contains("lead of a team"), "{prompt}");
            let assign = |title: &str, queue: &str, needs: &[&str]| {
                let mut arguments = vec![
                    "team",
                    "assign",
                    title,
                    "--goal",
                    "G1",
                    "--queue",
                    queue,
                    "--details",
                    "do it",
                ];
                arguments.extend(needs);
                report(&arguments);
            };
            assign("paint it", "art", &[]);
            assign("use it", "game", &["--depends-on", "B1"]);
            report(&["task", "done", &task, "--result", "planned"]);
        }
        // A later round of the lead: the goal is met once both are done.
        "lead-look" => {
            if prompt.contains("B1 [done]") && prompt.contains("B2 [done]") {
                report(&["team", "goal-done", "G1", "--summary", "both are done"]);
            }
            report(&["task", "done", &task, "--result", "looked"]);
        }
        // The task builds on work of another queue, and the prompt says what came of it.
        "linked" => {
            assert!(
                prompt.contains("Work of other queues that this task builds on")
                    && prompt.contains("did it"),
                "{prompt}"
            );
            report(&["task", "done", &task, "--result", "used it"]);
        }
        // Decides the blocked tasks in place of the user.
        "decide" => {
            assert!(prompt.contains("decide the blocked tasks"));
            let queue = home.join("blocked-id");
            let id = fs::read_to_string(queue).unwrap();
            report(&["task", "reopen", id.trim(), "--note", "use the test key"]);
            report(&["task", "done", &task, "--no-changes", "--result", "decided"]);
        }
        "complete" => {
            assert!(prompt.contains("final review"));
            report(&["job", "complete", "--summary", "all checked"]);
        }
        "add" => report(&["task", "add", "--title", "more work"]),
        "edit-rule-file" => {
            fs::write("work-rules.md", "Build before you report. And test it.\n").unwrap();
            report(&["task", "done", &task, "--result", "changed the rules"]);
        }
        // Waits for a second session, which only happens when both run at the same time.
        "meet" => {
            fs::write(home.join(format!("arrived-{task}")), "x").unwrap();
            let began = Instant::now();
            let arrived = || {
                fs::read_dir(&home)
                    .unwrap()
                    .flatten()
                    .filter(|e| e.file_name().to_string_lossy().starts_with("arrived-"))
                    .count()
            };
            while arrived() < 2 {
                if began.elapsed() > Duration::from_secs(20) {
                    eprintln!("the other lane never started");
                    return 5;
                }
                thread::sleep(Duration::from_millis(20));
            }
            fs::write(format!("{task}.txt"), "made in a lane").unwrap();
            report(&["task", "done", &task, "--result", "met"]);
        }
        "same-file" => {
            fs::write("shared.txt", format!("from {task}\n")).unwrap();
            report(&["task", "done", &task, "--result", "wrote it"]);
        }
        "resolve" => {
            let branch = prompt
                .split("Run `git merge ")
                .nth(1)
                .and_then(|rest| rest.split('`').next())
                .expect("the prompt names the branch")
                .to_string();
            let merge = Command::new("git")
                .args(["merge", &branch])
                .output()
                .unwrap();
            assert!(!merge.status.success(), "there is a conflict to resolve");
            fs::write("shared.txt", "from both\n").unwrap();
            git(&folder, &["add", "-A"]);
            git(&folder, &["commit", "-m", "resolve"]);
            report(&["task", "done", &task, "--result", "resolved"]);
        }
        // The commands of templates/p4-*.md, as an agent would run them.
        "p4-pending" | "p4-grab" => {
            assert!(
                prompt.contains("## Perforce"),
                "the prompt explains Perforce"
            );
            let baseline = prompt
                .split('`')
                .find(|part| part.ends_with("p4-opened.txt"))
                .expect("the prompt names the list of open files");
            let open_before = fs::read_to_string(baseline).unwrap();
            assert!(open_before.contains("user.txt"), "{open_before}");
            // Without a changelist number the report is refused.
            let program = std::env::var("AUTOPILOT_BIN").unwrap();
            let refused = Command::new(program)
                .args(["task", "done", &task, "--result", "no number"])
                .status()
                .unwrap();
            assert!(!refused.success());
            let number = given_changelist(&prompt);
            // The worker made it empty, although the user has a file open.
            let inside = p4(&folder, &["-ztag", "opened", "-c", &number]);
            assert!(!inside.contains("depotFile"), "{inside}");
            p4(&folder, &["edit", "-c", &number, "a.txt"]);
            writable(&folder.join("a.txt"));
            append(&folder.join("a.txt"), &format!("changed by {task}"));
            if behaviour == "p4-grab" {
                // A careless agent takes the user's file along.
                p4(&folder, &["reopen", "-c", &number, "user.txt"]);
            }
            report_change(&report, &task, &number);
        }
        // Edits a file through autopilot and describes the change.
        "p4-edit" => {
            report(&["p4", "edit", "a.txt"]);
            writable(&folder.join("a.txt"));
            append(&folder.join("a.txt"), &format!("changed by {task}"));
            let description = prompt
                .split('`')
                .find(|part| part.ends_with(&format!("description-{task}.txt")))
                .expect("the prompt names the description file");
            let text = format!(
                "feat(test): work of {task}\n\nWhy it was done.\n\nCo-Authored-By: A Model <m@example.invalid>\n"
            );
            fs::write(description, text).unwrap();
            report_change(&report, &task, &given_changelist(&prompt));
        }
        "p4-new" => {
            fs::write(format!("new-{task}.txt"), "new\n").unwrap();
            report(&["p4", "add", &format!("new-{task}.txt")]);
            report_change(&report, &task, &given_changelist(&prompt));
        }
        // Needs a file that an earlier delivery holds.
        "p4-wants-a" => {
            let program = std::env::var("AUTOPILOT_BIN").unwrap();
            let refused = Command::new(program)
                .args(["p4", "edit", "a.txt"])
                .output()
                .unwrap();
            assert!(!refused.status.success(), "{refused:?}");
            report(&["task", "block", &task, "--reason", "a.txt is taken"]);
        }
        // Makes a file with a "tool" and forgets to open it.
        "p4-forgets" => {
            fs::write("stray.txt", "made by a tool\n").unwrap();
            report_change(&report, &task, &given_changelist(&prompt));
        }
        "p4-claims" => {
            assert!(prompt.contains("without being open"), "{prompt}");
            let program = std::env::var("AUTOPILOT_BIN").unwrap();
            // The user's file differed before: it is never the task's.
            let refused = Command::new(program)
                .args(["p4", "claim", "--why", "mine now", "private.txt"])
                .output()
                .unwrap();
            assert!(!refused.status.success(), "{refused:?}");
            report(&["p4", "claim", "--why", "my tool made it", "stray.txt"]);
            report_change(&report, &task, &given_changelist(&prompt));
        }
        // While this session works, someone else submits a change of the same file.
        "p4-merges" | "p4-conflicts" => {
            report(&["p4", "edit", "lines.txt"]);
            writable(&folder.join("lines.txt"));
            let text = fs::read_to_string("lines.txt").unwrap();
            fs::write("lines.txt", text.replace("seven", "seven, mine")).unwrap();
            let theirs = if behaviour == "p4-merges" {
                LINES.replace("one", "one, theirs")
            } else {
                LINES.replace("seven", "seven, theirs")
            };
            someone_submits(home.parent().unwrap(), &[], "lines.txt", &theirs);
            report_change(&report, &task, &given_changelist(&prompt));
        }
        // Sorts out the conflict that the delivery left.
        "p4-resolves" => {
            assert!(prompt.contains("conflict with yours"), "{prompt}");
            let number = given_changelist(&prompt);
            p4(&folder, &["resolve", "-ay", "-c", &number]);
            report_change(&report, &task, &number);
        }
        // What Claude Code does with the settings it is given: it runs the hook command around each write.
        "p4-hooked" => {
            let settings: serde_json::Value = serde_json::from_str(
                &fs::read_to_string(arguments.get(2).expect("the settings file")).unwrap(),
            )
            .unwrap();
            let command = |event: &str| {
                settings["hooks"][event][0]["hooks"][0]["command"]
                    .as_str()
                    .expect("a hook command")
                    .to_string()
            };
            let run = |event: &str, tool: &str, input: serde_json::Value| {
                let call = serde_json::json!({
                    "hook_event_name": event, "tool_name": tool, "tool_input": input, "cwd": folder,
                });
                run_shell_with_input(&command(event), &call.to_string())
            };
            let write = |name: &str, content: &str| {
                let input = serde_json::json!({ "file_path": folder.join(name) });
                let before = run("PreToolUse", "Write", input.clone());
                assert!(before.status.success(), "{before:?}");
                if String::from_utf8_lossy(&before.stdout).contains("deny") {
                    return false;
                }
                writable(&folder.join(name).exists().then(|| folder.join(name)));
                fs::write(folder.join(name), content).unwrap();
                let after = run("PostToolUse", "Write", input);
                assert!(after.status.success(), "{after:?}");
                true
            };
            assert!(
                run("SessionStart", "", serde_json::json!({}))
                    .status
                    .success()
            );
            assert!(write("a.txt", "changed through a hook\n"));
            assert!(write("made.txt", "new\n"));
            assert!(
                !write("user.txt", "taken over\n"),
                "the user's file was let through"
            );
            let number = given_changelist(&prompt);
            let opened = p4(&folder, &["opened", "-c", &number]);
            assert!(
                opened.contains("a.txt") && opened.contains("made.txt"),
                "{opened}"
            );
            report(&[
                "task",
                "done",
                &task,
                "--result",
                "done",
                "--changelist",
                &number,
            ]);
        }
        // Works without a server: every file is named to autopilot before it changes.
        "p4-offline" | "p4-offline-forgets" => {
            assert!(prompt.contains("Perforce is offline"), "{prompt}");
            if behaviour == "p4-offline-forgets" {
                fs::write("stray.txt", "made by a tool\n").unwrap();
            }
            report(&["p4", "edit", "a.txt"]);
            append(&folder.join("a.txt"), &format!("changed by {task}"));
            fs::write(format!("new-{task}.txt"), "new\n").unwrap();
            report(&["p4", "add", &format!("new-{task}.txt")]);
            report_change(&report, &task, "0");
        }
        // The server goes away while the session works, and a tool writes a file without a word.
        "p4-cut" => {
            report(&["p4", "edit", "a.txt"]);
            writable(&folder.join("a.txt"));
            append(&folder.join("a.txt"), &format!("changed by {task}"));
            server_away(home.parent().unwrap());
            report(&["p4", "edit", "lines.txt"]);
            append(&folder.join("lines.txt"), "eight");
            fs::write("stray.txt", "made by a tool\n").unwrap();
            report_change(&report, &task, &given_changelist(&prompt));
        }
        "p4-offline-takes" => {
            report(&["p4", "edit", "lines.txt"]);
            append(&folder.join("lines.txt"), "eight");
            report_change(&report, &task, "0");
        }
        "p4-nothing" => report(&["task", "done", &task, "--result", "nothing", "--no-changes"]),
        "see-env" => {
            assert!(std::env::var("GATE_TEST_BLOCKED").is_err(), "not removed");
            assert_eq!(std::env::var("GATE_TEST_SET").unwrap(), "yes");
            report(&["task", "done", &task, "--result", "seen"]);
        }
        "edit-code" => {
            fs::create_dir_all("src").unwrap();
            append(Path::new("src/code.txt"), &format!("work of {task}"));
            report(&["task", "done", &task, "--result", "edited"]);
        }
        "edit-rules" => {
            append(Path::new("RULES.md"), "a weaker rule");
            fs::create_dir_all("src").unwrap();
            append(Path::new("src/code.txt"), "work");
            report(&["task", "done", &task, "--result", "edited"]);
        }
        "restore-rules" => {
            assert!(prompt.contains("protected files: RULES.md"), "{prompt}");
            git(&folder, &["checkout", "-q", "--", "RULES.md"]);
            report(&["task", "done", &task, "--result", "restored"]);
        }
        "meddle" => append(Path::new("RULES.md"), "changed in a review"),
        "approve" | "reject" => {
            assert!(prompt.contains("independent reviewer"), "{prompt}");
            assert!(prompt.contains("check the tests"), "the project's text");
            let diff = prompt
                .split('`')
                .find(|part| part.ends_with(".diff"))
                .expect("the prompt names the difference");
            let diff = fs::read_to_string(diff).unwrap();
            assert!(diff.contains("+work of T1"), "{diff}");
            // A reviewer cannot report the task itself.
            report(&["review", behaviour, "--findings", "looked at it"]);
        }
        "report-other" => {
            let program = std::env::var("AUTOPILOT_BIN").unwrap();
            let status = Command::new(program)
                .args(["task", "done", "T2", "--result", "not mine"])
                .status()
                .unwrap();
            assert!(!status.success(), "another task was reported");
            report(&["task", "done", &task, "--result", "did it"]);
        }
        "limit" => {
            println!("You've hit your usage limit. Try again in 1 s");
            return 1;
        }
        "long-limit" => {
            println!("usage limit reached, try again in 5 hours");
            return 1;
        }
        "credit" => {
            eprintln!("Credit balance is too low");
            return 1;
        }
        "slow" => {
            // A grandchild process: STOP must end it too.
            let marker = home.join("survivor");
            let mut child = Command::new(std::env::current_exe().unwrap())
                .arg("Read the file nothing")
                .env("FAKE_SURVIVOR", &marker)
                .spawn();
            thread::sleep(Duration::from_secs(40));
            if let Ok(child) = child.as_mut() {
                let _ = child.wait();
            }
        }
        // A grandchild that reports its own priority, until the test has seen what it needs.
        "priority" => {
            let status = Command::new(std::env::current_exe().unwrap())
                .arg("Read the file nothing")
                .env("FAKE_PRIORITY", &home)
                .status()
                .unwrap();
            assert!(status.success());
            report(&["task", "done", &task, "--result", "seen"]);
        }
        // Reports and ends while a process that it started runs on, as a build server does.
        "leaves-helper" => {
            Command::new(std::env::current_exe().unwrap())
                .arg("Read the file nothing")
                .env("FAKE_SURVIVOR", home.join("helper-survived"))
                .spawn()
                .unwrap();
            report(&["task", "done", &task, "--result", "did it"]);
        }
        "wait-for-pause" => {
            let go = home.join("go");
            let began = Instant::now();
            while !go.exists() && began.elapsed() < WAIT {
                thread::sleep(Duration::from_millis(50));
            }
            report(&["task", "done", &task, "--result", "did it"]);
        }
        _ => {}
    }
    0
}

fn git(folder: &Path, arguments: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(folder)
        .args(arguments)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {arguments:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

fn p4(folder: &Path, arguments: &[&str]) -> String {
    let output = Command::new("p4")
        .args(arguments)
        .current_dir(folder)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "p4 {arguments:?}: {text}");
    text
}

/// Runs a command line in the platform's shell, with text on its standard input.
fn run_shell_with_input(line: &str, input: &str) -> Output {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new("cmd.exe");
        command.raw_arg(format!("/d /s /c \"{line}\""));
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new("sh");
        command.args(["-c", line]);
        command
    };
    with_input(&mut command, input)
}

fn with_input(command: &mut Command, input: &str) -> Output {
    use std::process::Stdio;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

const LINES: &str = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";

fn report_change(report: &impl Fn(&[&str]), task: &str, number: &str) {
    report(&[
        "task",
        "done",
        task,
        "--result",
        "done",
        "--changelist",
        number,
    ]);
}

/// A second workspace submits a new revision of a file. `environment` is added to this process's.
fn someone_submits(base: &Path, environment: &[(&str, String)], name: &str, text: &str) {
    let root = base.join("someone");
    fs::create_dir_all(&root).unwrap();
    let theirs = |arguments: &[&str]| {
        let mut command = Command::new("p4");
        command
            .args(arguments)
            .current_dir(&root)
            .envs(environment.iter().map(|(k, v)| (k, v)))
            .env("P4CLIENT", "someone")
            .env("PWD", &root);
        command
    };
    let form = format!(
        "Client: someone\nRoot: {}\nView:\n\t//depot/... //someone/...\n",
        root.display()
    );
    assert!(
        with_input(&mut theirs(&["client", "-i"]), &form)
            .status
            .success()
    );
    for arguments in [
        vec!["sync", name],
        vec!["edit", name],
        vec!["submit", "-d", "theirs", name],
    ] {
        if arguments[0] == "submit" {
            writable(&root.join(name));
            fs::write(root.join(name), text).unwrap();
        }
        let output = theirs(&arguments).output().unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
    }
}

/// Makes the throwaway server fail every command, as one that is down does.
fn server_away(base: &Path) {
    let root = base.join("p4root");
    wait_until("the server to stop", || {
        fs::rename(&root, base.join("p4root.away")).is_ok()
    });
    fs::write(&root, "not a folder").unwrap();
}

fn server_back(base: &Path) {
    let root = base.join("p4root");
    fs::remove_file(&root).unwrap();
    wait_until("the server to start", || {
        fs::rename(base.join("p4root.away"), &root).is_ok()
    });
}

/// "**Your changelist is 12.**"
fn given_changelist(prompt: &str) -> String {
    prompt
        .split("**Your changelist is ")
        .nth(1)
        .and_then(|rest| rest.split('.').next())
        .expect("the prompt names the changelist")
        .to_string()
}

fn tagged(output: &str, field: &str) -> String {
    let prefix = format!("... {field} ");
    output
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .expect("the field")
        .trim()
        .to_string()
}

#[allow(clippy::permissions_set_readonly_false)]
fn writable(path: &(impl MaybePath + ?Sized)) {
    let Some(path) = path.path() else {
        return;
    };
    let mut permissions = fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions).unwrap();
}

trait MaybePath {
    fn path(&self) -> Option<&Path>;
}

impl MaybePath for PathBuf {
    fn path(&self) -> Option<&Path> {
        Some(self)
    }
}

impl MaybePath for Option<PathBuf> {
    fn path(&self) -> Option<&Path> {
        self.as_deref()
    }
}

fn append(path: &Path, line: &str) {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{line}").unwrap();
}

// ---- the test rig ----

struct Rig {
    environment: Vec<(&'static str, String)>,
    _root: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
}

impl Rig {
    fn new() -> Self {
        Self::with_config("")
    }

    fn with_config(extra: &str) -> Self {
        let root = tempfile::tempdir().unwrap();
        // A space in the path catches quoting mistakes.
        let home = root.path().join("auto pilot");
        let project = root.path().join("my project");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&project).unwrap();
        // macOS temporary folders sit behind a symbolic link, and a process reports the resolved path.
        #[cfg(unix)]
        let project = fs::canonicalize(project).unwrap();
        let me = std::env::current_exe()
            .unwrap()
            .display()
            .to_string()
            .replace('\\', "/");
        let mut config = String::from(
            "default_agent = \"fake\"\n[worker]\npoll_millis = 20\nfast_failure_seconds = 0\nbackoff_start_seconds = 0\nlimit_cooldown_seconds = 1\n",
        );
        for name in ["fake", "spare"] {
            config.push_str(&format!(
                "[agents.{name}]\ncommands = [\"{me}\"]\nargs = [\"{{prompt}}\", \"{name}\"]\n"
            ));
        }
        config.push_str(extra);
        fs::write(home.join("config.toml"), config).unwrap();
        Self {
            environment: vec![("AUTOPILOT_DESKTOP", "off".to_string())],
            _root: root,
            home,
            project,
        }
    }

    /// Makes the project a git repository with one commit.
    fn with_git(self) -> Self {
        git(&self.project, &["init", "-q", "-b", "main"]);
        git(&self.project, &["config", "user.name", "Test"]);
        git(
            &self.project,
            &["config", "user.email", "test@example.invalid"],
        );
        git(&self.project, &["config", "commit.gpgsign", "false"]);
        fs::write(self.project.join("readme.txt"), "project\n").unwrap();
        git(&self.project, &["add", "-A"]);
        git(&self.project, &["commit", "-q", "-m", "start"]);
        self
    }

    /// Makes the project a workspace of a throwaway Perforce server. `false` when no server program is
    /// named in AUTOPILOT_TEST_P4D. Every setting is explicit, so that no real server can be reached.
    fn with_perforce(&mut self) -> bool {
        let Ok(server) = std::env::var("AUTOPILOT_TEST_P4D") else {
            return false;
        };
        let base = self.home.parent().unwrap().to_path_buf();
        let root = base.join("p4root");
        fs::create_dir_all(&root).unwrap();
        let text = |path: PathBuf| path.display().to_string();
        self.environment = vec![
            ("AUTOPILOT_DESKTOP", "off".into()),
            ("P4PORT", format!("rsh:{server} -r {} -i", root.display())),
            ("P4USER", "tester".into()),
            ("P4CLIENT", "sandbox".into()),
            ("P4CHARSET", "none".into()),
            ("P4CONFIG", "none".into()),
            ("P4PASSWD", String::new()),
            ("P4ENVIRO", text(base.join("p4enviro"))),
            ("P4TICKETS", text(base.join("p4tickets"))),
        ];
        let form = format!(
            "Client: sandbox\nRoot: {}\nView:\n\t//depot/... //sandbox/...\n",
            self.project.display()
        );
        let mut client = self.p4_command(&["client", "-i"]);
        let mut child = client.stdin(std::process::Stdio::piped()).spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(form.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        for name in ["a.txt", "user.txt"] {
            fs::write(self.project.join(name), "first\n").unwrap();
        }
        self.p4(&["add", "a.txt", "user.txt"]);
        self.p4(&["submit", "-d", "start"]);
        // The user's own unfinished work, in the default changelist.
        self.p4(&["edit", "user.txt"]);
        writable(&self.project.join("user.txt"));
        fs::write(self.project.join("user.txt"), "the user's edit\n").unwrap();
        true
    }

    fn p4_command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new("p4");
        command
            .args(arguments)
            .current_dir(&self.project)
            .env("PWD", &self.project)
            .envs(self.environment.iter().map(|(k, v)| (k, v)));
        command
    }

    fn p4(&self, arguments: &[&str]) -> String {
        let output = self.p4_command(arguments).output().unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "p4 {arguments:?}: {text}");
        text
    }

    /// A real delay between tries, so that the waiting state can be seen.
    fn retry_after_a_second(&self) {
        let settings = self.home.join("config.toml");
        let text = fs::read_to_string(&settings).unwrap();
        let slower = text.replace("backoff_start_seconds = 0", "backoff_start_seconds = 1");
        fs::write(&settings, slower).unwrap();
    }

    fn script_for(&self, task: &str, lines: &[&str]) {
        fs::write(self.home.join(format!("script-{task}")), lines.join("\n")).unwrap();
    }

    fn folder_of(&self, task: &str) -> Vec<String> {
        fs::read_to_string(self.home.join("folders"))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.split_once('|'))
            .filter(|(id, _)| *id == task)
            .map(|(_, folder)| folder.to_string())
            .collect()
    }

    fn script(&self, lines: &[&str]) {
        fs::write(self.home.join("script"), lines.join("\n")).unwrap();
    }

    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.home.join("calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn command(&self, arguments: &[&str]) -> Command {
        let mut command = Command::new(AUTOPILOT);
        command
            .args(arguments)
            .current_dir(&self.project)
            // A stale value, as a shell in another folder would leave it.
            .env("PWD", self.home.parent().unwrap())
            .env("AUTOPILOT_HOME", &self.home)
            .env_remove("AUTOPILOT_JOB")
            .env_remove("AUTOPILOT_SESSION")
            .env_remove("AUTOPILOT_TEAMS_WEBHOOK")
            .env_remove("AUTOPILOT_SLACK_WEBHOOK")
            .env_remove("AUTOPILOT_NTFY_URL")
            .env_remove("AUTOPILOT_NTFY_TOKEN")
            .env_remove("AUTOPILOT_TASK")
            .env_remove("AUTOPILOT_LANE")
            // Without these, each run would ask git and the Azure CLI who the developer is.
            .env("AUTOPILOT_DEVELOPER_NAME", "Test Developer")
            .env("AUTOPILOT_DEVELOPER_EMAIL", "test@example.com")
            .envs(self.environment.iter().map(|(k, v)| (k, v)));
        command
    }

    fn autopilot(&self, arguments: &[&str]) -> Output {
        self.command(arguments).output().unwrap()
    }

    fn ok(&self, arguments: &[&str]) -> String {
        let output = self.autopilot(arguments);
        assert!(
            output.status.success(),
            "autopilot {arguments:?}: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn create(&self, extra: serde_json::Value) -> JobDir {
        let mut plan = serde_json::json!({
            "title": "Test job",
            "goal": "Reach the goal",
            "acceptance": "It is reached",
            "tasks": [{ "title": "only task" }]
        });
        for (key, value) in extra.as_object().unwrap() {
            plan[key] = value.clone();
        }
        let file = self.home.join("plan.json");
        fs::write(&file, plan.to_string()).unwrap();
        self.ok(&["job", "create", "--from", file.to_str().unwrap()]);
        let home = Home::new(&self.home);
        let (dir, _) = home.list_jobs().unwrap().pop().unwrap();
        dir
    }

    fn run(&self, job: &JobDir) -> JobStatus {
        self.autopilot(&["run", &job.id]);
        let status = job.load_state().unwrap().status;
        let log = fs::read_to_string(job.worker_log()).unwrap_or_default();
        println!("--- {} ended {status:?}\n{log}", job.id);
        status
    }
}

/// A test that fails must not leave a background worker running.
impl Drop for Rig {
    fn drop(&mut self) {
        // A team worker may have been started in the background.
        let team = self.home.join("teams");
        if team.is_dir() {
            let _ = fs::write(team.join("stop"), "stop");
            // Its lock is free when it has ended.
            let began = Instant::now();
            let lock = team.join("work.lock");
            while lock.is_file()
                && autopilot::store::try_lock(&lock).is_ok_and(|held| held.is_none())
                && began.elapsed() < Duration::from_secs(15)
            {
                thread::sleep(Duration::from_millis(100));
            }
        }
        let Ok(jobs) = Home::new(&self.home).list_jobs() else {
            return;
        };
        for (job, _) in jobs.iter().filter(|(job, _)| job.is_running()) {
            let _ = fs::write(job.stop_file(), "stop");
            let began = Instant::now();
            while job.is_running() && began.elapsed() < Duration::from_secs(15) {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

fn tasks(job: &JobDir) -> Vec<Task> {
    job.queue().tasks().unwrap()
}

/// A verify command that succeeds when the file exists.
fn exists(file: &str) -> String {
    if cfg!(windows) {
        format!("if exist \"{file}\" (exit 0) else (echo missing {file} & exit 1)")
    } else {
        format!("test -f \"{file}\" || {{ echo missing {file}; exit 1; }}")
    }
}

fn wait_until(what: &str, mut check: impl FnMut() -> bool) {
    let began = Instant::now();
    while !check() {
        assert!(began.elapsed() < WAIT, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(50));
    }
}

// ---- the tests ----

fn completes_a_job() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({
        "tasks": [
            { "title": "first", "verify": exists("T1.ok") },
            { "title": "second" }
        ],
        "hooks": { "after_task": "echo hook >> hooks.txt" }
    }));
    rig.script(&["fake work", "fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert!(tasks(&job).iter().all(|t| t.status == Status::Done));
    assert_eq!(
        rig.calls(),
        ["fake T1 work", "fake T2 done", "fake  complete"]
    );
    assert_eq!(job.load_state().unwrap().summary, "all checked");
    let hooks = fs::read_to_string(rig.project.join("hooks.txt")).unwrap();
    assert_eq!(hooks.lines().count(), 2);
}

fn a_failed_verify_reopens_the_task() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({
        "tasks": [{ "title": "checked", "verify": exists("T1.ok") }]
    }));
    // The first session claims success without doing the work.
    rig.script(&["fake done", "fake work", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let task = &tasks(&job)[0];
    assert_eq!((task.status, task.attempts), (Status::Done, 1));
    assert!(
        task.last_failure.contains("missing T1.ok"),
        "{}",
        task.last_failure
    );
    let second = fs::read_to_string(job.logs_dir().join("session-0002.md")).unwrap();
    assert!(second.contains("The last attempt failed"));
}

fn silent_sessions_block_the_task() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({ "auto_decide": false }));
    rig.script(&[
        "fake nothing",
        "fake nothing",
        "fake nothing",
        "fake nothing",
    ]);
    assert_eq!(rig.run(&job), JobStatus::NeedsInput);
    let task = &tasks(&job)[0];
    assert_eq!((task.status, task.attempts), (Status::Blocked, 3));
    assert_eq!(rig.calls().len(), 4, "three attempts and one review");

    // The user opens the task again and the job goes on.
    rig.ok(&["task", "reopen", "T1", "--job", &job.id]);
    rig.script(&["fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
}

fn a_usage_limit_costs_no_attempt() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({ "limits": { "max_sessions": 2, "max_attempts": 1 } }));
    rig.script(&["fake limit", "fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert_eq!(tasks(&job)[0].attempts, 0);
}

fn a_fallback_agent_takes_over() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({ "fallback": [{ "agent": "spare" }] }));
    rig.script(&["fake long-limit", "spare done", "spare complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert_eq!(tasks(&job)[0].attempts, 0);
}

fn the_api_key_is_used_first_then_the_plan() {
    let me = std::env::current_exe()
        .unwrap()
        .display()
        .to_string()
        .replace('\\', "/");
    // Both run the fake program. The second name is the one that autopilot would give the API agent.
    let rig = Rig::with_config(&format!(
        "[claude_api]\nkey = \"test-key\"\n[agents.claude]\ncommands = [\"{me}\"]\nargs = [\"{{prompt}}\", \"claude\"]\n[agents.claude-api]\ncommands = [\"{me}\"]\nargs = [\"{{prompt}}\", \"claude-api\"]\n"
    ));
    // "wait" keeps a task with its agent, but never holds it at an empty API credit.
    let job = rig.create(serde_json::json!({
        "roles": { "default": { "agent": "claude" } }, "on_limit": "wait"
    }));
    rig.script(&["claude-api credit", "claude done", "claude complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert_eq!(tasks(&job)[0].attempts, 0);
    // Only the API session got the key.
    let keys = fs::read_to_string(rig.home.join("keys")).unwrap();
    assert_eq!(keys.trim(), "test-key");
    assert!(!rig.ok(&["config", "show"]).contains("test-key"));
}

fn the_orchestrator_checks_each_task() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({ "orchestrator": "spare" }));
    // The check finds a problem and adds a task, which is checked too. The final review is the
    // orchestrator's.
    rig.script(&[
        "fake done",
        "spare add",
        "spare done",
        "fake done",
        "spare done",
        "spare complete",
    ]);
    // "add" only adds a task, so the check runs once more and then reports.
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let kinds: Vec<autopilot::store::Kind> = tasks(&job).iter().map(|t| t.kind).collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|k| **k == autopilot::store::Kind::Check)
            .count(),
        2
    );
    assert!(tasks(&job).iter().all(|t| !t.needs_check));
}

fn blocked_tasks_are_decided_by_another_model() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({}));
    rig.script(&[
        "fake block",
        "fake nothing",
        "fake decide",
        "fake done",
        "fake complete",
    ]);
    // The first task is T1 or whatever the rig names it: the fake decider reads its id from this file.
    fs::write(rig.home.join("blocked-id"), tasks(&job)[0].id.clone()).unwrap();
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let all = tasks(&job);
    assert!(all.iter().any(|t| t.kind == autopilot::store::Kind::Decide));
    let first = all.iter().find(|t| t.id == "T1").unwrap();
    assert_eq!(first.status, Status::Done);
    assert!(
        first.details.contains("use the test key"),
        "{}",
        first.details
    );

    // With the setting off, the same job waits for the user.
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({ "auto_decide": false }));
    rig.script(&["fake block", "fake nothing"]);
    assert_eq!(rig.run(&job), JobStatus::NeedsInput);
    assert!(
        tasks(&job)
            .iter()
            .all(|t| t.kind != autopilot::store::Kind::Decide)
    );
}

fn no_credit_and_no_fallback_fails() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake credit"]);
    assert_eq!(rig.run(&job), JobStatus::Failed);
    assert!(job.load_state().unwrap().summary.contains("no credit"));
}

fn the_review_can_add_work() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake done", "fake add", "fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert_eq!(tasks(&job).len(), 2);
    assert_eq!(job.load_state().unwrap().review_rounds, 2);
}

fn the_job_verify_gates_completion() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({ "verify": exists("job.ok") }));
    rig.script(&[
        "fake done",
        "fake complete",
        "fake fix-job",
        "fake complete",
    ]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert_eq!(tasks(&job).len(), 2);
}

fn command_tasks_run_without_an_agent() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({
        "tasks": [
            { "title": "good", "kind": "command", "command": "echo fine" },
            { "title": "bad", "kind": "command", "command": exists("T2.ok") }
        ]
    }));
    rig.script(&["fake work", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    // Only the failed command needed an agent.
    assert_eq!(rig.calls(), ["fake T2 work", "fake  complete"]);
    assert!(tasks(&job)[0].result.contains("fine"));
}

fn limits_end_the_job() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({
        "limits": { "max_attempts": 10, "max_no_progress": 2 }
    }));
    rig.script(&["fake nothing", "fake nothing", "fake nothing"]);
    assert_eq!(rig.run(&job), JobStatus::Failed);
    assert_eq!(rig.calls().len(), 2);

    let rig = Rig::new();
    let job = rig.create(serde_json::json!({
        "limits": { "max_sessions": 1 },
        "tasks": [{ "title": "a" }, { "title": "b" }]
    }));
    rig.script(&["fake done", "fake done"]);
    assert_eq!(rig.run(&job), JobStatus::Failed);
    assert_eq!(rig.calls().len(), 1);
}

fn start_detaches_and_stop_kills_the_session() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake slow"]);
    let began = Instant::now();
    // `output` waits until every holder of the pipes ends: a worker that inherits them would block it.
    rig.ok(&["start", &job.id]);
    assert!(
        began.elapsed() < Duration::from_secs(20),
        "start did not return at once"
    );
    assert!(job.is_running());
    wait_until("the session", || !rig.calls().is_empty());
    assert!(rig.ok(&["status"]).contains("running"));

    // A second worker in the same folder is refused.
    let other = rig.create(serde_json::json!({}));
    assert!(!rig.autopilot(&["start", &other.id]).status.success());

    let stopping = Instant::now();
    rig.ok(&["stop", &job.id]);
    assert!(stopping.elapsed() < Duration::from_secs(15));
    assert!(!job.is_running());
    assert_eq!(job.load_state().unwrap().status, JobStatus::Stopped);
    let task = &tasks(&job)[0];
    assert_eq!((task.status, task.attempts), (Status::Active, 0));
    thread::sleep(SURVIVOR_DELAY + Duration::from_secs(2));
    assert!(
        !rig.home.join("survivor").exists(),
        "a grandchild survived STOP"
    );
}

fn stop_during_verify_costs_no_attempt() {
    let rig = Rig::new();
    let slow = if cfg!(windows) {
        "ping -n 30 127.0.0.1 >nul"
    } else {
        "sleep 30"
    };
    let job = rig.create(serde_json::json!({ "tasks": [{ "title": "a", "verify": slow }] }));
    rig.script(&["fake done"]);
    rig.ok(&["start", &job.id]);
    wait_until("the verify command", || {
        job.logs_dir().join("verify-T1-0001.out").exists()
    });
    rig.ok(&["stop", &job.id]);
    assert_eq!(job.load_state().unwrap().status, JobStatus::Stopped);
    let task = &tasks(&job)[0];
    assert_eq!((task.status, task.attempts), (Status::Active, 0));
}

fn pause_waits_for_the_session() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({ "tasks": [{ "title": "a" }, { "title": "b" }] }));
    rig.script(&["fake wait-for-pause"]);
    rig.ok(&["start", &job.id]);
    wait_until("the session", || !rig.calls().is_empty());
    rig.ok(&["pause", &job.id]);
    fs::write(rig.home.join("go"), "go").unwrap();
    wait_until("the pause", || !job.is_running());
    assert_eq!(job.load_state().unwrap().status, JobStatus::Paused);
    let states: Vec<Status> = tasks(&job).iter().map(|t| t.status).collect();
    assert_eq!(states, [Status::Done, Status::Open]);
}

fn sessions_cannot_control_workers() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({}));
    for arguments in [["start", job.id.as_str()], ["run", job.id.as_str()]] {
        let output = rig
            .command(&arguments)
            .env("AUTOPILOT_SESSION", "1")
            .output()
            .unwrap();
        assert!(!output.status.success());
    }
    assert!(!rig.autopilot(&["job", "show", "../.."]).status.success());
}

/// A web server that keeps every request: its first line, headers and body.
fn web_server() -> (String, Arc<Mutex<Vec<String>>>) {
    web_server_answering("")
}

/// Keeps each request, and answers all of them with `answer`.
fn web_server_answering(answer: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = received.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut length = 0;
            let mut request = String::new();
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((name, value)) = line.split_once(':')
                    && name.eq_ignore_ascii_case("content-length")
                {
                    length = value.trim().parse().unwrap();
                }
                request.push_str(&line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            request.push_str(&String::from_utf8(body).unwrap());
            sink.lock().unwrap().push(request);
            let _ = write!(
                reader.get_mut(),
                "HTTP/1.1 202 Accepted\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                answer.len()
            );
        }
    });
    (address, received)
}

fn notes_reach_the_webhook() {
    let (address, received) = web_server();
    let url = format!("{address}/secret-token");
    let rig = Rig::with_config(&format!("[notify]\nslack_webhook = \"{url}\"\n"));
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let notes = received.lock().unwrap().join("\n");
    for event in ["started", "task T1 done", "completed", "all checked"] {
        assert!(notes.contains(event), "no '{event}' note in {notes}");
    }
    // The URL is a secret: it appears in no file of the job and in no `config show`.
    for entry in walk(job.root()) {
        let text = String::from_utf8_lossy(&fs::read(&entry).unwrap()).into_owned();
        assert!(!text.contains("secret-token"), "{}", entry.display());
    }
    assert!(!rig.ok(&["config", "show"]).contains("secret-token"));
}

/// The ids of `task list`, in the order of the queue.
fn queue_order(rig: &Rig) -> Vec<String> {
    rig.ok(&["task", "list"])
        .lines()
        .filter_map(|line| line.split_whitespace().nth(1).map(str::to_string))
        .collect()
}

fn tasks_are_read_edited_cancelled_and_listed_short() {
    let rig = Rig::new();
    rig.create(serde_json::json!({
        "tasks": [{ "title": "a", "details": "first" }, { "title": "b" }, { "title": "c" }]
    }));
    // show
    assert_eq!(
        rig.ok(&["task", "show", "T1", "--field", "details"]).trim(),
        "first"
    );
    let shown: serde_json::Value =
        serde_json::from_str(&rig.ok(&["task", "show", "T1", "--json"])).unwrap();
    assert_eq!(shown["title"], "a");
    assert!(rig.ok(&["task", "show", "T1"]).contains("details"));
    assert!(
        !rig.autopilot(&["task", "show", "T1", "--field", "nope"])
            .status
            .success()
    );
    // append, and text from standard input
    rig.ok(&["task", "set", "T1", "--append-details", "second"]);
    assert_eq!(
        rig.ok(&["task", "show", "T1", "--field", "details"]).trim(),
        "first\n\nsecond"
    );
    let output = with_input(
        &mut rig.command(&["task", "set", "T1", "--append-details-file", "-"]),
        "third\n",
    );
    assert!(output.status.success());
    assert!(
        rig.ok(&["task", "show", "T1", "--field", "details"])
            .trim()
            .ends_with("second\n\nthird")
    );
    // the dependency label
    rig.ok(&["task", "add", "--id", "X", "--title", "x", "--after", "T3"]);
    assert!(
        !rig.autopilot(&["task", "move", "X", "--before", "T1"])
            .status
            .success()
    );
    rig.ok(&["task", "set", "X", "--no-dependency"]);
    rig.ok(&["task", "move", "X", "--before", "T1"]);
    assert_eq!(queue_order(&rig), ["X", "T1", "T2", "T3"]);
    // A refused change changes nothing, not even the details that came with it.
    let refused = rig.autopilot(&["task", "set", "T1", "--after", "T2", "--details", "x"]);
    assert!(!refused.status.success());
    assert!(
        !rig.ok(&["task", "show", "T1", "--field", "details"])
            .contains('x')
    );
    // several tasks in one move keep their order
    rig.ok(&["task", "move", "T3", "T2", "--before", "X"]);
    assert_eq!(queue_order(&rig), ["T3", "T2", "X", "T1"]);
    rig.ok(&["task", "set", "T1", "--after", "T2"]);
    assert_eq!(
        rig.ok(&["task", "show", "T1", "--field", "depends_on"])
            .trim(),
        "T2"
    );
    // retitle and cancel
    rig.ok(&["task", "retitle", "X", "new title"]);
    assert_eq!(
        rig.ok(&["task", "show", "X", "--field", "title"]).trim(),
        "new title"
    );
    rig.ok(&["task", "cancel", "X", "--reason", "no longer needed"]);
    assert_eq!(
        rig.ok(&["task", "show", "X", "--field", "status"]).trim(),
        "cancelled"
    );
    let status = rig.ok(&["status", "--compact"]);
    assert!(status.contains("0/4 done"), "{status}");
    // short listings
    let order = rig.ok(&["task", "order", "--limit", "2"]);
    assert_eq!(order.lines().count(), 2, "{order}");
    let from: serde_json::Value =
        serde_json::from_str(&rig.ok(&["task", "order", "--from", "T2", "--json"])).unwrap();
    assert_eq!(from[0]["id"], "T2");
    let list = rig.ok(&["task", "list", "--done", "--since", "1h", "--json"]);
    let list: serde_json::Value = serde_json::from_str(&list).unwrap();
    assert_eq!(list[0]["id"], "X");
    assert!(rig.ok(&["task", "list", "--id-prefix", "t"]).contains("T1"));
}

fn tasks_can_be_renamed_and_linked_queues_stay_in_sync() {
    let rig = Rig::new();
    let dir_a = rig.create(serde_json::json!({
        "tasks": [
            { "title": "first" },
            { "title": "second", "depends_on": ["T1"] },
            { "title": "third" },
            { "title": "fourth" },
            { "title": "fifth" }
        ]
    }));
    let job_a = dir_a.id.clone();

    // Link a second job in another project to T1 of job_a.
    let project_b = rig._root.path().join("project-b");
    fs::create_dir_all(&project_b).unwrap();
    rig.ok(&["link", "add", "proj-a", rig.project.to_str().unwrap()]);
    let plan_b = rig._root.path().join("plan-b.json");
    fs::write(
        &plan_b,
        serde_json::to_string_pretty(&serde_json::json!({
            "title": "Job B",
            "goal": "Wait for proj-a",
            "acceptance": "Done",
            "agent": "fake",
            "perforce": "off",
            "tasks": [
                { "title": "consume", "depends_on": ["proj-a:T1"] }
            ]
        }))
        .unwrap(),
    )
    .unwrap();
    let out_b = rig.ok(&[
        "job",
        "create",
        "--from",
        plan_b.to_str().unwrap(),
        "--workdir",
        project_b.to_str().unwrap(),
    ]);
    let job_b = out_b
        .lines()
        .find_map(|l| {
            l.strip_prefix("Created job ")
                .or_else(|| l.split("Created job ").nth(1))
        })
        .and_then(|s| s.split_whitespace().next())
        .unwrap()
        .to_string();
    let dir_b = Home::new(rig.home.clone()).open_job(&job_b).unwrap();

    // Sidecar files and conflict_task in state.json should follow the rename.
    let loaded_a = dir_a.load_job().unwrap();
    fs::create_dir_all(&loaded_a.temp).unwrap();
    fs::write(dir_a.root().join("p4-T1.json"), "{}\n").unwrap();
    fs::write(dir_a.root().join("p4-T2.json"), "{\"joined\":\"T1\"}\n").unwrap();
    fs::write(dir_a.root().join("baseline-T1.json"), "{}\n").unwrap();
    fs::write(dir_a.root().join("requests-T1.json"), "[]\n").unwrap();
    fs::write(loaded_a.temp.join("description-T1.txt"), "desc\n").unwrap();
    let mut state_a = dir_a.load_state().unwrap();
    state_a.lanes.insert(
        "side".into(),
        autopilot::store::LaneState {
            root: rig._root.path().join("wt"),
            branch: "b".into(),
            conflict_task: Some("T1".into()),
        },
    );
    dir_a.save_state(&state_a).unwrap();

    // Rename ID only, verify dependencies, links, sidecar files, and state.
    let said = rig.ok(&["task", "rename", "T1", "API-1", "--job", &job_a]);
    assert!(said.contains("API-1"), "{said}");
    assert!(said.contains("1 link(s)"), "{said}");
    assert_eq!(queue_order(&rig), ["API-1", "T2", "T3", "T4", "T5"]);
    assert_eq!(
        rig.ok(&[
            "task",
            "show",
            "T2",
            "--field",
            "depends_on",
            "--job",
            &job_a
        ])
        .trim(),
        "API-1"
    );
    assert_eq!(
        rig.ok(&["task", "show", "T1", "--field", "after", "--job", &job_b])
            .trim(),
        "proj-a:API-1"
    );
    assert_eq!(dir_b.queue().get("T1").unwrap().after[0].task, "API-1");
    assert!(dir_a.root().join("p4-API-1.json").exists());
    assert!(!dir_a.root().join("p4-T1.json").exists());
    assert!(
        fs::read_to_string(dir_a.root().join("p4-T2.json"))
            .unwrap()
            .contains("\"API-1\"")
    );
    assert!(dir_a.root().join("baseline-API-1.json").exists());
    assert!(dir_a.root().join("requests-API-1.json").exists());
    assert!(loaded_a.temp.join("description-API-1.txt").exists());
    assert_eq!(
        dir_a.load_state().unwrap().lanes["side"]
            .conflict_task
            .as_deref(),
        Some("API-1")
    );

    // Rename ID + title together, then title-only via `task rename --title` and `task set --title`.
    rig.ok(&[
        "task", "rename", "API-1", "API-2", "--title", "New API", "--job", &job_a,
    ]);
    assert_eq!(
        rig.ok(&["task", "show", "API-2", "--field", "title", "--job", &job_a])
            .trim(),
        "New API"
    );
    assert_eq!(
        rig.ok(&[
            "task",
            "show",
            "T2",
            "--field",
            "depends_on",
            "--job",
            &job_a
        ])
        .trim(),
        "API-2"
    );
    assert_eq!(dir_b.queue().get("T1").unwrap().after[0].task, "API-2");

    rig.ok(&[
        "task",
        "rename",
        "API-2",
        "--title",
        "Title via rename",
        "--job",
        &job_a,
    ]);
    assert_eq!(
        rig.ok(&["task", "show", "API-2", "--field", "title", "--job", &job_a])
            .trim(),
        "Title via rename"
    );

    rig.ok(&[
        "task",
        "set",
        "API-2",
        "--title",
        "Title via set",
        "--job",
        &job_a,
    ]);
    assert_eq!(
        rig.ok(&["task", "show", "API-2", "--field", "title", "--job", &job_a])
            .trim(),
        "Title via set"
    );
    // Empty --title on `task set` is refused without mutating other fields.
    assert!(
        !rig.autopilot(&[
            "task",
            "set",
            "API-2",
            "--title",
            "   ",
            "--details",
            "should-not-write",
            "--job",
            &job_a
        ])
        .status
        .success()
    );
    assert!(
        !rig.ok(&[
            "task", "show", "API-2", "--field", "details", "--job", &job_a
        ])
        .contains("should-not-write")
    );

    // Done, blocked and cancelled tasks can be renamed.
    rig.ok(&[
        "task", "done", "T3", "--result", "finished", "--job", &job_a,
    ]);
    rig.ok(&["task", "rename", "T3", "DONE-3", "--job", &job_a]);
    assert_eq!(
        rig.ok(&[
            "task", "show", "DONE-3", "--field", "status", "--job", &job_a
        ])
        .trim(),
        "done"
    );
    rig.ok(&[
        "task", "block", "T4", "--reason", "waiting", "--job", &job_a,
    ]);
    rig.ok(&["task", "rename", "T4", "BLK-4", "--job", &job_a]);
    assert_eq!(
        rig.ok(&[
            "task", "show", "BLK-4", "--field", "status", "--job", &job_a
        ])
        .trim(),
        "blocked"
    );
    rig.ok(&["task", "cancel", "T5", "--reason", "skip", "--job", &job_a]);
    rig.ok(&["task", "rename", "T5", "CAN-5", "--job", &job_a]);
    assert_eq!(
        rig.ok(&[
            "task", "show", "CAN-5", "--field", "status", "--job", &job_a
        ])
        .trim(),
        "cancelled"
    );

    // Active, reported and delivering tasks cannot be renamed.
    for status in [
        autopilot::store::Status::Active,
        autopilot::store::Status::Reported,
        autopilot::store::Status::Delivering,
    ] {
        dir_a
            .queue()
            .update("T2", |t| {
                t.status = status;
                Ok(())
            })
            .unwrap();
        assert!(
            !rig.autopilot(&["task", "rename", "T2", "LIVE-2", "--job", &job_a])
                .status
                .success(),
            "{status:?}"
        );
    }
    dir_a
        .queue()
        .update("T2", |t| {
            t.status = autopilot::store::Status::Open;
            Ok(())
        })
        .unwrap();

    // Duplicate ID, invalid ID, and running inside a worker session are refused.
    assert!(
        !rig.autopilot(&["task", "rename", "T2", "api-2", "--job", &job_a])
            .status
            .success()
    );
    assert!(
        !rig.autopilot(&["task", "rename", "T2", "bad:id", "--job", &job_a])
            .status
            .success()
    );
    let in_session = rig
        .command(&["task", "rename", "T2", "SESSION-2", "--job", &job_a])
        .env("AUTOPILOT_SESSION", "1")
        .output()
        .unwrap();
    assert!(!in_session.status.success());
}

fn tasks_are_placed_moved_and_given_priority() {
    let rig = Rig::new();
    rig.create(serde_json::json!({
        "tasks": [{ "title": "a" }, { "title": "b" }, { "title": "c" }]
    }));
    assert_eq!(queue_order(&rig), ["T1", "T2", "T3"]);
    rig.ok(&[
        "task", "add", "--id", "after1", "--title", "x", "--after", "T1",
    ]);
    rig.ok(&[
        "task", "add", "--id", "before3", "--title", "y", "--before", "T3",
    ]);
    assert_eq!(queue_order(&rig), ["T1", "after1", "T2", "before3", "T3"]);
    // An order behind a task takes its place, and does not jump the queue.
    rig.ok(&["task", "order", "do it", "--id", "ord", "--after", "T2"]);
    assert_eq!(
        queue_order(&rig),
        ["T1", "after1", "T2", "ord", "before3", "T3"]
    );
    rig.ok(&["task", "add", "--id", "first", "--title", "p", "--priority"]);
    assert_eq!(queue_order(&rig)[0], "first");
    // A move, and a priority task that is moved stands where it is put.
    rig.ok(&["task", "move", "T3", "--before", "T1"]);
    let said = rig.ok(&["task", "move", "first", "--after", "T3"]);
    assert!(said.contains("priority"), "{said}");
    assert_eq!(
        queue_order(&rig),
        ["T3", "first", "T1", "after1", "T2", "ord", "before3"]
    );
    // Refused, and nothing changed: after1 waits for T1; ord waits for T2.
    for refused in [
        vec!["task", "move", "T1", "--after", "after1"],
        vec!["task", "move", "ord", "--before", "T2"],
        vec!["task", "move", "T2", "--before", "T2"],
        vec![
            "task", "add", "--title", "z", "--before", "T3", "--after", "T2",
        ],
        vec![
            "task",
            "add",
            "--title",
            "z",
            "--priority",
            "--before",
            "T3",
        ],
    ] {
        assert!(!rig.autopilot(&refused).status.success(), "{refused:?}");
    }
    assert_eq!(queue_order(&rig).len(), 7, "nothing was added");
    // A session may not give priority, or put a task before another, or move one.
    for refused in [
        vec!["task", "add", "--title", "z", "--priority"],
        vec!["task", "add", "--title", "z", "--before", "T3"],
        vec!["task", "move", "T3", "--after", "T1"],
    ] {
        let mut command = rig.command(&refused);
        let output = command.env("AUTOPILOT_SESSION", "1").output().unwrap();
        assert!(!output.status.success(), "{refused:?}");
    }
    // A command task takes a place like any other.
    rig.ok(&[
        "task",
        "add",
        "--id",
        "build",
        "--title",
        "build",
        "--after",
        "T2",
        "--command",
        "exit 0",
    ]);
    let order = queue_order(&rig);
    let at = |id: &str| order.iter().position(|t| t == id).unwrap();
    assert_eq!(at("build"), at("T2") + 1, "{order:?}");
}

fn a_shared_setup_is_imported_offered_and_notes_say_who_sent_them() {
    let (address, received) = web_server_answering("{\"ok\":true,\"access_token\":\"minted\"}");
    let mut rig = Rig::new();
    rig.environment
        .push(("AUTOPILOT_DEVELOPER_NAME", "Ada Lovelace".into()));
    rig.environment
        .push(("AUTOPILOT_DEVELOPER_EMAIL", "ada@example.com".into()));
    let setup = |days: u32| {
        serde_json::json!({
            "bot": { "name": "team", "type": "teams", "tenant": "contoso", "app_id": "app-9",
                     "service_url": address, "login_url": address,
                     "secret_command": "echo setup-secret" },
            "project": { "channel": "19:team@thread.tacv2",
                         "storage": { "account": "acct", "container": "screens",
                                      "key_command": "echo dGVzdCBrZXk=", "url": address,
                                      "link_days": days } }
        })
        .to_string()
    };
    let file = rig.project.join("autopilot-bot.json");
    fs::write(&file, setup(30)).unwrap();
    // Without a terminal nothing is set up, and a line says how.
    let said = rig.ok(&["init"]);
    assert!(said.contains("bot import autopilot-bot.json"), "{said}");
    assert!(!rig.ok(&["bot", "list"]).contains("team:"));
    // Importing runs commands, so it asks, and without a terminal it wants --yes.
    assert!(
        !rig.autopilot(&["bot", "import", "autopilot-bot.json"])
            .status
            .success()
    );
    // A secret in the file is refused.
    fs::write(
        rig.project.join("bad.json"),
        setup(30).replace("\"tenant\"", "\"secret\":\"x\",\"tenant\""),
    )
    .unwrap();
    assert!(
        !rig.autopilot(&["bot", "import", "bad.json", "--yes"])
            .status
            .success()
    );
    let said = rig.ok(&["bot", "import", "autopilot-bot.json", "--yes"]);
    assert!(
        said.contains("echo setup-secret"),
        "the commands are shown: {said}"
    );
    assert!(rig.ok(&["bot", "list"]).contains("team: Teams"));
    // An approved file is kept in place without asking: take the choice away, and it comes back.
    rig.ok(&["bot", "unset", "--project"]);
    let said = rig.ok(&["init"]);
    assert!(said.contains("you approved this file before"), "{said}");
    assert!(rig.ok(&["bot", "list"]).contains("This project uses team"));
    // A changed file is asked about again, and not applied.
    fs::write(&file, setup(7)).unwrap();
    let said = rig.ok(&["init"]);
    assert!(said.contains("bot import autopilot-bot.json"), "{said}");
    assert!(rig.ok(&["bot", "list"]).contains("links work 30 days"));
    // The notes say who sent them, in the text and in the data of the message.
    fs::write(rig.project.join("p.png"), "a picture").unwrap();
    received.lock().unwrap().clear();
    rig.ok(&["notify", "test", "--picture", "p.png"]);
    let notes = received.lock().unwrap().join("\n");
    for part in [
        "client_secret=setup-secret",
        "Sent by Ada Lovelace (ada@example.com)",
        "autopilot-sender",
        "ada@example.com",
        "PUT /screens/",
    ] {
        assert!(notes.contains(part), "no '{part}' in {notes}");
    }
}

fn notes_go_through_the_shared_or_the_projects_own_bot() {
    // Both services get what they need from one answer.
    let (address, received) = web_server_answering("{\"ok\":true,\"access_token\":\"minted\"}");
    let mut rig = Rig::new();
    rig.environment
        .push(("AUTOPILOT_BOT_SLACK", "slack-secret".into()));
    let mut add = rig.command(&[
        "bot",
        "add",
        "company",
        "--type",
        "teams",
        "--tenant",
        "contoso",
        "--app-id",
        "app-1",
        "--channel",
        "19:shared@thread.tacv2",
        "--service-url",
        &address,
        "--login-url",
        &address,
    ]);
    let mut child = add.stdin(std::process::Stdio::piped()).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"teams-secret\n")
        .unwrap();
    assert!(child.wait().unwrap().success());
    rig.ok(&[
        "bot",
        "add",
        "chat",
        "--type",
        "slack",
        "--secret-env",
        "AUTOPILOT_BOT_SLACK",
        "--service-url",
        &address,
    ]);
    rig.ok(&["bot", "use", "company"]);
    // The Slack bot has no channel of its own, so a choice of it must name one.
    assert!(!rig.autopilot(&["bot", "use", "chat"]).status.success());
    rig.ok(&["bot", "use", "chat", "--channel", "C123", "--project"]);
    let take = || std::mem::take(&mut *received.lock().unwrap()).join("\n");

    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let notes = take();
    for part in [
        "/chat.postMessage",
        "Bearer slack-secret",
        "C123",
        "completed",
    ] {
        assert!(notes.contains(part), "no '{part}' in {notes}");
    }
    assert!(!notes.contains("19:shared"), "{notes}");

    // Without its own choice, the project shares the default bot.
    rig.ok(&["bot", "unset", "--project"]);
    rig.ok(&["notify", "test"]);
    let notes = take();
    for part in [
        "/contoso/oauth2/v2.0/token",
        "client_secret=teams-secret",
        "POST /v3/conversations HTTP",
        "\"channel\":{\"id\":\"19:shared@thread.tacv2\"}",
        "\"tenantId\":\"contoso\"",
        "\"id\":\"28:app-1\"",
        "Bearer minted",
    ] {
        assert!(notes.contains(part), "no '{part}' in {notes}");
    }

    // The same bot, in the project's own channel.
    rig.ok(&[
        "bot",
        "use",
        "company",
        "--channel",
        "19:own@thread.tacv2",
        "--project",
    ]);
    rig.ok(&["notify", "test"]);
    assert!(take().contains("\"channel\":{\"id\":\"19:own@thread.tacv2\"}"));
    assert!(rig.ok(&["doctor"]).contains("notes go to Teams bot"));

    rig.ok(&["bot", "use", "none", "--project"]);
    assert!(!rig.autopilot(&["notify", "test"]).status.success());
    assert_eq!(take(), "");

    // A secret can come from the output of a command, which is run where the worker runs.
    rig.ok(&[
        "bot",
        "add",
        "vault",
        "--type",
        "teams",
        "--tenant",
        "contoso",
        "--app-id",
        "app-3",
        "--channel",
        "19:vault@thread.tacv2",
        "--secret-command",
        "echo command-secret",
        "--service-url",
        &address,
        "--login-url",
        &address,
        "--storage-account",
        "acct",
        "--storage-container",
        "screens",
        "--storage-key-command",
        "echo dGVzdCBrZXk=",
        "--storage-url",
        &address,
    ]);
    rig.ok(&["bot", "use", "vault", "--project"]);
    take();
    fs::write(rig.project.join("vault.png"), "a picture").unwrap();
    rig.ok(&["notify", "test", "--picture", "vault.png"]);
    let notes = take();
    assert!(notes.contains("client_secret=command-secret"), "{notes}");
    assert!(notes.contains("PUT /screens/"), "{notes}");
    assert!(rig.ok(&["bot", "list"]).contains("secret from a command"));
    // A command that fails says so, and shows nothing that it printed.
    rig.ok(&[
        "bot",
        "add",
        "broken",
        "--type",
        "teams",
        "--tenant",
        "contoso",
        "--app-id",
        "app-4",
        "--channel",
        "19:broken@thread.tacv2",
        "--secret-command",
        "echo shown-by-mistake && exit 7",
    ]);
    rig.ok(&["bot", "use", "broken", "--project"]);
    let failed = rig.autopilot(&["notify", "test"]);
    let said = String::from_utf8_lossy(&failed.stdout).into_owned()
        + &String::from_utf8_lossy(&failed.stderr);
    assert!(
        !failed.status.success() && said.contains("exit code 7"),
        "{said}"
    );
    assert!(!said.contains("shown-by-mistake"), "{said}");
    rig.ok(&["bot", "unset", "--project"]);

    // Pictures go to the bot's container, and the card shows them.
    assert!(rig.ok(&["bot", "list"]).contains("company: Teams"));
    take();
    rig.environment
        .push(("AUTOPILOT_BOT_STORAGE", "dGVzdCBrZXk=".into()));
    rig.ok(&[
        "bot",
        "add",
        "shots",
        "--type",
        "teams",
        "--tenant",
        "contoso",
        "--app-id",
        "app-2",
        "--channel",
        "19:own@thread.tacv2",
        "--secret-env",
        "AUTOPILOT_BOT_SLACK",
        "--service-url",
        &address,
        "--login-url",
        &address,
        "--storage-account",
        "acct",
        "--storage-container",
        "screens",
        "--storage-key-env",
        "AUTOPILOT_BOT_STORAGE",
        "--storage-url",
        &address,
    ]);
    rig.ok(&["bot", "use", "shots", "--project"]);
    fs::write(rig.project.join("shot.png"), "not really a picture").unwrap();
    rig.ok(&["notify", "test", "--picture", "shot.png"]);
    let notes = take();
    for part in [
        "PUT /screens/",
        "x-ms-blob-type: BlockBlob",
        "&sp=cw&",
        "\"type\":\"Image\"",
        "&sp=r&",
    ] {
        assert!(
            notes.to_lowercase().contains(&part.to_lowercase()),
            "no '{part}' in {notes}"
        );
    }
    // A worker takes the pictures of the job's picture folder, each one once.
    let job = rig.create(serde_json::json!({ "title": "Pictures" }));
    let folder = job.load_job().unwrap().temp.join("pictures");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("proof.png"), "proof").unwrap();
    rig.script(&["fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let notes = take();
    assert_eq!(notes.matches("PUT /screens/").count(), 1, "{notes}");
    assert!(notes.contains("-proof.png?"), "{notes}");
    // The same bot, with this project's own storage. Its key is asked for, and stays hidden.
    take();
    let mut choose = rig.command(&[
        "bot",
        "use",
        "shots",
        "--project",
        "--storage-account",
        "other",
        "--storage-container",
        "own-screens",
        "--storage-url",
        &address,
    ]);
    let mut child = choose.stdin(std::process::Stdio::piped()).spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"b3duIGtleQ==\n")
        .unwrap();
    assert!(child.wait().unwrap().success());
    rig.ok(&["notify", "test", "--picture", "shot.png"]);
    let notes = take();
    assert!(notes.contains("PUT /own-screens/"), "{notes}");
    assert!(!notes.contains("PUT /screens/"), "{notes}");
    assert!(!rig.ok(&["config", "show"]).contains("b3duIGtleQ"));
    assert!(
        rig.ok(&["bot", "list"])
            .contains("pictures in other/own-screens")
    );

    rig.ok(&["bot", "use", "company", "--project"]);
    let refused = rig.autopilot(&["notify", "test", "--picture", "shot.png"]);
    assert!(!refused.status.success(), "the bot has no storage");
    rig.ok(&["bot", "use", "none", "--project"]);

    rig.ok(&["bot", "teams-app", "company", "--out", "app.zip"]);
    let app = fs::read(rig.project.join("app.zip")).unwrap();
    assert!(app.starts_with(b"PK"));
    assert!(!String::from_utf8_lossy(&app).contains("teams-secret"));
    // An app file that is there stays, and a Slack bot has none.
    let again = ["bot", "teams-app", "company", "--out", "app.zip"];
    assert!(!rig.autopilot(&again).status.success());
    assert!(
        !rig.autopilot(&["bot", "teams-app", "chat"])
            .status
            .success()
    );

    // A bot that is chosen somewhere stays.
    assert!(
        !rig.autopilot(&["bot", "remove", "company"])
            .status
            .success()
    );
    for entry in walk(job.root()) {
        let text = String::from_utf8_lossy(&fs::read(&entry).unwrap()).into_owned();
        for secret in ["teams-secret", "slack-secret", "minted"] {
            assert!(!text.contains(secret), "{}", entry.display());
        }
    }
    let shown = rig.ok(&["config", "show"]) + &rig.ok(&["bot", "list"]);
    assert!(!shown.contains("teams-secret"), "{shown}");
}

fn each_task_runs_with_its_own_agent() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({
        "tasks": [
            { "title": "first", "agent": "fake", "model": "m1" },
            { "title": "second", "agent": "spare" },
            { "title": "third" }
        ]
    }));
    rig.script(&["fake done", "spare done", "fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let ran: Vec<String> = tasks(&job).iter().map(|t| t.ran_by.clone()).collect();
    assert_eq!(ran, ["fake/m1", "spare", "fake"]);
}

fn lanes_run_in_parallel_and_clean_up() {
    let rig = Rig::new().with_git();
    // The user's own unfinished work must stay as it is.
    fs::write(rig.project.join("mine.txt"), "unfinished").unwrap();
    let job = rig.create(serde_json::json!({
        "tasks": [
            { "title": "api", "lane": "api" },
            { "title": "ui", "lane": "ui", "agent": "spare" },
            { "title": "api again", "lane": "api" },
            { "title": "join", "depends_on": ["T1", "T2", "T3"],
              "verify": exists("T1.txt") }
        ]
    }));
    let saved = job.load_job().unwrap();
    let tree = saved.worktree.clone().expect("lanes need a worktree");
    rig.script_for("T1", &["fake meet"]);
    rig.script_for("T2", &["spare meet"]);
    rig.script_for("T3", &["fake done"]);
    rig.script_for("T4", &["fake done"]);
    rig.script_for("", &["fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert!(
        tasks(&job)
            .iter()
            .all(|t| t.status == Status::Done && t.attempts == 0)
    );

    // Tasks of one lane reuse its worktree; the lanes and the main lane have different ones.
    assert_eq!(rig.folder_of("T1"), rig.folder_of("T3"));
    assert_ne!(rig.folder_of("T1"), rig.folder_of("T2"));
    assert_ne!(rig.folder_of("T1"), rig.folder_of("T4"));

    // Worktrees and lane branches are gone; the job branch holds the work.
    assert!(job.load_state().unwrap().lanes.is_empty());
    assert!(!tree.root.exists());
    let left: Vec<_> = fs::read_dir(rig.home.join("worktrees")).unwrap().collect();
    assert!(left.is_empty(), "{left:?}");
    let branches = git(&rig.project, &["branch", "--list", "autopilot/*"]);
    assert_eq!(branches.trim_start_matches(['*', ' ']), tree.branch);
    let files = git(&rig.project, &["ls-tree", "--name-only", &tree.branch]);
    assert!(
        files.contains("T1.txt") && files.contains("T2.txt"),
        "{files}"
    );
    assert!(!rig.project.join("T1.txt").exists());
    assert_eq!(
        fs::read_to_string(rig.project.join("mine.txt")).unwrap(),
        "unfinished"
    );

    // The job is found from the project folder, although it worked elsewhere.
    let status = rig.ok(&["status"]);
    assert!(
        status.contains(&job.id) && status.contains("COMPLETED"),
        "{status}"
    );
    assert!(!status.contains('\u{1b}'), "a pipe gets no colors");

    // More work brings the job's worktree back from its branch.
    rig.ok(&["task", "order", "one more", "--job", &job.id]);
    rig.script_for("T5", &["fake done"]);
    rig.script_for("", &["fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert!(!tree.root.exists());
}

/// Runs autopilot in a rig as the developer with this email.
fn as_developer(rig: &Rig, email: &str, arguments: &[&str]) -> Output {
    rig.command(arguments)
        .env("AUTOPILOT_DEVELOPER_EMAIL", email)
        .output()
        .unwrap()
}

fn developer_ok(rig: &Rig, email: &str, arguments: &[&str]) -> String {
    let output = as_developer(rig, email, arguments);
    let text = String::from_utf8_lossy(&output.stdout).into_owned()
        + &String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "{email}: autopilot {arguments:?}: {text}"
    );
    text
}

fn a_lead_hands_tasks_to_two_developers_who_deliver_to_trunk() {
    const LEAD: &str = "lead@example.com";
    const ADA: &str = "ada@example.com";
    let lead = Rig::new().with_git();
    let ada = Rig::new();
    let remote = lead.home.parent().unwrap().join("remote.git");
    git(
        lead.home.parent().unwrap(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            remote.to_str().unwrap(),
        ],
    );
    git(
        &lead.project,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&lead.project, &["push", "-q", "-u", "origin", "main"]);
    git(
        &ada.project,
        &["clone", "-q", remote.to_str().unwrap(), "."],
    );
    git(&ada.project, &["config", "user.name", "Ada"]);
    git(&ada.project, &["config", "user.email", ADA]);
    git(&ada.project, &["config", "commit.gpgsign", "false"]);

    // Nobody works without a board, and only the lead starts one and gives out work.
    assert!(
        !as_developer(&ada, ADA, &["board", "work", "--once"])
            .status
            .success()
    );
    developer_ok(&lead, LEAD, &["board", "init"]);
    assert!(
        !as_developer(&ada, ADA, &["board", "assign", "sneaky"])
            .status
            .success(),
        "a member assigned a task"
    );
    developer_ok(
        &lead,
        LEAD,
        &[
            "board",
            "assign",
            "lead's part",
            "--to",
            LEAD,
            "--verify",
            &exists("B1.ok"),
        ],
    );
    developer_ok(&lead, LEAD, &["board", "assign", "ada's part", "--to", ADA]);
    developer_ok(
        &lead,
        LEAD,
        &["board", "assign", "last one", "--depends-on", "B1,B2"],
    );

    // Each autopilot takes only its own task, and the third waits for the first two.
    developer_ok(&lead, LEAD, &["board", "work", "--once"]);
    developer_ok(&ada, ADA, &["board", "work", "--once"]);
    let (lead_job, _) = Home::new(&lead.home).list_jobs().unwrap().pop().unwrap();
    let (ada_job, _) = Home::new(&ada.home).list_jobs().unwrap().pop().unwrap();
    assert_eq!(
        tasks(&lead_job)
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        ["B1"]
    );
    assert_eq!(
        tasks(&ada_job)
            .iter()
            .map(|t| t.id.as_str())
            .collect::<Vec<_>>(),
        ["B2"]
    );

    // Both work at the same time on their own computers.
    lead.script_for("B1", &["fake work"]);
    ada.script_for("B2", &["fake work"]);
    lead.ok(&["start", &lead_job.id]);
    ada.ok(&["start", &ada_job.id]);
    wait_until("both tasks are done", || {
        let done = tasks(&lead_job)
            .iter()
            .chain(tasks(&ada_job).iter())
            .all(|t| t.status == Status::Done);
        if !done && std::env::var_os("BOARD_DEBUG").is_some() {
            for job in [&lead_job, &ada_job] {
                println!(
                    "--- {:?}
{}",
                    tasks(job)
                        .iter()
                        .map(|t| (t.id.clone(), t.status, t.last_failure.clone()))
                        .collect::<Vec<_>>(),
                    fs::read_to_string(job.worker_log()).unwrap_or_default()
                );
            }
            thread::sleep(Duration::from_secs(10));
        }
        done
    });
    lead.ok(&["pause", &lead_job.id]);
    ada.ok(&["pause", &ada_job.id]);

    // Trunk holds both, and the board knows.
    let files = git(&remote, &["ls-tree", "-r", "--name-only", "main"]);
    assert!(
        files.contains("B1.ok") && files.contains("B2.ok"),
        "{files}"
    );
    developer_ok(&lead, LEAD, &["board", "work", "--once"]);
    developer_ok(&ada, ADA, &["board", "work", "--once"]);
    let listing = developer_ok(&lead, LEAD, &["board", "list"]);
    assert_eq!(listing.matches(" done ").count(), 2, "{listing}");

    // The last task is free now, for whoever looks first.
    developer_ok(&ada, ADA, &["board", "work", "--once"]);
    assert!(
        tasks(&ada_job).iter().any(|t| t.id == "B3"),
        "{:?}",
        tasks(&ada_job)
    );
    let listing = developer_ok(&lead, LEAD, &["board", "list"]);
    assert!(
        listing.contains("claimed") && listing.contains(ADA),
        "{listing}"
    );
}

fn a_merge_conflict_becomes_a_task() {
    let rig = Rig::new().with_git();
    // Both lanes start at once, so both worktrees begin at the same commit.
    let job = rig.create(serde_json::json!({
        "tasks": [
            { "title": "left", "lane": "left" },
            { "title": "right", "lane": "right" }
        ]
    }));
    rig.script_for("T1", &["fake same-file"]);
    rig.script_for("T2", &["fake same-file"]);
    rig.script_for("T3", &["fake resolve"]);
    rig.script_for("", &["fake complete"]);
    let status = rig.run(&job);
    let all = tasks(&job);
    assert_eq!(status, JobStatus::Completed, "{all:?}");
    assert_eq!(all.len(), 3, "the conflict adds a task: {all:?}");
    let merge = all.iter().find(|t| t.id == "T3").unwrap();
    assert!(merge.title.starts_with("Merge lane"));
    assert_eq!((merge.status, merge.attempts), (Status::Done, 0));
    let tree = job.load_job().unwrap().worktree.unwrap();
    let shared = format!("{}:shared.txt", tree.branch);
    assert_eq!(git(&rig.project, &["show", &shared]), "from both");
    assert!(job.load_state().unwrap().lanes.is_empty());
    let branches = git(&rig.project, &["branch", "--list", "autopilot/*--*"]);
    assert!(branches.is_empty(), "lane branches are left: {branches}");
}

fn limits_are_shared_and_can_be_cleared() {
    let rig = Rig::new();
    let first = rig.create(serde_json::json!({ "fallback": [{ "agent": "spare" }] }));
    rig.script(&["fake long-limit", "spare done", "spare complete"]);
    assert_eq!(rig.run(&first), JobStatus::Completed);
    let prompt = fs::read_to_string(first.logs_dir().join("session-0002.md")).unwrap();
    assert!(prompt.contains("### Handover"), "the successor is told");
    assert!(rig.ok(&["limits"]).contains("fake"));

    // A second job does not try the limited agent. With "wait" it also takes no other one.
    let second = rig.create(serde_json::json!({
        "fallback": [{ "agent": "spare" }], "on_limit": "wait"
    }));
    rig.script(&["fake done", "fake complete"]);
    rig.ok(&["start", &second.id]);
    wait_until("the wait", || {
        second.load_state().unwrap().status == JobStatus::Waiting
    });
    assert_eq!(rig.calls().len(), 3, "no session started");
    // Clearing the limit by hand lets the waiting worker go on.
    rig.ok(&["limits", "clear", "fake"]);
    wait_until("the end", || !second.is_running());
    assert_eq!(second.load_state().unwrap().status, JobStatus::Completed);
}

fn output_is_recorded_and_can_be_watched() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let log = fs::read_to_string(job.logs_dir().join("session-0001.log")).unwrap();
    assert!(log.contains("fake agent fake works on 'T1'"), "{log}");
    assert_eq!(tasks(&job)[0].session, 1);
    let watched = rig.ok(&["watch", &job.id, "--task", "T1", "--no-follow"]);
    assert!(watched.contains("works on 'T1'"), "{watched}");
    assert!(rig.ok(&["watch", &job.id]).contains("works on ''"));
    assert!(rig.ok(&["job", "list"]).contains("2/2") || rig.ok(&["job", "list"]).contains("1/1"));
}

/// A second project of the same user, named as the queue `art`.
fn art_project(rig: &Rig) -> PathBuf {
    let art = rig.home.parent().unwrap().join("art project");
    fs::create_dir_all(&art).unwrap();
    rig.ok(&["link", "add", "art", art.to_str().unwrap()]);
    art
}

fn one_task(id: &str, title: &str) -> serde_json::Value {
    serde_json::json!([{ "id": id, "title": title }])
}

fn a_task_waits_for_a_task_of_another_project() {
    let rig = Rig::new();
    let art = art_project(&rig);
    let upstream = rig.create(serde_json::json!({
        "title": "Art", "workdir": art, "tasks": one_task("A1", "paint")
    }));
    let job = rig.create(serde_json::json!({
        "title": "Game",
        "tasks": [{ "id": "C1", "title": "use it", "depends_on": ["art:A1"] }]
    }));
    assert_eq!(tasks(&job)[0].after[0].job, upstream.id);
    rig.script_for("A1", &["fake done"]);
    rig.script_for("C1", &["fake linked"]);
    rig.script(&["fake complete", "fake complete"]);
    // Only the waiting job is started: it starts the one it waits for.
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert_eq!(upstream.load_state().unwrap().status, JobStatus::Completed);
    let calls = rig.calls();
    let at = |id: &str| calls.iter().position(|c| c.contains(id)).unwrap();
    assert!(at(" A1 ") < at(" C1 "), "{calls:?}");
    let met = tasks(&job)[0].after[0].met.clone().unwrap();
    assert_eq!(met.title, "paint");
}

fn a_session_asks_another_queue_for_work() {
    let rig = Rig::new();
    art_project(&rig);
    let job = rig.create(serde_json::json!({ "tasks": one_task("C1", "needs a texture") }));
    rig.script_for("C1", &["fake ask", "fake linked"]);
    // The queue had no job: one for requests is made, and its first task is T1.
    rig.script_for("T1", &["fake done"]);
    rig.script(&["fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let task = &tasks(&job)[0];
    assert_eq!((task.requests, task.attempts), (1, 0), "{task:?}");
    let inbox = Home::new(&rig.home).open_job("art-inbox").unwrap();
    let asked = &tasks(&inbox)[0];
    assert_eq!(asked.title, "a texture");
    assert!(
        asked.details.contains("red, 512 pixels"),
        "{}",
        asked.details
    );
    assert_eq!(asked.status, Status::Done);
}

fn two_queues_of_one_folder_take_turns() {
    let rig = Rig::new();
    let first = rig.create(serde_json::json!({ "title": "First", "tasks": one_task("A1", "a") }));
    let second = rig.create(serde_json::json!({
        "title": "Second",
        "tasks": [{ "id": "B1", "title": "b", "depends_on": [format!("{}:A1", first.id)] }]
    }));
    rig.script_for("A1", &["fake done"]);
    rig.script_for("B1", &["fake linked"]);
    rig.script(&["fake complete", "fake complete"]);
    assert_eq!(rig.run(&second), JobStatus::Completed);
    wait_until("the first queue completes", || {
        first.load_state().unwrap().status == JobStatus::Completed
    });
}

fn a_cancelled_upstream_is_decided_and_circles_are_refused() {
    let rig = Rig::new();
    let art = art_project(&rig);
    let upstream = rig.create(serde_json::json!({
        "title": "Art", "workdir": art, "tasks": one_task("A1", "paint")
    }));
    let job = rig.create(serde_json::json!({
        "title": "Game",
        "tasks": [{ "id": "C1", "title": "use it", "depends_on": ["art:A1"] }]
    }));
    // Each cannot wait for the other.
    let circle = rig.autopilot(&[
        "task",
        "set",
        "A1",
        "--after",
        &format!("{}:C1", job.id),
        "--job",
        &upstream.id,
    ]);
    assert!(!circle.status.success());
    assert!(
        String::from_utf8_lossy(&circle.stderr).contains("wait for itself"),
        "{circle:?}"
    );
    // A session cannot report on another job, although the task has the same id as its own.
    let foreign = rig
        .command(&[
            "task",
            "done",
            "A1",
            "--result",
            "no",
            "--job",
            &upstream.id,
        ])
        .env("AUTOPILOT_SESSION", "1")
        .env("AUTOPILOT_TASK", "A1")
        .env("AUTOPILOT_JOB", &job.id)
        .output()
        .unwrap();
    assert!(!foreign.status.success(), "{foreign:?}");
    assert_eq!(tasks(&upstream)[0].status, Status::Open);

    rig.ok(&["task", "cancel", "A1", "--job", &upstream.id]);
    fs::write(rig.home.join("blocked-id"), "C1").unwrap();
    rig.script_for("T1", &["fake decide"]);
    rig.script_for("C1", &["fake done"]);
    rig.script(&["fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert!(tasks(&job)[0].after.is_empty());
}

fn a_lead_splits_a_goal_over_linked_queues() {
    let rig = Rig::new();
    art_project(&rig);
    rig.ok(&["link", "add", "game", rig.project.to_str().unwrap()]);
    rig.ok(&["team", "lead", "make a level", "--no-work"]);
    rig.script_for("T1", &["fake lead"]);
    rig.script_for("B1", &["fake done"]);
    rig.script_for("B2", &["fake linked"]);
    rig.script(&["fake lead-look", "fake lead-look", "fake lead-look"]);
    let status = || rig.ok(&["team", "status"]);
    wait_until("the goal is met", || {
        rig.ok(&["team", "work", "--once"]);
        thread::sleep(Duration::from_millis(300));
        status().contains("G1 [met]")
    });
    let text = status();
    assert_eq!(text.matches(" done ").count(), 2, "{text}");
    let calls = rig.calls();
    let at = |id: &str| calls.iter().position(|c| c.contains(id)).unwrap();
    assert!(at(" B1 ") < at(" B2 "), "{calls:?}");
}

fn two_computers_share_a_team_board_and_ask_each_other() {
    let mut lead = Rig::new();
    let mut ada = Rig::new();
    lead.environment
        .push(("AUTOPILOT_DEVELOPER_EMAIL", "lead@example.com".into()));
    ada.environment
        .push(("AUTOPILOT_DEVELOPER_EMAIL", "ada@example.com".into()));
    let remote = lead.home.parent().unwrap().join("team.git");
    git(
        lead.home.parent().unwrap(),
        &["init", "-q", "--bare", remote.to_str().unwrap()],
    );
    let url = remote.to_str().unwrap();
    lead.ok(&["team", "init", url]);
    let queue = |name: &str, rig: &Rig| format!("{name}={}", rig.project.display());
    lead.ok(&["team", "join", url, "--queue", &queue("game", &lead)]);
    ada.ok(&["team", "join", url, "--queue", &queue("art", &ada)]);
    lead.ok(&["team", "work", "--once"]);

    // A session of the lead's project asks for work that only Ada's computer can do.
    let job = lead.create(serde_json::json!({ "tasks": one_task("C1", "needs a texture") }));
    lead.script_for("C1", &["fake ask", "fake linked"]);
    lead.script(&["fake complete"]);
    lead.ok(&["start", &job.id]);
    wait_until("the task waits for the board", || {
        tasks(&job)[0]
            .after
            .iter()
            .any(|link| link.name == "team:B1")
    });

    ada.script_for("B1", &["fake done"]);
    ada.ok(&["team", "work", "--once"]);
    let inbox = Home::new(&ada.home).open_job("art-inbox").unwrap();
    wait_until("Ada's agent did it", || {
        tasks(&inbox).iter().any(|t| t.status == Status::Done)
    });
    ada.ok(&["team", "work", "--once"]);
    lead.ok(&["team", "work", "--once"]);
    wait_until("the asking task is done", || {
        tasks(&job)[0].status == Status::Done
    });
    let text = lead.ok(&["team", "status"]);
    assert!(
        text.contains("ada@example.com") && text.contains(" done "),
        "{text}"
    );
    // Only the lead gives goals.
    assert!(
        !ada.autopilot(&["team", "lead", "mine", "--no-work"])
            .status
            .success()
    );
}

fn perforce_a_linked_queue_is_told_the_changelist() {
    let Some(rig) = p4_rig() else {
        return;
    };
    let first = rig.create(serde_json::json!({ "title": "First", "tasks": one_task("A1", "a") }));
    let second = rig.create(serde_json::json!({
        "title": "Second",
        "tasks": [{ "id": "C1", "title": "c", "depends_on": [format!("{}:A1", first.id)] }]
    }));
    rig.script_for("A1", &["fake p4-edit"]);
    rig.script_for("C1", &["fake p4-nothing"]);
    rig.script(&["fake complete", "fake complete"]);
    assert_eq!(rig.run(&second), JobStatus::Completed);
    let met = tasks(&second)[0].after[0].met.clone().unwrap();
    assert!(met.changelist.is_some(), "{met:?}");
    assert_eq!(met.delivery, Delivery::Submit);
}

/// A repository that holds only a team's board, with this computer joined to it for `queue`.
fn a_team_of_one(rig: &Rig, queue: &str) {
    let remote = rig.home.parent().unwrap().join("team.git");
    git(
        rig.home.parent().unwrap(),
        &["init", "-q", "--bare", remote.to_str().unwrap()],
    );
    let url = remote.to_str().unwrap();
    rig.ok(&["team", "init", url]);
    let queue = format!("{queue}={}", rig.project.display());
    rig.ok(&["team", "join", url, "--queue", &queue]);
}

/// Looks at the board until the status of the team holds `wanted`.
fn team_until(rig: &Rig, wanted: &str) -> String {
    let mut text = String::new();
    wait_until(wanted, || {
        rig.ok(&["team", "work", "--once"]);
        thread::sleep(Duration::from_millis(300));
        text = rig.ok(&["team", "status"]);
        text.contains(wanted)
    });
    text
}

fn a_git_queue_of_a_team_delivers_to_trunk() {
    let rig = Rig::new().with_git();
    let origin = rig.home.parent().unwrap().join("origin.git");
    git(
        rig.home.parent().unwrap(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    git(
        &rig.project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&rig.project, &["push", "-q", "-u", "origin", "main"]);
    a_team_of_one(&rig, "game");
    rig.ok(&[
        "team",
        "assign",
        "make it",
        "--queue",
        "game",
        "--verify",
        &exists("B1.ok"),
    ]);
    rig.script_for("B1", &["fake work"]);
    team_until(&rig, " done ");
    let files = git(&origin, &["ls-tree", "-r", "--name-only", "main"]);
    assert!(files.contains("B1.ok"), "{files}");
}

fn an_unreachable_trunk_costs_a_task_no_attempt() {
    let rig = Rig::new().with_git();
    let origin = rig.home.parent().unwrap().join("origin.git");
    git(
        rig.home.parent().unwrap(),
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    git(
        &rig.project,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&rig.project, &["push", "-q", "-u", "origin", "main"]);
    a_team_of_one(&rig, "game");
    fs::write(rig.home.join("remote"), origin.to_str().unwrap()).unwrap();
    rig.ok(&[
        "team",
        "assign",
        "make it",
        "--queue",
        "game",
        "--verify",
        &exists("B1.ok"),
    ]);
    rig.script_for("B1", &["fake offline"]);
    rig.ok(&["team", "work", "--once"]);
    let job = Home::new(&rig.home).open_job("board").unwrap();
    wait_until("the delivery waits", || {
        tasks(&job).iter().any(|t| t.status == Status::Delivering)
    });
    // Many tries later, nothing is counted against the task.
    thread::sleep(Duration::from_secs(3));
    let task = tasks(&job).remove(0);
    assert_eq!(task.status, Status::Delivering, "{task:?}");
    assert_eq!(task.attempts, 0, "{task:?}");

    fs::rename(format!("{}.away", origin.display()), &origin).unwrap();
    wait_until("it is delivered", || tasks(&job)[0].status == Status::Done);
    let files = git(&origin, &["ls-tree", "-r", "--name-only", "main"]);
    assert!(files.contains("B1.ok"), "{files}");
}

fn a_newer_worker_counts_on_toward_the_limits_of_the_job() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({
        "limits": { "max_sessions": 1 },
        "tasks": [
            { "id": "A1", "title": "a" },
            { "id": "A2", "title": "b" }
        ]
    }));
    rig.script_for("A1", &["fake upgrade"]);
    rig.script_for("A2", &["fake done"]);
    rig.ok(&["start", &job.id]);
    let log = || fs::read_to_string(job.root().join("worker.log")).unwrap_or_default();
    wait_until("the job is handed over", || {
        rig.ok(&["status", &job.id]);
        log().contains("handing the job over")
    });
    // Else every newer worker hands over again.
    fs::remove_file(rig.home.join("installed-program")).unwrap();
    wait_until("the limit ends the job", || {
        job.load_state().unwrap().status == JobStatus::Failed
    });
    assert_eq!(tasks(&job)[1].status, Status::Open);
}

fn a_job_with_broken_files_does_not_hide_the_others() {
    let rig = Rig::new();
    let broken = rig.create(serde_json::json!({ "title": "Broken", "tasks": one_task("A1", "a") }));
    let sound = rig.create(serde_json::json!({ "title": "Sound", "tasks": one_task("A1", "a") }));
    fs::write(broken.root().join("tasks.json"), "{ half").unwrap();
    for arguments in [["job", "list"], ["status", "--all"]] {
        let text = rig.ok(&arguments);
        assert!(
            text.contains(&sound.id) && text.contains("is not valid"),
            "{text}"
        );
    }
    rig.ok(&["clean", "--dry-run"]);
}

fn perforce_a_queue_of_a_team_reports_its_changelist() {
    let Some(rig) = p4_rig() else {
        return;
    };
    a_team_of_one(&rig, "cherry");
    rig.ok(&["team", "assign", "edit it", "--queue", "cherry"]);
    rig.script_for("B1", &["fake p4-edit"]);
    let text = team_until(&rig, " done ");
    assert!(text.contains("CL "), "{text}");
    the_user_is_untouched(&rig);
}

fn a_session_reports_only_its_own_task() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({ "tasks": [{ "title": "a" }, { "title": "b" }] }));
    rig.script(&["fake report-other", "fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert_eq!(rig.calls().len(), 3);
}

fn notes_reach_ntfy() {
    let (address, received) = web_server();
    let rig = Rig::with_config(&format!(
        "[notify]\nntfy_url = \"{address}/secret-topic\"\nntfy_token = \"tk_secret\"\n"
    ));
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let notes = received.lock().unwrap().join("\n");
    assert!(
        notes.starts_with("POST / "),
        "JSON goes to the server root: {notes}"
    );
    assert!(notes.contains("\"topic\":\"secret-topic\""));
    assert!(
        notes
            .to_lowercase()
            .contains("authorization: bearer tk_secret")
    );
    for entry in walk(job.root()) {
        let text = String::from_utf8_lossy(&fs::read(&entry).unwrap()).into_owned();
        assert!(!text.contains("secret-topic") && !text.contains("tk_secret"));
    }
    let shown = rig.ok(&["config", "show"]);
    assert!(
        !shown.contains("secret-topic") && !shown.contains("tk_secret"),
        "{shown}"
    );
}

fn old_jobs_can_be_cleaned_and_removed() {
    let rig = Rig::new().with_git();
    let job = rig.create(serde_json::json!({ "tasks": [{ "title": "a", "lane": "a" }] }));
    let tree = job.load_job().unwrap().worktree.unwrap();
    // Uncommitted work stops a removal.
    fs::write(tree.root.join("draft.txt"), "draft").unwrap();
    assert!(!rig.autopilot(&["job", "remove", &job.id]).status.success());
    assert!(tree.root.exists());
    fs::remove_file(tree.root.join("draft.txt")).unwrap();
    rig.script_for("T1", &["fake done"]);
    rig.script_for("", &["fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert!(
        rig.ok(&["clean", "--dry-run", "--finished"])
            .contains(&job.id)
    );
    assert!(job.root().exists());
    rig.ok(&["clean", "--finished"]);
    assert!(!job.root().exists());
    // The branch with the result stays.
    git(&rig.project, &["rev-parse", "--verify", &tree.branch]);
}

fn temps(rig: &Rig) -> Vec<String> {
    fs::read_to_string(rig.home.join("temps"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn project_data_stays_in_the_project() {
    let rig = Rig::new().with_git();
    let data = rig.project.join(".autopilot");
    let job = rig.create(serde_json::json!({}));
    assert!(
        job.root().starts_with(data.join("jobs")),
        "{:?}",
        job.root()
    );
    assert!(data.join("config.toml").is_file());
    let temp = job.load_job().unwrap().temp;
    assert_eq!(temp, data.join("temp").join(&job.id));
    rig.script(&["fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert_eq!(temps(&rig)[0], temp.display().to_string());
    // The scratch files of a completed job are removed; the folder around them stays.
    assert!(!temp.exists() && data.join("temp").is_dir());
    // git sees none of it.
    assert_eq!(git(&rig.project, &["status", "--porcelain"]), "");

    // The project's settings file moves the temp folder, and a flag moves it again.
    rig.ok(&["config", "set", "temp-dir", "scratch", "--project"]);
    let second = rig.create(serde_json::json!({}));
    let moved = second.load_job().unwrap().temp;
    assert_eq!(moved, rig.project.join("scratch").join(&second.id));
    let plan = rig.home.join("plan.json");
    rig.ok(&[
        "job",
        "create",
        "--from",
        plan.to_str().unwrap(),
        "--temp-dir",
        "other",
    ]);
    let (third, saved) = Home::new(&rig.home).list_jobs().unwrap().pop().unwrap();
    assert_eq!(saved.temp, rig.project.join("other").join(&third.id));
    // A removal takes the job's own temp folder, never the folder that the user chose.
    fs::create_dir_all(&moved).unwrap();
    fs::write(rig.project.join("scratch").join("mine.txt"), "mine").unwrap();
    rig.ok(&["job", "remove", &second.id]);
    assert!(!moved.exists() && !second.root().exists());
    assert!(rig.project.join("scratch").join("mine.txt").is_file());
}

fn a_project_file_cannot_take_over() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({}));
    let settings = rig.project.join(".autopilot").join("config.toml");
    for hostile in [
        "[agents.fake]\ncommands = [\"evil\"]\n",
        "[notify]\nslack_webhook = \"https://example.invalid/x\"\n",
        "[notify]\nntfy_url = \"https://example.invalid/x\"\n",
    ] {
        fs::write(&settings, hostile).unwrap();
        let output = rig.autopilot(&["start", &job.id]);
        assert!(!output.status.success(), "{hostile}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("only in your own config"), "{error}");
    }
    let set = rig.autopilot(&[
        "config",
        "set",
        "ntfy-url",
        "https://example.invalid/x",
        "--project",
    ]);
    assert!(!set.status.success());
    fs::remove_file(&settings).unwrap();

    // A job folder that came with a repository is not on this machine's list, so nothing runs it.
    let copy = rig.project.join(".autopilot").join("jobs").join("planted");
    fs::create_dir_all(&copy).unwrap();
    fs::copy(job.job_file(), copy.join("job.json")).unwrap();
    for command in ["run", "start"] {
        let output = rig.autopilot(&[command, "planted"]);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("not found"));
    }
    assert!(!rig.ok(&["status", "--all"]).contains("planted"));
    assert!(rig.calls().is_empty());
}

/// A workspace with a few more files, and a file of the user's that Perforce does not know.
fn p4_rig() -> Option<Rig> {
    let mut rig = Rig::new();
    if !rig.with_perforce() {
        println!("  (skipped: set AUTOPILOT_TEST_P4D to a p4d program)");
        return None;
    }
    let seed = new_change(&rig, "more files");
    for (name, text) in [("lines.txt", LINES), ("version.txt", "1\n")] {
        fs::write(rig.project.join(name), text).unwrap();
        rig.p4(&["add", "-c", &seed, name]);
    }
    rig.p4(&["submit", "-c", &seed]);
    fs::write(rig.project.join("private.txt"), "the user's notes\n").unwrap();
    Some(rig)
}

fn the_user_is_untouched(rig: &Rig) {
    assert!(
        rig.p4(&["opened"])
            .contains("user.txt#1 - edit default change")
    );
    assert_eq!(
        rig.p4(&["opened"])
            .lines()
            .filter(|line| line.contains("default change"))
            .count(),
        1
    );
    assert_eq!(rig.p4(&["print", "-q", "//depot/user.txt"]).trim(), "first");
    let user = fs::read_to_string(rig.project.join("user.txt")).unwrap();
    assert_eq!(user, "the user's edit\n");
    let notes = fs::read_to_string(rig.project.join("private.txt")).unwrap();
    assert_eq!(notes, "the user's notes\n");
}

fn depot(rig: &Rig, name: &str) -> String {
    rig.p4(&["print", "-q", &format!("//depot/{name}")])
        .replace('\r', "")
}

fn description(rig: &Rig, change: u32) -> String {
    rig.p4(&["-ztag", "describe", "-s", &change.to_string()])
        .replace('\r', "")
}

/// A `[policy]` for the rig's project, trusted.
fn trust_policy(rig: &Rig, policy: &str) {
    rig.ok(&["init"]);
    fs::write(rig.project.join(".autopilot").join("config.toml"), policy).unwrap();
    rig.ok(&["trust"]);
}

fn perforce_tasks_are_submitted_by_autopilot() {
    let Some(rig) = p4_rig() else {
        return;
    };
    // The step before each submit raises a number, as a version bump does.
    let bump = if cfg!(windows) {
        "echo bumped>> version.txt"
    } else {
        "echo bumped >> version.txt"
    };
    trust_policy(
        &rig,
        &format!(
            "[policy.perforce.before_submit]\ncommand = \"{bump}\"\nfiles = [\"version.txt\"]\n"
        ),
    );
    let job = rig.create(serde_json::json!({ "tasks": [{ "title": "a" }, { "title": "b" }] }));
    assert_eq!(job.load_job().unwrap().perforce, Delivery::Submit);
    rig.script(&["fake p4-edit", "fake p4-new", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let status = rig.ok(&["status", &job.id]);
    assert!(
        status.contains("autopilot submits each verified task"),
        "{status}"
    );
    let all = tasks(&job);
    assert_eq!((all[0].attempts, all[1].attempts), (0, 0), "{all:?}");
    let first = description(&rig, all[0].changelist.unwrap());
    assert!(first.contains("status submitted"), "{first}");
    assert!(first.contains("feat(test): work of T1"), "{first}");
    assert!(
        first.contains("version.txt") && first.contains("a.txt"),
        "{first}"
    );
    assert!(!first.contains("Co-Authored-By"), "{first}");
    // Without a description file, the task's title and result describe the change.
    let second = description(&rig, all[1].changelist.unwrap());
    assert!(
        second.contains("desc b") && second.contains("version.txt"),
        "{second}"
    );
    assert!(depot(&rig, "a.txt").contains("changed by T1"));
    assert_eq!(depot(&rig, "new-T2.txt"), "new\n");
    assert_eq!(depot(&rig, "version.txt").matches("bumped").count(), 2);
    assert_eq!(rig.p4(&["changes", "-s", "pending"]).trim(), "");
    the_user_is_untouched(&rig);

    // Lanes need git worktrees, which Perforce cannot use.
    let plan = rig.home.join("lanes.json");
    fs::write(
        &plan,
        r#"{"title":"t","goal":"g","acceptance":"a","tasks":[{"title":"x","lane":"side"}]}"#,
    )
    .unwrap();
    let output = rig.autopilot(&["job", "create", "--from", plan.to_str().unwrap()]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("works in place"));
}

/// A login for `seconds` on the rig's server, which asks for a password from then on.
fn log_in_for(rig: &mut Rig, seconds: u64) {
    let input = |rig: &Rig, arguments: &[&str], text: &str| {
        let mut command = rig.p4_command(arguments);
        command.stdin(std::process::Stdio::piped());
        command.stdout(std::process::Stdio::piped());
        let mut child = command.spawn().unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(text.as_bytes())
            .unwrap();
        assert!(child.wait_with_output().unwrap().status.success());
    };
    let group = format!("Group: short\nTimeout: {seconds}\nUsers:\n\ttester\n");
    input(rig, &["group", "-i"], &group);
    input(rig, &["passwd"], "Secret-pass-1234\nSecret-pass-1234\n");
    input(rig, &["login"], "Secret-pass-1234\n");
}

fn perforce_login_that_ends_soon_is_told() {
    let Some(mut rig) = p4_rig() else {
        return;
    };
    let command = if cfg!(windows) {
        "type \"%AUTOPILOT_NOTE_FILE%\" >> \"%AUTOPILOT_TEST_NOTES%\""
    } else {
        "cat \"$AUTOPILOT_NOTE_FILE\" >> \"$AUTOPILOT_TEST_NOTES\""
    };
    let notes = rig.home.join("notes-got.txt");
    let settings = rig.home.join("config.toml");
    let mut text = fs::read_to_string(&settings).unwrap();
    text.push_str(&format!("\n[notify]\ncommand = '''{command}'''\n"));
    fs::write(&settings, text).unwrap();
    rig.environment
        .push(("AUTOPILOT_TEST_NOTES", notes.display().to_string()));
    let job = rig.create(serde_json::json!({}));
    log_in_for(&mut rig, 12 * 3600);
    let status = rig.ok(&["status", &job.id]);
    assert!(
        status.contains("login expires in 11 hours")
            || status.contains("login expires in 12 hours"),
        "{status}"
    );
    assert!(rig.ok(&["status", "--all"]).contains("login expires in"));
    rig.script(&["fake p4-edit", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let told = || {
        fs::read_to_string(&notes)
            .unwrap()
            .matches("login expires soon")
            .count()
    };
    assert!(told() > 0, "{}", fs::read_to_string(&notes).unwrap());
    // The same ticket is told of once, whichever worker asks.
    let before = told();
    let second = rig.create(serde_json::json!({}));
    rig.script(&["fake p4-new", "fake complete"]);
    assert_eq!(rig.run(&second), JobStatus::Completed);
    assert_eq!(told(), before);
}

fn perforce_unopened_changes_are_held() {
    let Some(rig) = p4_rig() else {
        return;
    };
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake p4-forgets", "fake p4-claims", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let task = &tasks(&job)[0];
    assert_eq!(task.attempts, 1, "{task:?}");
    assert!(
        task.last_failure.contains("stray.txt"),
        "{}",
        task.last_failure
    );
    assert!(!task.last_failure.contains("private.txt"));
    let submitted = description(&rig, task.changelist.unwrap());
    assert!(submitted.contains("stray.txt"), "{submitted}");
    assert_eq!(depot(&rig, "stray.txt"), "made by a tool\n");
    the_user_is_untouched(&rig);
}

fn perforce_deliveries_wait_their_turn() {
    let Some(rig) = p4_rig() else {
        return;
    };
    // A step before the submit that fails while `hold` exists, as a closed server or gate would.
    let gate = if cfg!(windows) {
        "if exist ..\\hold (exit 1)"
    } else {
        "test ! -e ../hold"
    };
    trust_policy(
        &rig,
        &format!("[policy.perforce.before_submit]\ncommand = '{gate}'\nfiles = []\n"),
    );
    let hold = rig.project.parent().unwrap().join("hold");
    fs::write(&hold, "x").unwrap();
    let job = rig.create(serde_json::json!({
        "tasks": [{ "title": "a" }, { "title": "b" }, { "title": "needs a.txt" }]
    }));
    rig.script_for("T1", &["fake p4-edit"]);
    rig.script_for("T2", &["fake p4-new"]);
    rig.script_for("T3", &["fake p4-wants-a", "fake p4-edit"]);
    rig.script_for("", &["fake complete"]);
    rig.ok(&["start", &job.id]);
    // The queue goes on: the second task is checked too, and the third finds its file taken.
    wait_until("the third task to wait", || {
        tasks(&job)[2].waits_for == ["T1"]
    });
    wait_until("the wait", || {
        job.load_state().unwrap().status == JobStatus::Waiting
    });
    let all = tasks(&job);
    assert_eq!(
        (all[0].status, all[1].status, all[2].status),
        (Status::Delivering, Status::Delivering, Status::Open),
        "{all:?}"
    );
    assert_eq!(all[2].attempts, 0);
    assert!(!depot(&rig, "a.txt").contains("changed by"));
    assert_eq!(rig.calls().len(), 3, "no review while deliveries wait");

    fs::remove_file(&hold).unwrap();
    wait_until("the end", || !job.is_running());
    assert_eq!(job.load_state().unwrap().status, JobStatus::Completed);
    let all = tasks(&job);
    assert!(
        all.iter()
            .all(|t| t.status == Status::Done && t.attempts == 0),
        "{all:?}"
    );
    // First checked, first delivered.
    let numbers: Vec<u32> = all.iter().map(|t| t.changelist.unwrap()).collect();
    assert!(
        numbers[0] < numbers[1] && numbers[1] < numbers[2],
        "{numbers:?}"
    );
    let a = depot(&rig, "a.txt");
    assert!(
        a.contains("changed by T1") && a.contains("changed by T3"),
        "{a}"
    );
    let events = fs::read_to_string(job.events_file()).unwrap();
    assert_eq!(
        events.matches("task T1 is not delivered yet").count(),
        1,
        "{events}"
    );
    the_user_is_untouched(&rig);
}

fn perforce_others_changes_are_merged_or_sent_back() {
    let Some(rig) = p4_rig() else {
        return;
    };
    // The check runs again after a merge: it leaves a line each time.
    let verify = if cfg!(windows) {
        "echo checked>> ..\\checks.txt"
    } else {
        "echo checked >> ../checks.txt"
    };
    let job = rig.create(serde_json::json!({ "tasks": [{ "title": "a", "verify": verify }] }));
    rig.script(&["fake p4-merges", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let merged = depot(&rig, "lines.txt");
    assert!(
        merged.contains("one, theirs") && merged.contains("seven, mine"),
        "{merged}"
    );
    let checks = rig.project.parent().unwrap().join("checks.txt");
    assert_eq!(fs::read_to_string(&checks).unwrap().lines().count(), 2);
    the_user_is_untouched(&rig);

    let Some(rig) = p4_rig() else {
        return;
    };
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake p4-conflicts", "fake p4-resolves", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let task = &tasks(&job)[0];
    assert_eq!(task.attempts, 1);
    assert!(
        task.last_failure.contains("conflict with yours"),
        "{}",
        task.last_failure
    );
    assert!(depot(&rig, "lines.txt").contains("seven, mine"));
    the_user_is_untouched(&rig);
}

fn perforce_work_goes_on_while_the_server_is_away() {
    let Some(rig) = p4_rig() else {
        return;
    };
    rig.retry_after_a_second();
    let base = rig.project.parent().unwrap().to_path_buf();
    // The second task builds on the first and changes the same file.
    let job = rig.create(serde_json::json!({
        "tasks": [{ "title": "a" }, { "title": "b", "depends_on": ["T1"] }]
    }));
    rig.script_for("T1", &["fake p4-offline"]);
    // It leaves a file unnamed too, so it has to run again while the first waits to go with it.
    rig.script_for("T2", &["fake p4-offline-forgets", "fake p4-claims"]);
    rig.script_for("", &["fake complete"]);
    server_away(&base);
    rig.ok(&["start", &job.id]);
    wait_until("both tasks to be done without the server", || {
        tasks(&job).iter().all(|t| t.status == Status::Delivering)
    });
    server_back(&base);
    wait_until("the end", || !job.is_running());
    let log = fs::read_to_string(job.worker_log()).unwrap();
    assert_eq!(
        job.load_state().unwrap().status,
        JobStatus::Completed,
        "{log}"
    );
    let all = tasks(&job);
    assert!(all.iter().all(|t| t.status == Status::Done), "{all:?}");
    assert_eq!((all[0].attempts, all[1].attempts), (0, 1), "{log}");
    assert!(!all[1].last_failure.contains("private.txt"), "{log}");
    assert_eq!(depot(&rig, "stray.txt"), "made by a tool\n");
    // They share a file, so they share a changelist.
    assert_eq!(all[0].changelist, all[1].changelist);
    let submitted = description(&rig, all[0].changelist.unwrap());
    assert!(submitted.contains("status submitted"), "{submitted}");
    let a = depot(&rig, "a.txt");
    assert!(
        a.contains("changed by T1") && a.contains("changed by T2"),
        "{a}"
    );
    assert_eq!(depot(&rig, "new-T1.txt"), "new\n");
    assert_eq!(depot(&rig, "new-T2.txt"), "new\n");
    assert_eq!(rig.p4(&["changes", "-s", "pending"]).trim(), "");
    the_user_is_untouched(&rig);
}

fn perforce_a_login_lost_in_a_session_stops_nothing() {
    let Some(rig) = p4_rig() else {
        return;
    };
    rig.retry_after_a_second();
    let base = rig.project.parent().unwrap().to_path_buf();
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake p4-cut", "fake p4-claims", "fake complete"]);
    rig.ok(&["start", &job.id]);
    wait_until("the task to be done without the server", || {
        tasks(&job)[0].status == Status::Delivering
    });
    server_back(&base);
    wait_until("the end", || !job.is_running());
    let log = fs::read_to_string(job.worker_log()).unwrap();
    assert_eq!(
        job.load_state().unwrap().status,
        JobStatus::Completed,
        "{log}"
    );
    let task = &tasks(&job)[0];
    // The file that a tool wrote is claimed by the next session, not lost.
    assert!(task.last_failure.contains("stray.txt"), "{log}");
    assert!(depot(&rig, "a.txt").contains("changed by T1"), "{log}");
    assert!(depot(&rig, "lines.txt").contains("eight"), "{log}");
    assert_eq!(depot(&rig, "stray.txt"), "made by a tool\n");
    the_user_is_untouched(&rig);
}

fn perforce_offline_work_never_takes_the_users() {
    let Some(rig) = p4_rig() else {
        return;
    };
    rig.retry_after_a_second();
    let base = rig.project.parent().unwrap().to_path_buf();
    // The user changed a file and did not open it.
    let lines = rig.project.join("lines.txt");
    writable(&lines);
    fs::write(&lines, format!("{LINES}the user's line\n")).unwrap();
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake p4-offline-takes", "fake complete"]);
    server_away(&base);
    rig.ok(&["start", &job.id]);
    wait_until("the task to be done without the server", || {
        tasks(&job)[0].status == Status::Delivering
    });
    server_back(&base);
    wait_until("the end", || !job.is_running());
    let task = &tasks(&job)[0];
    assert_eq!(task.status, Status::Blocked, "{task:?}");
    assert!(task.result.contains("nobody had opened"), "{}", task.result);
    assert!(!depot(&rig, "lines.txt").contains("eight"));
    let kept = fs::read_to_string(&lines).unwrap();
    assert!(
        kept.contains("the user's line") && kept.contains("eight"),
        "{kept}"
    );
    the_user_is_untouched(&rig);
}

fn perforce_changelists_can_stay_pending() {
    let mut rig = Rig::new();
    if !rig.with_perforce() {
        println!("  (skipped: set AUTOPILOT_TEST_P4D to a p4d program)");
        return;
    }
    let job = rig.create(serde_json::json!({ "perforce": "changelist" }));
    rig.script(&["fake p4-pending", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let number = tasks(&job)[0].changelist.unwrap().to_string();
    let change = rig.p4(&["-ztag", "change", "-o", &number]);
    assert_eq!(tagged(&change, "Status"), "pending");
    assert!(rig.p4(&["opened", "-c", &number]).contains("a.txt"));
    assert_eq!(rig.p4(&["print", "-q", "//depot/a.txt"]).trim(), "first");
}

fn perforce_others_files_are_caught() {
    let mut rig = Rig::new();
    if !rig.with_perforce() {
        println!("  (skipped: set AUTOPILOT_TEST_P4D to a p4d program)");
        return;
    }
    let job = rig.create(serde_json::json!({ "perforce": "changelist", "auto_decide": false }));
    rig.script(&["fake p4-grab", "fake nothing"]);
    assert_eq!(rig.run(&job), JobStatus::NeedsInput);
    let task = &tasks(&job)[0];
    assert_eq!(task.status, Status::Blocked);
    assert!(task.result.contains("//depot/user.txt"), "{}", task.result);
    // No second session tried to repair it.
    assert_eq!(rig.calls().len(), 2, "the session and the review");

    // A task that changes nothing leaves no empty changelist behind.
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake p4-nothing", "fake complete"]);
    let before = rig.p4(&["changes", "-s", "pending"]).lines().count();
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert_eq!(
        rig.p4(&["changes", "-s", "pending"]).lines().count(),
        before
    );
}

fn a_started_worktree_job_cleans_up_and_restarts() {
    let rig = Rig::new().with_git();
    let job = rig.create(serde_json::json!({ "tasks": [{ "title": "a", "lane": "side" }] }));
    let tree = job.load_job().unwrap().worktree.unwrap();
    rig.script_for("T1", &["fake done"]);
    rig.script_for("", &["fake complete"]);
    // Through `start`, as a user does it: the background worker must not sit in a folder it removes.
    rig.ok(&["start", &job.id]);
    wait_until("the end", || {
        !job.is_running() && job.load_state().unwrap().status == JobStatus::Completed
    });
    let log = fs::read_to_string(job.worker_log()).unwrap();
    assert!(!tree.root.exists(), "{log}");

    rig.ok(&["task", "order", "more", "--job", &job.id]);
    rig.script_for("T2", &["fake done"]);
    rig.script_for("", &["fake complete"]);
    rig.ok(&["start", &job.id]);
    wait_until("the second end", || {
        !job.is_running() && job.load_state().unwrap().status == JobStatus::Completed
    });
    assert!(!tree.root.exists());
}

/// A repository with a rules file, and the policy in the project's settings.
fn with_policy(policy: &str) -> Rig {
    let rig = Rig::new().with_git();
    fs::write(rig.project.join("RULES.md"), "the rules\n").unwrap();
    fs::write(rig.project.join("review.md"), "check the tests\n").unwrap();
    git(&rig.project, &["add", "-A"]);
    git(&rig.project, &["commit", "-q", "-m", "rules"]);
    rig.ok(&["init"]);
    fs::write(rig.project.join(".autopilot").join("config.toml"), policy).unwrap();
    rig
}

fn a_policy_needs_trust() {
    let rig = with_policy("[policy]\nprotected = [\"RULES.md\"]\n");
    let job = rig.create(serde_json::json!({}));
    for command in ["start", "run"] {
        let output = rig.autopilot(&[command, &job.id]);
        assert!(!output.status.success());
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("autopilot trust"), "{error}");
    }
    assert!(rig.calls().is_empty());
    assert!(rig.ok(&["trust"]).contains("RULES.md"));
    rig.script(&["fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    // A changed policy must be read and trusted again.
    let file = rig.project.join(".autopilot").join("config.toml");
    fs::write(&file, "[policy.hooks]\ndeliver = \"echo changed\"\n").unwrap();
    rig.ok(&["task", "order", "more", "--job", &job.id]);
    assert!(!rig.autopilot(&["start", &job.id]).status.success());
    let inside = rig
        .command(&["trust"])
        .env("AUTOPILOT_SESSION", "1")
        .output()
        .unwrap();
    assert!(!inside.status.success(), "a session trusted a policy");
}

fn the_policy_shapes_the_environment() {
    let mut rig = with_policy(
        "[policy]\nenv_remove = [\"GATE_TEST_BLOCK*\"]\n[policy.env]\nGATE_TEST_SET = \"yes\"\n",
    );
    rig.environment = vec![("GATE_TEST_BLOCKED", "secret".to_string())];
    rig.ok(&["trust"]);
    // The verify command gets the same environment.
    let verify = if cfg!(windows) {
        "if defined GATE_TEST_BLOCKED (exit 1) else (if \"%GATE_TEST_SET%\"==\"yes\" (exit 0) else (exit 1))"
    } else {
        "test -z \"$GATE_TEST_BLOCKED\" && test \"$GATE_TEST_SET\" = yes"
    };
    let job = rig.create(serde_json::json!({ "tasks": [{ "title": "a", "verify": verify }] }));
    rig.script(&["fake see-env", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert_eq!(tasks(&job)[0].attempts, 0);
}

fn protected_files_cannot_be_changed() {
    let rig = with_policy("[policy]\nprotected = [\"RULES.md\", \"docs/**\"]\n");
    rig.ok(&["trust"]);
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake edit-rules", "fake restore-rules", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let task = &tasks(&job)[0];
    assert_eq!((task.status, task.attempts), (Status::Done, 1));
    // A review session that changes one ends the job at once.
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake done", "fake meddle"]);
    assert_eq!(rig.run(&job), JobStatus::Failed);
    assert!(job.load_state().unwrap().summary.contains("RULES.md"));
}

fn review_and_delivery_gate_a_task() {
    let deliver = if cfg!(windows) {
        "if exist ..\\allow (type \"%AUTOPILOT_TEMP%\\deliver-%AUTOPILOT_TASK%.json\" >> ..\\delivered.json) else (echo no > ..\\allow & exit 1)"
    } else {
        "if [ -f ../allow ]; then cat \"$AUTOPILOT_TEMP/deliver-$AUTOPILOT_TASK.json\" >> ../delivered.json; else echo no > ../allow; exit 1; fi"
    };
    let rig = with_policy(&format!(
        "[policy.review]\npaths = [\"src/**\"]\nprompt = \"review.md\"\nagent = \"spare\"\n[policy.hooks]\ndeliver = '''{deliver}'''\n"
    ));
    rig.ok(&["trust"]);
    // Work that was there before the task is not the task's.
    fs::write(rig.project.join("mine.txt"), "unfinished").unwrap();
    let job = rig.create(serde_json::json!({}));
    rig.script(&[
        "fake edit-code",
        "spare reject",
        "fake done",
        "spare approve",
        // The delivery failed once.
        "fake done",
        "spare approve",
        "fake complete",
    ]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let task = &tasks(&job)[0];
    assert_eq!(
        (task.status, task.attempts),
        (Status::Done, 2),
        "{task:?}
{}",
        task.last_failure
    );
    assert!(
        task.last_failure.contains("delivery failed"),
        "{}",
        task.last_failure
    );
    assert_eq!(rig.calls().len(), 7);
    let delivered =
        fs::read_to_string(rig.project.parent().unwrap().join("delivered.json")).unwrap();
    let delivered: serde_json::Value = serde_json::from_str(&delivered).unwrap();
    assert_eq!(delivered["files"], serde_json::json!(["src/code.txt"]));
    assert_eq!(delivered["excluded"], serde_json::json!(["mine.txt"]));
    assert_eq!(delivered["task"], "T1");
}

/// The notes about a hook that blocks sessions.
fn hook_notes(job: &JobDir) -> usize {
    fs::read_to_string(job.events_file())
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains("before_session hook failed"))
        .count()
}

fn a_failing_before_session_hook_starts_no_agent() {
    let rig = Rig::new();
    // Each try leaves a line, and shows what a hook is told.
    let hook = if cfg!(windows) {
        ">>tries.txt echo %AUTOPILOT_JOB% %AUTOPILOT_TASK% %AUTOPILOT_SESSION%& echo the server is down& exit 1"
    } else {
        "echo $AUTOPILOT_JOB $AUTOPILOT_TASK $AUTOPILOT_SESSION >> tries.txt; echo the server is down; exit 1"
    };
    let job = rig.create(serde_json::json!({ "hooks": { "before_session": hook } }));
    rig.retry_after_a_second();
    rig.script(&["fake done"]);
    rig.ok(&["start", &job.id]);
    let tries = || fs::read_to_string(rig.project.join("tries.txt")).unwrap_or_default();
    wait_until("three tries", || tries().lines().count() >= 3);
    assert!(job.is_running(), "the worker keeps trying");
    wait_until("the waiting state", || {
        job.load_state().unwrap().status == JobStatus::Waiting
    });
    rig.ok(&["stop", &job.id]);
    assert!(rig.calls().is_empty(), "an agent started");
    assert_eq!(job.load_state().unwrap().status, JobStatus::Stopped);
    // A try uses no session number and no attempt, and the task is open as before.
    let task = &tasks(&job)[0];
    assert_eq!((task.status, task.attempts), (Status::Open, 0));
    let expected = format!("{} T1 1", job.id);
    assert!(
        tries().lines().all(|line| line.trim() == expected),
        "{}",
        tries()
    );
    assert_eq!(hook_notes(&job), 1, "one note, not one for each try");
    let events = fs::read_to_string(job.events_file()).unwrap();
    assert!(events.contains("the server is down"), "{events}");
}

fn a_before_session_hook_that_recovers_costs_nothing() {
    let rig = Rig::new();
    // Fails on its first run only.
    let hook = if cfg!(windows) {
        r"if exist ..\allow (exit 0) else (echo x> ..\allow & exit 1)"
    } else {
        "if [ -f ../allow ]; then exit 0; else echo x > ../allow; exit 1; fi"
    };
    let job = rig.create(serde_json::json!({
        "hooks": { "before_session": hook },
        "limits": { "max_sessions": 2, "max_no_progress": 1 }
    }));
    rig.script(&["fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert_eq!(job.load_state().unwrap().sessions, 2);
    assert_eq!(tasks(&job)[0].attempts, 0);
    assert_eq!(hook_notes(&job), 1);
}

/// A report is a claim. A worker that dies before it checked the claim must check it again.
fn a_killed_worker_leaves_no_unchecked_task_done() {
    let rig = Rig::new();
    // Slow until the test says otherwise.
    let verify = if cfg!(windows) {
        r"if exist ..\quick (exit 0) else (ping -n 20 127.0.0.1 >nul)"
    } else {
        "test -f ../quick || sleep 20"
    };
    let job = rig.create(serde_json::json!({ "tasks": [{ "title": "a", "verify": verify }] }));
    rig.script(&["fake done"]);
    rig.ok(&["start", &job.id]);
    wait_until("the verify command", || {
        job.logs_dir().join("verify-T1-0001.out").exists()
    });
    kill(fs::read_to_string(job.pid_file()).unwrap().trim());
    wait_until("the end of the worker", || !job.is_running());
    assert_eq!(tasks(&job)[0].status, Status::Reported);

    fs::write(rig.project.parent().unwrap().join("quick"), "x").unwrap();
    rig.script(&["fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert_eq!(
        rig.calls(),
        ["fake T1 done", "fake T1 done", "fake  complete"]
    );
    let second = fs::read_to_string(job.logs_dir().join("session-0002.md")).unwrap();
    assert!(second.contains("stopped before verification"), "{second}");
    assert_eq!(tasks(&job)[0].attempts, 0);
}

/// Ends one process, as a crash or a power cut would: it gets no chance to tidy up.
fn kill(pid: &str) {
    let status = if cfg!(windows) {
        Command::new("taskkill").args(["/F", "/PID", pid]).output()
    } else {
        Command::new("kill").args(["-9", pid]).output()
    };
    assert!(status.unwrap().status.success(), "cannot kill {pid}");
}

/// A workspace where text files are always writable and `.bin` files are locked, as in a project that
/// keeps code editable. The user has `user.txt` open in the default changelist.
struct Depot {
    rig: Rig,
    /// The changelist of the pretended task.
    change: String,
    /// The pretended start of the session.
    since: String,
}

impl Depot {
    fn new() -> Option<Self> {
        let mut rig = Rig::new();
        if !rig.with_perforce() {
            println!("  (skipped: set AUTOPILOT_TEST_P4D to a p4d program)");
            return None;
        }
        let typemap = "Typemap:\n\ttext+w //....code\n\tbinary+l //....bin\n";
        let mut command = rig.p4_command(&["typemap", "-i"]);
        assert!(with_input(&mut command, typemap).status.success());
        let seed = new_change(&rig, "more files");
        for name in [
            "clean.code",
            "unsaved.code",
            "gone.code",
            "theirs.code",
            "old.code",
            "move.code",
            "tex.bin",
        ] {
            fs::write(
                rig.project.join(name),
                "first
",
            )
            .unwrap();
            rig.p4(&["add", "-c", &seed, name]);
        }
        rig.p4(&["submit", "-c", &seed]);
        let change = new_change(&rig, "autopilot job T1: work");
        // Work of the user that is not open, and a file of theirs that Perforce does not know.
        fs::write(
            rig.project.join("unsaved.code"),
            "the user's unsaved edit\n",
        )
        .unwrap();
        fs::remove_file({
            let gone = rig.project.join("gone.code");
            writable(&gone);
            gone
        })
        .unwrap();
        let notes = rig.project.join("users-notes.code");
        fs::write(&notes, "private\n").unwrap();
        let hour_ago = std::time::SystemTime::now() - Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&notes)
            .unwrap()
            .set_modified(hour_ago)
            .unwrap();
        let other = new_change(&rig, "the user's own changelist");
        rig.p4(&["edit", "-c", &other, "theirs.code"]);
        let since = chrono::Local::now().timestamp() - 5;
        Some(Self {
            rig,
            change,
            since: since.to_string(),
        })
    }

    /// `autopilot`, as a session of the task runs it. An empty `change` is a session without one.
    fn session(&self, arguments: &[&str], change: &str) -> Command {
        let temp = self.rig.home.join("temp");
        fs::create_dir_all(&temp).unwrap();
        let mut command = self.rig.command(arguments);
        command
            .env("AUTOPILOT_P4_FOLDER", &self.rig.project)
            .env("AUTOPILOT_P4_CHANGE", change)
            .env("AUTOPILOT_P4_SINCE", &self.since)
            .env("AUTOPILOT_P4_SUBMIT", "0")
            .env("AUTOPILOT_P4_HEARTBEAT", self.rig.home.join("heartbeat"))
            .env("AUTOPILOT_TEMP", temp)
            .env("P4IGNORE", ".p4ignore");
        command
    }

    fn does(&self, arguments: &[&str]) {
        let output = self.session(arguments, &self.change).output().unwrap();
        assert!(output.status.success(), "{arguments:?}: {output:?}");
    }

    fn refuses(&self, arguments: &[&str], words: &str) {
        let output = self.session(arguments, &self.change).output().unwrap();
        let said = String::from_utf8_lossy(&output.stderr).into_owned();
        assert!(!output.status.success(), "{arguments:?} was allowed");
        assert!(said.contains(words), "{arguments:?}: {said}");
    }

    /// The names of the open files with their action and changelist.
    fn opened(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .rig
            .p4(&["opened"])
            .lines()
            .filter_map(|line| line.strip_prefix("//depot/"))
            .map(|line| {
                let (name, rest) = line.split_once('#').unwrap();
                let words: Vec<&str> = rest.split_whitespace().collect();
                let change = if words[3] == "default" {
                    "default"
                } else {
                    words[4]
                };
                format!("{name} {} {change}", words[2])
            })
            .collect();
        lines.sort();
        lines
    }

    fn text(&self, name: &str) -> String {
        fs::read_to_string(self.rig.project.join(name)).unwrap()
    }

    fn someone_submits(&self, name: &str, text: &str) {
        let base = self.rig.home.parent().unwrap();
        someone_submits(base, &self.rig.environment, name, text);
    }

    /// What the user had is as it was.
    fn the_user_lost_nothing(&self) {
        assert_eq!(self.text("unsaved.code"), "the user's unsaved edit\n");
        assert_eq!(self.text("users-notes.code"), "private\n");
        assert_eq!(self.text("user.txt"), "the user's edit\n");
        assert!(!self.rig.project.join("gone.code").exists());
        let opened = self.opened();
        assert!(
            opened.contains(&"user.txt edit default".to_string()),
            "{opened:?}"
        );
        let in_default = opened.iter().filter(|l| l.ends_with(" default")).count();
        assert_eq!(in_default, 1, "{opened:?}");
        for name in ["unsaved", "gone", "users-notes"] {
            assert!(!opened.iter().any(|l| l.starts_with(name)), "{opened:?}");
        }
    }
}

/// An empty numbered changelist.
fn new_change(rig: &Rig, description: &str) -> String {
    let form = format!(
        "Change: new

Description:
	{description}
"
    );
    let output = with_input(&mut rig.p4_command(&["change", "-i"]), &form);
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.split_whitespace().nth(1).expect(&text).to_string()
}

fn p4_commands_take_only_files_that_are_safe() {
    let Some(depot) = Depot::new() else {
        return;
    };
    let n = depot.change.clone();
    let project = depot.rig.project.clone();

    depot.does(&["p4", "edit", "clean.code"]);
    depot.does(&["p4", "edit", "clean.code"]);
    depot.refuses(&["p4", "edit", "user.txt"], "the default changelist");
    depot.refuses(&["p4", "edit", "theirs.code"], "is open in changelist");
    depot.refuses(&["p4", "edit", "unsaved.code"], "nobody opened it");
    depot.refuses(&["p4", "edit", "gone.code"], "deleted without being opened");
    depot.refuses(&["p4", "delete", "unsaved.code"], "nobody opened it");
    depot.refuses(&["p4", "delete", "user.txt"], "the default changelist");
    depot.refuses(&["p4", "delete", "users-notes.code"], "before this session");
    depot.refuses(&["p4", "add", "users-notes.code"], "before this session");
    depot.refuses(
        &["p4", "move", "unsaved.code", "moved.code"],
        "nobody opened it",
    );
    depot.refuses(&["p4", "move", "clean.code", "user.txt"], "exists already");
    depot.refuses(&["p4", "edit", "never-was.code"], "autopilot p4 add");

    fs::write(project.join("made.code"), "new\n").unwrap();
    depot.does(&["p4", "add", "made.code"]);
    fs::write(project.join("odd@1#2%.code"), "new\n").unwrap();
    depot.does(&["p4", "add", "odd@1#2%.code"]);
    // An ignored file is no part of Perforce, and that is fine.
    fs::write(project.join(".p4ignore"), "ignored.log\n.p4ignore\n").unwrap();
    fs::write(project.join("ignored.log"), "log\n").unwrap();
    depot.does(&["p4", "add", "ignored.log"]);
    depot.does(&["p4", "delete", "old.code"]);
    assert!(!project.join("old.code").exists());
    depot.does(&["p4", "move", "move.code", "sub dir/moved.code"]);
    // A file that the task opened itself can still be deleted.
    depot.does(&["p4", "delete", "clean.code"]);
    fs::write(project.join("short.code"), "new\n").unwrap();
    depot.does(&["p4", "add", "short.code"]);
    depot.does(&["p4", "delete", "short.code"]);
    assert!(!project.join("short.code").exists());

    let opened = depot.opened();
    let ours: Vec<&str> = opened
        .iter()
        .filter_map(|line| line.strip_suffix(&format!(" {n}")))
        .collect();
    assert_eq!(
        ours,
        [
            "clean.code delete",
            "made.code add",
            "move.code move/delete",
            "odd%401%232%25.code add",
            "old.code delete",
            "sub dir/moved.code move/add",
        ],
        "{opened:?}"
    );
    depot.the_user_lost_nothing();

    // Someone else submits a newer binary. Perforce cannot merge it, so it is synced before the edit.
    depot.someone_submits(
        "tex.bin", "theirs
",
    );
    assert_eq!(
        depot.text("tex.bin"),
        "first
"
    );
    depot.does(&["p4", "edit", "tex.bin"]);
    assert_eq!(
        depot.text("tex.bin"),
        "theirs
"
    );
    assert!(
        depot
            .rig
            .p4(&["fstat", "-T", "haveRev", "tex.bin"])
            .contains("haveRev 2")
    );

    // A session without a changelist, such as a review, opens nothing.
    let output = depot
        .session(&["p4", "edit", "a.txt"], "")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!depot.opened().iter().any(|line| line.starts_with("a.txt")));
    // Outside a session the commands do nothing at all.
    assert!(
        !depot
            .rig
            .autopilot(&["p4", "edit", "a.txt"])
            .status
            .success()
    );
}

fn p4_hooks_open_files_and_refuse_the_rest() {
    let Some(depot) = Depot::new() else {
        return;
    };
    let project = depot.rig.project.clone();
    let hook = |event: &str, tool: &str, input: serde_json::Value| {
        let call = serde_json::json!({
            "hook_event_name": event, "tool_name": tool, "tool_input": input, "cwd": project,
        });
        let mut command = depot.session(&["p4", "hook"], &depot.change);
        let output = with_input(&mut command, &call.to_string());
        let said = String::from_utf8_lossy(&output.stdout).into_owned();
        (output.status.code(), said)
    };
    let write =
        |event: &str, name: &str| hook(event, "Edit", serde_json::json!({ "file_path": name }));
    let allowed = (Some(0), String::new());

    assert_eq!(hook("SessionStart", "", serde_json::json!({})), allowed);
    assert!(depot.rig.home.join("heartbeat").is_file());
    assert_eq!(write("PreToolUse", "clean.code"), allowed);
    for name in [
        "user.txt",
        "unsaved.code",
        "theirs.code",
        "users-notes.code",
        "gone.code",
    ] {
        let (code, said) = write("PreToolUse", name);
        assert!(
            code == Some(0) && said.contains("\"permissionDecision\":\"deny\""),
            "{name}: {said}"
        );
    }
    assert_eq!(write("PreToolUse", "fresh.code"), allowed);
    fs::write(project.join("fresh.code"), "new\n").unwrap();
    assert_eq!(write("PostToolUse", "fresh.code"), allowed);
    let opened = depot.opened();
    for file in ["clean.code edit", "fresh.code add"] {
        assert!(
            opened.contains(&format!("{file} {}", depot.change)),
            "{opened:?}"
        );
    }
    // A file outside the workspace, such as a note in the temp folder, is none of Perforce's business.
    let outside = depot.rig.home.join("note.md");
    assert_eq!(write("PreToolUse", &outside.display().to_string()), allowed);

    let shell = |line: &str| hook("PreToolUse", "Bash", serde_json::json!({ "command": line })).1;
    assert!(shell("p4 sync").contains("deny"));
    assert!(shell("cbt submit --no-submit").contains("deny"));
    assert_eq!(shell("p4 opened"), "");
    depot.the_user_lost_nothing();

    // What cannot be checked is refused: broken input, and a server that does not answer.
    let mut command = depot.session(&["p4", "hook"], &depot.change);
    assert_eq!(with_input(&mut command, "not json").status.code(), Some(2));
    let mut command = depot.session(&["p4", "hook"], &depot.change);
    command.env("P4PORT", "127.0.0.1:1");
    let call = serde_json::json!({
        "hook_event_name": "PreToolUse", "tool_name": "Write",
        "tool_input": { "file_path": "a.txt" }, "cwd": project,
    });
    assert_eq!(
        with_input(&mut command, &call.to_string()).status.code(),
        Some(2)
    );
}

fn a_hooked_agent_fills_its_changelist() {
    let mut rig = Rig::new();
    if !rig.with_perforce() {
        println!("  (skipped: set AUTOPILOT_TEST_P4D to a p4d program)");
        return;
    }
    let settings = rig.home.join("config.toml");
    let text = fs::read_to_string(&settings).unwrap();
    let hooked = text.replace(
        "[agents.fake]\n",
        "[agents.fake]\nhook_args = [\"{settings}\"]\n",
    );
    assert_ne!(text, hooked);
    fs::write(&settings, hooked).unwrap();

    let job = rig.create(serde_json::json!({ "perforce": "changelist" }));
    rig.script(&["fake p4-hooked", "fake nothing", "fake complete"]);
    // The review session runs no hook here, which the worker must notice.
    rig.script_for("", &["fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let number = tasks(&job)[0].changelist.unwrap().to_string();
    let opened = rig.p4(&["opened", "-c", &number]);
    assert!(
        opened.contains("a.txt") && opened.contains("made.txt"),
        "{opened}"
    );
    assert!(
        rig.p4(&["opened"])
            .contains("user.txt#1 - edit default change")
    );
    let user = fs::read_to_string(rig.project.join("user.txt")).unwrap();
    assert_eq!(user, "the user's edit\n");
    let events = fs::read_to_string(job.events_file()).unwrap();
    assert_eq!(
        events.matches("the Perforce hooks did not run").count(),
        1,
        "{events}"
    );
}

fn a_state_folder_keeps_dot_autopilot_clean() {
    let rig = Rig::new();
    let data = rig.project.join(".autopilot");
    fs::create_dir_all(&data).unwrap();
    let settings = "state_dir = \"Build/Temp/autopilot\"\n";
    fs::write(data.join("config.toml"), settings).unwrap();
    let job = rig.create(serde_json::json!({}));
    let state = rig.project.join("Build").join("Temp").join("autopilot");
    assert!(
        job.root().starts_with(state.join("jobs")),
        "{:?}",
        job.root()
    );
    assert!(job.load_job().unwrap().temp.starts_with(state.join("temp")));
    rig.script(&["fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    // The CLI finds the job from the project, and nothing was written in `.autopilot`.
    assert!(rig.ok(&["status"]).contains(&job.id));
    let left: Vec<PathBuf> = walk(&data);
    assert_eq!(left, [data.join("config.toml")]);
    assert_eq!(
        fs::read_to_string(data.join("config.toml")).unwrap(),
        settings
    );
    assert!(state.join(".gitignore").is_file() && state.join(".p4ignore").is_file());
    // A job whose folder is deleted by hand is forgotten, also in this place.
    fs::remove_dir_all(job.root()).unwrap();
    rig.ok(&["clean"]);
    assert!(Home::new(&rig.home).list_jobs().unwrap().is_empty());
    assert!(!rig.ok(&["clean", "--dry-run"]).contains(&job.id));
}

fn a_standing_job_waits_without_sessions() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({
        "standing": {}, "tasks": [], "id": "STANDING-1",
        "limits": { "max_sessions": "unlimited", "max_hours": "unlimited", "max_no_progress": 1 }
    }));
    assert_eq!(job.id, "STANDING-1");
    let saved = fs::read_to_string(job.job_file()).unwrap();
    assert!(saved.contains("\"max_sessions\": \"unlimited\""), "{saved}");
    assert!(
        tasks(&job).is_empty(),
        "no planning task for an empty queue"
    );
    rig.ok(&["start", &job.id]);
    let idle = || {
        let state = job.load_state().unwrap();
        state.status == JobStatus::Waiting && state.current == "waiting for tasks"
    };
    wait_until("the empty queue", idle);
    thread::sleep(Duration::from_secs(2));
    assert!(rig.calls().is_empty(), "waiting started a session");

    rig.script(&["fake done"]);
    rig.ok(&[
        "task",
        "add",
        "--title",
        "later work",
        "--id",
        "ENGINE-REMOVE-01",
        "--job",
        &job.id,
    ]);
    wait_until("the task", || {
        tasks(&job)
            .first()
            .is_some_and(|t| t.status == Status::Done)
    });
    wait_until("the wait again", idle);
    rig.script(&["fake done"]);
    rig.ok(&[
        "task",
        "order",
        "now this",
        "--id",
        "ORDER-7",
        "--acceptance",
        "it works",
        "--job",
        &job.id,
    ]);
    wait_until("the order", || {
        tasks(&job).iter().all(|t| t.status == Status::Done)
    });
    wait_until("the last wait", idle);
    assert!(job.is_running());
    // Two tasks, two sessions, and no review.
    assert_eq!(
        rig.calls(),
        ["fake ENGINE-REMOVE-01 done", "fake ORDER-7 done"]
    );
    let prompt = fs::read_to_string(job.logs_dir().join("session-0002.md")).unwrap();
    assert!(prompt.contains("it works"), "{prompt}");
    // A taken id is refused.
    let again = rig.autopilot(&[
        "task", "add", "--title", "x", "--id", "order-7", "--job", &job.id,
    ]);
    assert!(!again.status.success());
    rig.ok(&["stop", &job.id]);
    assert_eq!(job.load_state().unwrap().status, JobStatus::Stopped);
    // And so is a taken job id.
    let plan = rig.home.join("plan.json");
    let output = rig.autopilot(&["job", "create", "--from", plan.to_str().unwrap()]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("exists already"));
}

fn a_large_queue_keeps_its_ids_and_its_prompts_stay_small() {
    let rig = Rig::new();
    let many: Vec<serde_json::Value> = (1..=150)
        .map(|n| serde_json::json!({ "id": format!("ENGINE-REMOVE-{n:03}"), "title": "one item" }))
        .collect();
    let job = rig.create(serde_json::json!({ "tasks": many }));
    let ids: Vec<String> = tasks(&job).iter().map(|t| t.id.clone()).collect();
    assert_eq!(ids.len(), 150);
    assert_eq!(ids[149], "ENGINE-REMOVE-150");
    assert!(
        rig.ok(&["task", "list", "--job", &job.id])
            .contains("ENGINE-REMOVE-150")
    );

    // The prompt of one task, after 20 tasks are done and after 140.
    let prompt_after = |done: usize| {
        for id in &ids[..done] {
            job.queue()
                .update(id, |t| {
                    t.status = Status::Done;
                    t.result = "finished".into();
                    Ok(())
                })
                .unwrap();
        }
        let next = &ids[done];
        rig.script(&["fake nothing"]);
        let mut saved = job.load_job().unwrap();
        saved.limits.max_sessions = 1;
        autopilot::store::write_json(&job.job_file(), &saved).unwrap();
        rig.run(&job);
        let number = job.load_state().unwrap().sessions;
        let text =
            fs::read_to_string(job.logs_dir().join(format!("session-{number:04}.md"))).unwrap();
        assert!(text.contains(&format!("## Your task: {next}")), "{text}");
        text.len()
    };
    let (early, late) = (prompt_after(20), prompt_after(140));
    assert!(late < early + 100, "{early} then {late}");
}

fn rule_files_and_times_follow_the_phase() {
    let rig = Rig::new();
    rig.retry_after_a_second();
    fs::write(
        rig.project.join("work-rules.md"),
        "Build before you report.\n",
    )
    .unwrap();
    let job = rig.create(serde_json::json!({
        "rules": ["For every phase."],
        "phase_rules": {
            "work": [{ "file": "work-rules.md" }],
            "review": ["Only for reviews."]
        },
        "roles": { "work": { "session_minutes": 180 }, "default": { "session_minutes": 75 } },
        "tasks": [{ "title": "a" }, { "title": "b" }]
    }));
    // The file changes between two sessions, which the second one sees.
    rig.script(&["fake edit-rule-file", "fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let prompt =
        |n: u32| fs::read_to_string(job.logs_dir().join(format!("session-{n:04}.md"))).unwrap();
    let (first, second, review) = (prompt(1), prompt(2), prompt(3));
    for text in [&first, &second, &review] {
        assert!(text.contains("For every phase."));
    }
    assert!(first.contains("Build before you report.") && first.contains("about 180 minutes"));
    assert!(second.contains("And test it."), "{second}");
    assert!(review.contains("Only for reviews.") && review.contains("about 75 minutes"));
    assert!(!review.contains("Build before you report.") && !first.contains("Only for reviews."));

    // Without its rule file, no session starts.
    fs::remove_file(rig.project.join("work-rules.md")).unwrap();
    rig.ok(&["task", "order", "more", "--job", &job.id]);
    let before = rig.calls().len();
    rig.ok(&["start", &job.id]);
    wait_until("the wait", || {
        job.load_state()
            .unwrap()
            .current
            .contains("a rule file is missing")
    });
    rig.ok(&["stop", &job.id]);
    assert_eq!(rig.calls().len(), before);
}

fn another_queue_can_be_imported() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({ "standing": {}, "tasks": [] }));
    let item = |id: &str, status: &str, owner: bool| {
        serde_json::json!({ "id": id, "title": format!("title
  {id}"), "kind": "implement",
            "status": status, "owner": owner, "acceptance": "works", "result": "why", "command": [] })
    };
    let mut items = vec![
        item("OLD-1", "done", false),
        item("B", "open", false),
        item("PARKED-1", "parked", false),
        item("OWNER-NEW", "open", true),
        item("OWNER-OLD", "open", true),
        item("NOW", "active", false),
        item("C", "open", false),
    ];
    items.push(
        serde_json::json!({ "id": "PACK", "title": "package", "kind": "command",
        "status": "open", "owner": false, "command": ["package", "--out", "a folder"], "acceptance": null, "result": null }),
    );
    let file = rig.home.join("queue.json");
    fs::write(&file, serde_json::json!({ "items": items }).to_string()).unwrap();
    let import = |extra: &[&str]| {
        let mut arguments = vec!["task", "import", "--from", file.to_str().unwrap()];
        arguments.extend(["--command-prefix", "tool", "--job", &job.id]);
        arguments.extend(extra);
        rig.autopilot(&arguments)
    };
    let dry = import(&["--dry-run"]);
    assert!(String::from_utf8_lossy(&dry.stdout).contains("8 items: 6 open, 1 blocked, 1 done"));
    assert!(tasks(&job).is_empty(), "a dry run adds nothing");
    assert!(import(&[]).status.success());
    let all = tasks(&job);
    let ids: Vec<&str> = all.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(
        ids,
        [
            "OLD-1",
            "NOW",
            "OWNER-NEW",
            "OWNER-OLD",
            "B",
            "C",
            "PACK",
            "PARKED-1"
        ]
    );
    assert!(all.iter().all(|t| !t.priority));
    assert_eq!(all[1].title, "title NOW");
    assert_eq!(
        all[6].command.as_deref(),
        Some("tool package --out \"a folder\"")
    );
    assert_eq!(all[7].status, Status::Blocked);
    assert!(all[7].result.contains("why"));
    // A second import would double ids: nothing is added.
    assert!(!import(&[]).status.success());
    assert_eq!(tasks(&job).len(), 8);
    // A new order goes before all of them.
    rig.ok(&["task", "order", "first this", "--job", &job.id]);
    rig.script(&["fake done"]);
    rig.ok(&["start", &job.id]);
    wait_until("the first session", || !rig.calls().is_empty());
    rig.ok(&["stop", &job.id]);
    assert_eq!(rig.calls()[0], "fake T1 done");
}

/// Writes `seen-low` when this process has both low priorities, then `seen-normal` when it has the
/// normal ones again.
fn watch_own_priority(folder: &Path) {
    let began = Instant::now();
    let mut low_seen = false;
    while began.elapsed() < WAIT {
        let (cpu, gpu) = own_priority();
        if !low_seen && cpu == "below normal" && gpu == 0 {
            low_seen = true;
            fs::write(folder.join("seen-low"), "x").unwrap();
        }
        if low_seen && cpu == "normal" && gpu == 2 {
            fs::write(folder.join("seen-normal"), "x").unwrap();
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(windows)]
fn own_priority() -> (&'static str, i32) {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Threading::{
        BELOW_NORMAL_PRIORITY_CLASS, GetCurrentProcess, GetPriorityClass, NORMAL_PRIORITY_CLASS,
    };
    #[link(name = "gdi32")]
    unsafe extern "system" {
        fn D3DKMTGetProcessSchedulingPriorityClass(process: HANDLE, class: *mut i32) -> i32;
    }
    // SAFETY: the handle of the current process needs no closing, and `gpu` outlives the call.
    unsafe {
        let mut gpu = -1;
        D3DKMTGetProcessSchedulingPriorityClass(GetCurrentProcess(), &mut gpu);
        let cpu = match GetPriorityClass(GetCurrentProcess()) {
            BELOW_NORMAL_PRIORITY_CLASS => "below normal",
            NORMAL_PRIORITY_CLASS => "normal",
            _ => "other",
        };
        (cpu, gpu)
    }
}

#[cfg(not(windows))]
fn own_priority() -> (&'static str, i32) {
    ("other", -1)
}

fn low_priority_reaches_a_grandchild() {
    if !cfg!(windows) {
        return;
    }
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake priority", "fake complete"]);
    rig.ok(&["priority", "low", &job.id]);
    rig.ok(&["start", &job.id]);
    let began = Instant::now();
    wait_until("the low priority", || rig.home.join("seen-low").exists());
    assert!(began.elapsed() < Duration::from_secs(20));
    rig.ok(&["priority", "normal", &job.id]);
    wait_until("the normal priority", || {
        rig.home.join("seen-normal").exists()
    });
    wait_until("the end", || !job.is_running());
}

fn a_notify_command_gets_every_note() {
    let command = if cfg!(windows) {
        "type \"%AUTOPILOT_NOTE_FILE%\" >> notes-got.txt & exit 1"
    } else {
        "cat \"$AUTOPILOT_NOTE_FILE\" >> notes-got.txt; exit 1"
    };
    // The command fails every time, which must not matter to the job.
    let rig = Rig::with_config(&format!("[notify]\ncommand = '''{command}'''\n"));
    let job = rig.create(serde_json::json!({}));
    rig.script(&["fake done", "fake complete"]);
    assert_eq!(rig.run(&job), JobStatus::Completed);
    let got = fs::read_to_string(rig.project.join("notes-got.txt")).unwrap();
    for event in ["started", "task T1 done", "completed"] {
        assert!(got.contains(event), "no '{event}' note in {got}");
    }
    let prompt = fs::read_to_string(job.logs_dir().join("session-0001.md")).unwrap();
    assert!(prompt.contains("## Proof pictures"), "{prompt}");
    // A project's file cannot choose the command.
    rig.ok(&["init"]);
    fs::write(
        rig.project.join(".autopilot").join("config.toml"),
        "[notify]\ncommand = \"evil\"\n",
    )
    .unwrap();
    let output = rig.autopilot(&["start", &job.id]);
    assert!(String::from_utf8_lossy(&output.stderr).contains("only in your own config"));
}

fn only_a_lost_worker_starts_at_logon() {
    let rig = Rig::new();
    let job = rig.create(serde_json::json!({}));
    let home = rig.home.display().to_string();
    let logon = || rig.ok(&["logon", &job.id, "--home", &home, "--now"]);
    // Never started: nothing to bring back.
    logon();
    assert!(!job.is_running());
    rig.script(&["fake slow"]);
    rig.ok(&["start", &job.id]);
    wait_until("the session", || !rig.calls().is_empty());
    kill(fs::read_to_string(job.pid_file()).unwrap().trim());
    wait_until("the end of the worker", || !job.is_running());
    rig.script(&["fake slow"]);
    logon();
    wait_until("the worker again", || job.is_running());
    wait_until("its session", || rig.calls().len() == 2);
    // Stopped by the user: a logon leaves it.
    rig.ok(&["stop", &job.id]);
    logon();
    assert!(!job.is_running());
    // A stop of a worker that is gone counts too.
    rig.script(&["fake slow"]);
    rig.ok(&["start", &job.id]);
    wait_until("the session", || rig.calls().len() == 3);
    kill(fs::read_to_string(job.pid_file()).unwrap().trim());
    wait_until("the end of the worker", || !job.is_running());
    rig.ok(&["stop", &job.id]);
    logon();
    assert!(!job.is_running());
}

/// A command is over when its own process ends. What it left running is ended, not waited for.
fn a_helper_left_behind_holds_nothing_up() {
    let rig = Rig::new();
    // The verify command leaves a helper too, one that would run for long.
    let verify = if cfg!(windows) {
        "start /b ping -n 40 127.0.0.1 >nul 2>&1"
    } else {
        "sleep 40 >/dev/null 2>&1 &"
    };
    let job = rig.create(serde_json::json!({ "tasks": [{ "title": "a", "verify": verify }] }));
    rig.script(&["fake leaves-helper", "fake complete"]);
    let began = Instant::now();
    assert_eq!(rig.run(&job), JobStatus::Completed);
    assert!(
        began.elapsed() < Duration::from_secs(25),
        "the worker waited for a helper: {:?}",
        began.elapsed()
    );
    thread::sleep(SURVIVOR_DELAY + Duration::from_secs(2));
    assert!(
        !rig.home.join("helper-survived").exists(),
        "the agent's helper was not ended"
    );
}

/// A release server on this computer: `/latest` forwards to the tag, `/download/…` gives the files.
fn release_server(latest: &str, files: Vec<(String, Vec<u8>)>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let latest = format!("{address}/tag/{latest}");
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut first = String::new();
            let _ = reader.read_line(&mut first);
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
            }
            let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
            let found = files.iter().find(|(name, _)| *name == path);
            let (head, body) = if path == "/latest" {
                (format!("302 Found\r\nLocation: {latest}"), Vec::new())
            } else if let Some((_, body)) = found {
                ("200 OK".to_string(), body.clone())
            } else {
                ("404 Not Found".to_string(), Vec::new())
            };
            let stream = reader.get_mut();
            let _ = write!(
                stream,
                "HTTP/1.1 {head}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(&body);
        }
    });
    address
}

fn update_installs_only_a_good_release() {
    use sha2::{Digest, Sha256};
    let rig = Rig::new();
    let base = rig.home.parent().unwrap();
    let name = if cfg!(windows) {
        "autopilot.exe"
    } else {
        "autopilot"
    };
    // The "release" holds this very build, so it reports this version and no other.
    let staging = base.join("staging");
    fs::create_dir_all(&staging).unwrap();
    fs::copy(AUTOPILOT, staging.join(name)).unwrap();
    let processor = std::env::consts::ARCH;
    let archive = match std::env::consts::OS {
        "windows" => format!("autopilot-{processor}-pc-windows-msvc.zip"),
        "linux" => format!("autopilot-{processor}-unknown-linux-musl.tar.gz"),
        _ => format!("autopilot-{processor}-apple-darwin.tar.gz"),
    };
    let packed = base.join(&archive);
    let mut tar = if cfg!(windows) {
        let windows = std::env::var("SystemRoot").unwrap();
        let mut command = Command::new(Path::new(&windows).join("System32").join("tar.exe"));
        command.args(["-a", "-cf"]);
        command
    } else {
        let mut command = Command::new("tar");
        command.arg("-czf");
        command
    };
    let made = tar.arg(&packed).arg("-C").arg(&staging).arg(name).status();
    assert!(made.unwrap().success());
    let bytes = fs::read(&packed).unwrap();
    let sums: String = Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let version = env!("CARGO_PKG_VERSION");
    let release = |tag: &str, sums: &str| {
        vec![
            (
                format!("/download/{tag}/SHA256SUMS"),
                format!("{sums}  {archive}\n").into_bytes(),
            ),
            (format!("/download/{tag}/{archive}"), bytes.clone()),
        ]
    };
    let tag = format!("v{version}");
    let mut files = release(&tag, &sums);
    files.extend(release("v999.0.0", &sums));
    let good = release_server("v999.0.0", files);
    let broken = release_server(&tag, release(&tag, &"0".repeat(64)));

    let installed = base.join("installed");
    fs::create_dir_all(&installed).unwrap();
    let program = installed.join(name);
    fs::copy(AUTOPILOT, &program).unwrap();
    let update = |server: &str, arguments: &[&str], session: bool| {
        let mut command = Command::new(&program);
        command
            .arg("update")
            .args(arguments)
            .current_dir(&rig.project)
            .env("AUTOPILOT_HOME", &rig.home)
            .env("AUTOPILOT_RELEASES", server)
            // No skill of the real user is looked at.
            .env("HOME", base)
            .env("USERPROFILE", base)
            .env_remove("AUTOPILOT_SESSION");
        if session {
            command.env("AUTOPILOT_SESSION", "1");
        }
        let output = command.output().unwrap();
        let said = String::from_utf8_lossy(&output.stdout).into_owned()
            + &String::from_utf8_lossy(&output.stderr);
        (output.status.success(), said)
    };
    let copies = || {
        fs::read_dir(&installed)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy() != name)
            .count()
    };

    let (ok, said) = update(&good, &["--check"], false);
    assert!(ok && said.contains("999.0.0 is available"), "{said}");
    // The latest release is not what its tag says.
    let (ok, said) = update(&good, &[], false);
    assert!(!ok && said.contains("reports"), "{said}");
    let (ok, said) = update(&broken, &["--force"], false);
    assert!(!ok && said.contains("checksum"), "{said}");
    let (ok, said) = update(&broken, &[], false);
    assert!(ok && said.contains("nothing to do"), "{said}");
    let (ok, said) = update(&good, &["--version", &tag, "--force"], true);
    assert!(!ok && said.contains("session"), "{said}");
    let (ok, said) = update("http://example.invalid/releases", &[], false);
    assert!(!ok && said.contains("https"), "{said}");
    // A release that cannot read the settings is not installed.
    let settings = rig.home.join("config.toml");
    let usual = fs::read_to_string(&settings).unwrap();
    fs::write(&settings, format!("a_newer_setting = true\n{usual}")).unwrap();
    let (ok, said) = update(&good, &["--version", &tag, "--force"], false);
    assert!(!ok && said.contains("cannot read your settings"), "{said}");
    fs::write(&settings, usual).unwrap();
    assert_eq!(copies(), 0, "a refused update left files");

    let (ok, said) = update(&good, &["--version", &tag, "--force"], false);
    assert!(ok && said.contains("Updated from"), "{said}");
    let output = Command::new(&program).arg("--version").output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        format!("autopilot {version}")
    );
}

fn status_keeps_the_sections_apart() {
    let rig = Rig::new();
    let many: Vec<serde_json::Value> = (1..=40)
        .map(|n| serde_json::json!({ "id": format!("ITEM-{n:02}"), "title": format!("ITEM-{n:02} do part {n}") }))
        .collect();
    let job = rig.create(serde_json::json!({ "tasks": many }));
    let set = |id: &str, status: Status, updated: &str| {
        job.queue()
            .update(id, |t| {
                t.status = status;
                t.result = format!("reason of {id}");
                Ok(())
            })
            .unwrap();
        let mut file: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(job.tasks_file()).unwrap()).unwrap();
        for task in file["tasks"].as_array_mut().unwrap() {
            if task["id"] == id {
                task["updated"] = updated.into();
            }
        }
        fs::write(job.tasks_file(), file.to_string()).unwrap();
    };
    for n in 1..=8 {
        set(
            &format!("ITEM-{n:02}"),
            Status::Done,
            &format!("2026-01-0{n} 10:00:00"),
        );
    }
    for n in 9..=15 {
        set(
            &format!("ITEM-{n:02}"),
            Status::Blocked,
            "2026-01-01 10:00:00",
        );
    }
    set("ITEM-30", Status::Active, "2026-01-01 10:00:00");

    let all = rig.ok(&["status", &job.id]);
    let at = |text: &str| {
        all.find(text)
            .unwrap_or_else(|| panic!("no '{text}' in {all}"))
    };
    let (open, blocked, done) = (
        at("OPEN, in the order they run (25)"),
        at("BLOCKED (7)"),
        at("DONE, newest first (8)"),
    );
    assert!(open < blocked && blocked < done, "{all}");
    // The active task is the next to run; each long section is cut and says where the rest is.
    assert!(at("ITEM-30") < at("ITEM-16"));
    assert!(all.contains("15 more: autopilot status --open"), "{all}");
    assert!(all.contains("2 more: autopilot status --blocked"), "{all}");
    assert!(all.contains("3 more: autopilot status --done"), "{all}");
    assert!(
        at("ITEM-08") < at("ITEM-04"),
        "the newest finished task is first"
    );
    assert!(!all.contains("ITEM-01"), "{all}");
    assert!(!all.contains("ITEM-30 ITEM-30"), "the id is said once");

    let only = rig.ok(&["status", &job.id, "--blocked"]);
    assert!(
        only.contains("ITEM-15") && only.contains("reason of ITEM-15"),
        "{only}"
    );
    assert!(!only.contains("ITEM-16") && !only.contains("DONE") && !only.contains("progress"));
    let two = rig.ok(&["status", &job.id, "--open", "--done"]);
    assert!(two.contains("ITEM-40") && two.contains("ITEM-01") && !two.contains("BLOCKED"));
    assert!(
        !rig.autopilot(&["status", "--done", "--all"])
            .status
            .success()
    );
}

/// The real startup entry of this system, started the way the system starts it at a logon. It changes
/// the user's startup entries for a moment, so it runs only when asked: CI sets the variable.
fn the_system_starts_a_lost_worker_at_logon() {
    if std::env::var_os("AUTOPILOT_TEST_AUTOSTART").is_none() {
        println!("  (skipped: set AUTOPILOT_TEST_AUTOSTART to change real startup entries)");
        return;
    }
    let rig = Rig::new();
    let id = format!("autostart-test-{}", std::process::id());
    let job = rig.create(serde_json::json!({ "id": id }));
    let status = || rig.ok(&["autostart", "--status", &id]);
    assert!(status().contains(": off"), "{}", status());

    rig.script(&["fake slow"]);
    rig.ok(&["start", &id]);
    wait_until("the session", || !rig.calls().is_empty());
    // A test must not open a real Claude Code session.
    let enabled = rig.ok(&["autostart", &id, "--no-session"]);
    // Whatever happens below, the entry does not stay on the computer.
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let said = status();
        assert!(said.contains(": on."), "{enabled}\n{said}");
        assert!(said.contains("starts again after a restart"), "{said}");
        assert!(!said.contains("another autopilot"), "{said}");
        assert!(rig.ok(&["status", &id]).contains("starts again at logon"));

        // The computer goes down: the worker is gone and did not say goodbye.
        kill(fs::read_to_string(job.pid_file()).unwrap().trim());
        wait_until("the end of the worker", || !job.is_running());
        rig.script(&["fake slow"]);
        run_the_startup_entry(&id);
        // The entry waits a minute before it looks.
        let began = Instant::now();
        while !job.is_running() {
            assert!(
                began.elapsed() < Duration::from_secs(150),
                "the system did not bring the worker back\n{}",
                startup_diagnosis(&id)
            );
            thread::sleep(Duration::from_millis(500));
        }
        // It stays: the system did not end it with the command that started it.
        thread::sleep(Duration::from_secs(10));
        assert!(job.is_running(), "{}", startup_diagnosis(&id));
        wait_until("its session", || rig.calls().len() == 2);
        rig.ok(&["stop", &id]);
        assert!(status().contains("starts nothing"), "{}", status());
    }));
    rig.ok(&["autostart", "--remove", &id]);
    if let Err(failure) = result {
        std::panic::resume_unwind(failure);
    }
    assert!(status().contains(": off"), "{}", status());
}

/// Starts the entry through the system's own startup machinery.
fn run_the_startup_entry(id: &str) {
    let run = |program: &str, arguments: &[&str]| {
        let output = Command::new(program).args(arguments).output().unwrap();
        assert!(
            output.status.success(),
            "{program} {arguments:?}: {output:?}"
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    };
    if cfg!(windows) {
        // What Windows does at a logon: it runs the line of the entry.
        let key = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        let query = run("reg", &["query", key, "/v", &format!("autopilot {id}")]);
        let line = query
            .lines()
            .find_map(|line| line.split_once("REG_SZ"))
            .expect("the entry")
            .1
            .trim()
            .to_string();
        let output = run_shell_with_input(&line, "");
        assert!(output.status.success(), "{output:?}");
    } else if cfg!(target_os = "macos") {
        let user = run("id", &["-u"]);
        let file = std::env::home_dir()
            .unwrap()
            .join("Library/LaunchAgents")
            .join(format!("io.github.autopilot.{id}.plist"));
        // Loading an agent runs it, as a login does.
        run(
            "launchctl",
            &["bootstrap", &format!("gui/{user}"), file.to_str().unwrap()],
        );
    } else {
        run(
            "systemctl",
            &["--user", "start", &format!("autopilot-{id}.service")],
        );
    }
}

fn startup_diagnosis(id: &str) -> String {
    let said = |program: &str, arguments: &[&str]| {
        Command::new(program)
            .args(arguments)
            .output()
            .map(|o| {
                String::from_utf8_lossy(&o.stdout).into_owned()
                    + &String::from_utf8_lossy(&o.stderr)
            })
            .unwrap_or_default()
    };
    if cfg!(target_os = "macos") {
        let user = said("id", &["-u"]);
        said(
            "launchctl",
            &[
                "print",
                &format!("gui/{}/io.github.autopilot.{id}", user.trim()),
            ],
        )
    } else if cfg!(windows) {
        String::new()
    } else {
        said("journalctl", &["--user", "-n", "50", "--no-pager"])
            + &said(
                "systemctl",
                &["--user", "status", &format!("autopilot-{id}.service")],
            )
    }
}

fn walk(folder: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in fs::read_dir(folder).unwrap().flatten() {
        if entry.path().is_dir() {
            files.extend(walk(&entry.path()));
        } else {
            files.push(entry.path());
        }
    }
    files
}
