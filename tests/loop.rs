//! End-to-end tests of the worker. They run the real `autopilot` binary with a scripted fake agent.
//! This test program is the fake agent too, so it has its own `main` (`harness = false`).

use autopilot::store::{Home, JobDir, JobStatus, Status, Task};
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
    if let Some(marker) = std::env::var_os("FAKE_SURVIVOR") {
        thread::sleep(SURVIVOR_DELAY);
        fs::write(marker, "the process tree was not ended").unwrap();
        return;
    }
    let arguments: Vec<String> = std::env::args().skip(1).collect();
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
fn fake_agent(arguments: &[String]) -> i32 {
    let name = arguments.last().expect("the agent name");
    let home = PathBuf::from(std::env::var("AUTOPILOT_HOME").unwrap());
    let task = std::env::var("AUTOPILOT_TASK").unwrap();
    let prompt = arguments[0]
        .trim_start_matches("Read the file ")
        .trim_end_matches(" and follow it exactly.");
    let prompt = fs::read_to_string(prompt).expect("the prompt file exists");
    let script = fs::read_to_string(home.join("script")).unwrap_or_default();
    let mut lines = script.lines();
    let line = lines.next().unwrap_or("none nothing").to_string();
    fs::write(home.join("script"), lines.collect::<Vec<_>>().join("\n")).unwrap();
    let (expected, behaviour) = line.split_once(' ').unwrap();
    append(&home.join("calls"), &format!("{name} {task} {behaviour}"));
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
        "fix-job" => {
            fs::write("job.ok", "ok").unwrap();
            report(&["task", "done", &task, "--result", "fixed"]);
        }
        "block" => report(&["task", "block", &task, "--reason", "need a key"]),
        "complete" => {
            assert!(prompt.contains("final review"));
            report(&["job", "complete", "--summary", "all checked"]);
        }
        "add" => report(&["task", "add", "--title", "more work"]),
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
            _root: root,
            home,
            project,
        }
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
            .env("AUTOPILOT_HOME", &self.home)
            .env_remove("AUTOPILOT_JOB")
            .env_remove("AUTOPILOT_SESSION")
            .env_remove("AUTOPILOT_TEAMS_WEBHOOK")
            .env_remove("AUTOPILOT_SLACK_WEBHOOK");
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
    let job = rig.create(serde_json::json!({}));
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

fn notes_reach_the_webhook() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/secret-token", listener.local_addr().unwrap());
    let received = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = received.clone();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let mut length = 0;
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
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            sink.lock().unwrap().push(String::from_utf8(body).unwrap());
            let _ = reader.get_mut().write_all(
                b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    });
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
