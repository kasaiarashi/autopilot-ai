//! The commands that show what is going on: status, job list, limits, logs and the live transcripts.

use crate::cli::autostart::Startup;
use crate::perforce::login::{self, Login};
use crate::say;
use crate::store::{Delivery, Home, Job, JobDir, JobState, JobStatus, SharedLimits, Status, Task};
use crate::ui::{self, BLUE, BOLD, CYAN, DIM, HEADING, MAGENTA, RED, YELLOW, paint};
use crate::worker::transcript::clean;
use anyhow::{Context, Result};
use chrono::Local;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

const FOLLOW_PAUSE: Duration = Duration::from_millis(700);
/// How much of a file `watch` reads to find the last lines.
const TAIL_BYTES: u64 = 64 * 1024;
const LIVE_LINES: usize = 4;
const SUMMARY_LINES: usize = 12;

/// The last lines of a text file, and its length.
fn tail(path: &Path, lines: usize) -> (Vec<String>, u64) {
    let read = || -> std::io::Result<(Vec<u8>, u64)> {
        let mut file = File::open(path)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(TAIL_BYTES)))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok((bytes, length))
    };
    let Ok((bytes, length)) = read() else {
        return (Vec::new(), 0);
    };
    let text = String::from_utf8_lossy(&bytes);
    let all: Vec<&str> = text.lines().collect();
    let last = all[all.len().saturating_sub(lines)..]
        .iter()
        .map(|line| line.to_string())
        .collect();
    (last, length)
}

fn session_file(dir: &JobDir, number: u32, extension: &str) -> PathBuf {
    dir.logs_dir()
        .join(format!("session-{number:04}.{extension}"))
}

/// Where to read what a session does. Claude writes its progress to the transcript (`.log`). Codex and
/// other agents print theirs to standard error (`.err`) and only the final answer to the transcript, so
/// the larger of the two shows the work.
fn live_file(dir: &JobDir, number: u32) -> PathBuf {
    let size = |path: &Path| std::fs::metadata(path).map_or(0, |m| m.len());
    let log = session_file(dir, number, "log");
    let err = session_file(dir, number, "err");
    // A first warning on standard error must not win over a transcript that is about to start.
    if size(&err) > size(&log).max(2048) {
        err
    } else {
        log
    }
}

fn is_err(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "err")
}

/// A command that Codex runs is printed as `"<shell>.exe" -Command '<script>'` with doubled backslashes.
/// The shell's long path hides the script, so it is cut off: `pwsh: <script>`.
fn plain_command(text: &str) -> String {
    let text = text.replace("\\\\", "\\");
    let Some(rest) = text.strip_prefix('"') else {
        return text;
    };
    let Some((program, arguments)) = rest.split_once('"') else {
        return text;
    };
    let name = program
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(program)
        .trim_end_matches(".exe");
    let script = arguments
        .trim_start()
        .strip_prefix("-Command")
        .or_else(|| arguments.trim_start().strip_prefix("/c"))
        .or_else(|| arguments.trim_start().strip_prefix("-lc"))
        .or_else(|| arguments.trim_start().strip_prefix("-c"))
        .unwrap_or(arguments)
        .trim();
    format!("{name}: {}", script.trim_matches('\''))
}

/// One line of at most `limit` characters. A long one keeps its start and, longer, its end: a script
/// begins with set-up that all scripts share, and ends with what it does.
fn elide(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = line.chars().collect();
    if chars.len() <= limit || limit < 12 {
        return ui::clip(&line, limit);
    }
    let head = limit / 3;
    let tail = limit - head - 3;
    let start: String = chars[..head].iter().collect();
    let end: String = chars[chars.len() - tail..].iter().collect();
    format!("{start} … {end}")
}

/// What Codex prints to standard error holds whole files and command output. Only its own lines are
/// of use while watching: what it says (after `codex`), the commands it runs (after `exec`), and how
/// they ended. `after_marker` carries over from the previous call.
fn progress_lines(lines: Vec<String>, after_marker: &mut bool) -> Vec<String> {
    let mut kept = Vec::new();
    for line in lines {
        let text = line.trim();
        let marker = matches!(text, "codex" | "exec");
        let ended = text.starts_with("succeeded in") || text.starts_with("failed in");
        if (*after_marker && !text.is_empty()) || ended {
            let clipped = elide(&plain_command(text), ui::width().saturating_sub(6));
            kept.push(if ended {
                format!("  {clipped}")
            } else {
                clipped
            });
        }
        if !text.is_empty() {
            *after_marker = marker;
        }
    }
    kept
}

/// The last `count` lines that show what a session does.
fn live_tail(path: &Path, count: usize) -> (Vec<String>, u64) {
    if !is_err(path) {
        return tail(path, count);
    }
    // Most of the file is output that is left out, so a longer stretch is read.
    let (raw, length) = tail(path, count * 200);
    let mut kept = progress_lines(raw, &mut false);
    kept.drain(..kept.len().saturating_sub(count));
    (kept, length)
}

/// The label of a job's state as shown to the user.
fn shown_status(state: &JobState, running: bool) -> (String, anstyle::Style, &'static str) {
    // A worker that was killed or lost to a restart cannot record its end.
    if !running && matches!(state.status, JobStatus::Running | JobStatus::Waiting) {
        return ("worker lost".to_string(), RED, "!");
    }
    let (icon, style) = ui::job_style(state.status);
    (state.status.label().to_string(), style, icon)
}

fn counts(tasks: &[Task]) -> (usize, usize) {
    let count = |status| tasks.iter().filter(|t| t.status == status).count();
    (count(Status::Done), count(Status::Blocked))
}

pub fn status(dir: &JobDir, home: &Home) -> Result<()> {
    let job = dir.load_job()?;
    let state = dir.load_state()?;
    let tasks = dir.queue().tasks()?;
    let running = dir.is_running();
    let width = ui::width();
    let (label, style, icon) = shown_status(&state, running);
    let mut label = label.to_uppercase();
    if running && dir.pause_file().exists() {
        label.push_str(" (pause requested)");
    }

    say!();
    say!(
        "{} {}  {}",
        paint(style, icon),
        paint(BOLD, ui::clip(&job.title, width - 24)),
        paint(style.bold(), label)
    );
    let login = match job.perforce {
        Delivery::Off => None,
        _ => perforce_login(home, &job),
    };
    login_warning(login.as_ref().and_then(Login::warning));
    let field = |name: &str, value: String| say!("  {} {value}", paint(DIM, format!("{name:<9}")));
    field("job", job.id.clone());
    field("project", job.project().display().to_string());
    field("data", dir.root().display().to_string());
    field("temp", job.temp.display().to_string());
    // A system that cannot be asked says nothing here; `autostart --status` says why.
    match crate::cli::autostart::startup(&job.id) {
        Ok(Startup::On { .. }) => field("startup", "starts again at logon if running".to_string()),
        Ok(Startup::Disabled { .. }) => field(
            "startup",
            paint(YELLOW, "disabled: see `autopilot autostart --status`"),
        ),
        Ok(Startup::Off) => field("startup", paint(DIM, "off (`autopilot autostart`)")),
        Err(_) => {}
    }
    let delivery = match job.perforce {
        Delivery::Off => None,
        Delivery::Changelist => Some("changelists stay pending"),
        Delivery::Submit => Some("autopilot submits each verified task"),
    };
    if let Some(delivery) = delivery {
        let left = match login {
            Some(Login::Left(seconds)) => format!(" · login valid for {}", login::span(seconds)),
            _ => String::new(),
        };
        field("perforce", format!("{delivery}{left}"));
    }
    if let Some(tree) = &job.worktree {
        field("branch", tree.branch.clone());
        if tree.root.exists() {
            field("worktree", tree.root.display().to_string());
        }
    }
    let (done, blocked) = counts(&tasks);
    let active = state
        .running
        .iter()
        .filter(|r| running && !r.task.is_empty())
        .count();
    field(
        "progress",
        format!(
            "{}  {done}/{} done · {active} running · {blocked} blocked",
            ui::progress_bar(done, blocked, tasks.len(), 24),
            tasks.len()
        ),
    );
    // The worker saves its run time when something happens, so the time since then is added.
    let since = chrono::NaiveDateTime::parse_from_str(&state.updated, "%Y-%m-%d %H:%M:%S")
        .ok()
        .filter(|_| running)
        .map_or(0, |then| {
            (Local::now().naive_local() - then).num_seconds().max(0) as u64
        });
    field(
        "sessions",
        format!(
            "{} · run time {}",
            state.sessions,
            ui::duration(state.run_seconds + since)
        ),
    );
    if running && state.status == JobStatus::Waiting {
        field("waiting", paint(YELLOW, &state.current));
    }

    if running && !state.running.is_empty() {
        say!("\n  {}", paint(HEADING, "NOW"));
        for session in &state.running {
            let who = match &session.model {
                Some(model) => format!("{}/{model}", session.agent),
                None => session.agent.clone(),
            };
            let lane = if session.lane.is_empty() {
                String::new()
            } else {
                format!(" · lane {}", session.lane)
            };
            let elapsed = (Local::now().timestamp() - session.started).max(0) as u64;
            say!(
                "  {} {}  {}",
                paint(BLUE, "▶"),
                paint(BOLD, ui::clip(&session.label, width / 2)),
                paint(DIM, format!("{who}{lane} · {}", ui::duration(elapsed)))
            );
            let note = std::fs::read_to_string(session_file(dir, session.number, "status.md"))
                .unwrap_or_default();
            if let Some(line) = note.lines().next() {
                say!("      {}", paint(CYAN, ui::clip(&clean(line), width - 6)));
            }
            let (lines, _) = live_tail(&live_file(dir, session.number), LIVE_LINES);
            for line in lines {
                say!(
                    "      {}",
                    ui::transcript_line(&ui::clip(&clean(&line), width - 6))
                );
            }
        }
    }

    task_sections(&tasks, width, Sections::default());
    if !state.lanes.is_empty() {
        say!("\n  {}", paint(HEADING, "LANE WORKTREES"));
        for (lane, known) in &state.lanes {
            let note = match &known.conflict_task {
                Some(task) => paint(YELLOW, format!(" merge conflict, see {task}")),
                None => String::new(),
            };
            say!(
                "  {} {}{note}",
                paint(MAGENTA, ui::column(lane, 8)),
                paint(DIM, known.root.display())
            );
        }
    }
    limit_lines(home)?;
    if !running && !state.summary.is_empty() {
        say!("\n  {}", paint(HEADING, "SUMMARY"));
        for line in state.summary.lines().take(SUMMARY_LINES) {
            for part in wrap(line, width - 4) {
                say!("  {}", clean(&part));
            }
        }
    }
    say!();
    let hint = if running {
        "autopilot watch · autopilot logs -f · autopilot pause · autopilot stop"
    } else if state.status == JobStatus::Completed {
        "autopilot watch --task <id> · autopilot task order \"...\""
    } else {
        "autopilot resume · autopilot logs"
    };
    say!("  {}", paint(DIM, hint));
    Ok(())
}

/// The sections of the task list, and how many tasks each shows in the overview.
const OPEN_SHOWN: usize = 10;
const BLOCKED_SHOWN: usize = 5;
const DONE_SHOWN: usize = 5;

/// The sections that the user asked to see in full. None of them: the overview of all.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sections {
    pub open: bool,
    pub blocked: bool,
    pub done: bool,
}

impl Sections {
    pub fn any(self) -> bool {
        self.open || self.blocked || self.done
    }
}

/// The tasks by what they mean for the user, each group in its own order: open ones as they run,
/// finished ones with the newest first.
fn grouped(tasks: &[Task]) -> [Vec<&Task>; 4] {
    let of = |wanted: &[Status]| -> Vec<&Task> {
        tasks
            .iter()
            .filter(|task| wanted.contains(&task.status))
            .collect()
    };
    let checking = of(&[Status::Reported, Status::Delivering]);
    let mut open = of(&[Status::Open, Status::Active]);
    open.sort_by_key(|task| (task.status != Status::Active, !task.priority));
    let blocked = of(&[Status::Blocked]);
    let mut done = of(&[Status::Done]);
    done.reverse();
    done.sort_by(|a, b| b.updated.cmp(&a.updated));
    [checking, open, blocked, done]
}

fn task_sections(tasks: &[Task], width: usize, asked: Sections) {
    let [checking, open, blocked, done] = grouped(tasks);
    let widest = tasks.iter().map(|t| t.id.chars().count()).max();
    let layout = Layout {
        id_width: widest.unwrap_or(0).max(4),
        width,
        lanes: tasks.iter().any(|t| !t.lane.is_empty()),
    };
    let overview = !asked.any();
    if overview {
        layout.section("BEING CHECKED AND DELIVERED", &checking, usize::MAX, "");
    }
    for (title, group, wanted, shown, flag) in [
        (
            "OPEN, in the order they run",
            &open,
            asked.open,
            OPEN_SHOWN,
            "--open",
        ),
        (
            "BLOCKED",
            &blocked,
            asked.blocked,
            BLOCKED_SHOWN,
            "--blocked",
        ),
        (
            "DONE, newest first",
            &done,
            asked.done,
            DONE_SHOWN,
            "--done",
        ),
    ] {
        if overview {
            layout.section(title, group, shown, flag);
        } else if wanted {
            if group.is_empty() {
                say!("\n  {}", paint(HEADING, format!("{title} (0)")));
            }
            layout.section(title, group, usize::MAX, flag);
        }
    }
}

struct Layout {
    id_width: usize,
    width: usize,
    lanes: bool,
}

impl Layout {
    /// A heading with the count, up to `shown` tasks, and where the rest can be seen. A section without
    /// tasks is left out.
    fn section(&self, title: &str, tasks: &[&Task], shown: usize, flag: &str) {
        if tasks.is_empty() {
            return;
        }
        let heading = format!("{title} ({})", tasks.len());
        say!("\n  {}", paint(HEADING, heading));
        let listed = &tasks[..tasks.len().min(shown)];
        // A section whose tasks name no agent gives that space to the titles.
        let who_width = listed
            .iter()
            .map(|task| agent_of(task))
            .filter(|who| who != "-")
            .map(|who| who.chars().count().min(AGENT_WIDTH))
            .max()
            .unwrap_or(0);
        for task in listed {
            self.line(task, who_width);
        }
        if tasks.len() > shown {
            let more = format!("… {} more: autopilot status {flag}", tasks.len() - shown);
            say!("    {}", paint(DIM, more));
        }
    }

    fn line(&self, task: &Task, who_width: usize) {
        let (icon, style) = ui::task_style(task.status);
        let who = match who_width {
            0 => String::new(),
            width => ui::column(&agent_of(task), width) + "  ",
        };
        let lane = match task.lane.as_str() {
            _ if !self.lanes => String::new(),
            "" => ui::column("main", 8) + "  ",
            lane => ui::column(lane, 8) + "  ",
        };
        let mut extra = Vec::new();
        if let Some(number) = task.changelist {
            extra.push(format!("CL {number}"));
        }
        if task.seconds > 0 {
            extra.push(ui::duration(task.seconds));
        }
        if task.attempts > 0 {
            extra.push(format!("{} failed", task.attempts));
        }
        if task.status == Status::Delivering {
            extra.push("waits to be delivered".to_string());
        }
        if task.status == Status::Open && !task.depends_on.is_empty() {
            extra.push(format!("after {}", task.depends_on.join(",")));
        }
        let linked: Vec<&str> = task
            .after
            .iter()
            .filter(|link| link.met.is_none())
            .map(|link| link.name.as_str())
            .collect();
        if !linked.is_empty() && matches!(task.status, Status::Open | Status::Active) {
            extra.push(format!("waits for {}", linked.join(",")));
        }
        // A title that starts with the id does not say it twice.
        let title = task
            .title
            .strip_prefix(&task.id)
            .filter(|rest| rest.starts_with([' ', ':']))
            .map_or(task.title.as_str(), |rest| {
                rest.trim_start_matches([' ', ':'])
            });
        let title_width = self
            .width
            .saturating_sub(self.id_width + who_width + 28)
            .clamp(24, 90);
        say!(
            "  {} {} {}  {}{}{}",
            paint(style, icon),
            paint(BOLD, ui::column(&task.id, self.id_width)),
            ui::column(title, title_width),
            paint(CYAN, who),
            paint(MAGENTA, lane),
            paint(DIM, extra.join(" · "))
        );
        if task.status == Status::Blocked {
            let reason = ui::clip(&task.result, self.width.saturating_sub(9));
            say!("         {}", paint(RED, reason));
        }
    }
}

const AGENT_WIDTH: usize = 16;

/// Who ran a task, or who is to run it. `-`: the job's own agent.
fn agent_of(task: &Task) -> String {
    if !task.ran_by.is_empty() {
        return task.ran_by.clone();
    }
    match (&task.agent, &task.model) {
        (Some(agent), Some(model)) => format!("{agent}/{model}"),
        (Some(agent), None) => agent.clone(),
        (None, Some(model)) => format!("(job)/{model}"),
        (None, None) => "-".to_string(),
    }
}

/// Only the sections that were asked for, each in full.
pub fn sections(dir: &JobDir, asked: Sections) -> Result<()> {
    task_sections(&dir.queue().tasks()?, ui::width(), asked);
    say!();
    Ok(())
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split_whitespace() {
        let last = lines.last_mut().expect("never empty");
        if !last.is_empty() && last.chars().count() + word.chars().count() + 1 > width {
            lines.push(word.to_string());
        } else {
            if !last.is_empty() {
                last.push(' ');
            }
            last.push_str(word);
        }
    }
    lines
}

fn limit_lines(home: &Home) -> Result<()> {
    let limits = SharedLimits::new(home).active()?;
    if limits.is_empty() {
        return Ok(());
    }
    say!("\n  {}", paint(HEADING, "AGENT LIMITS"));
    for (agent, limit) in limits {
        say!(
            "  {} {} until {}  {}",
            paint(YELLOW, "!"),
            paint(BOLD, ui::column(&agent, 8)),
            limit.until.format("%d %b %H:%M"),
            paint(DIM, ui::clip(&limit.reason, ui::width().saturating_sub(40)))
        );
    }
    Ok(())
}

pub fn limits(home: &Home) -> Result<()> {
    if SharedLimits::new(home).active()?.is_empty() {
        say!("{}", ui::ok("No agent is at a usage limit."));
    }
    limit_lines(home)
}

fn perforce_login(home: &Home, job: &Job) -> Option<Login> {
    // Not the job's temp folder: a look at the status must not bring back one that was cleaned up.
    login::check(&job.workdir, &home.root().join("p4-query"))
}

fn login_warning(warning: Option<String>) {
    if let Some(warning) = warning {
        say!("  {}", paint(RED.bold(), format!("! {warning}")));
    }
}

/// The login warnings of all Perforce projects, each said once.
fn login_warnings(home: &Home, jobs: &[(JobDir, Job)]) {
    let mut asked = Vec::new();
    let mut said = Vec::new();
    for (_, job) in jobs {
        if job.perforce == Delivery::Off || asked.contains(&&job.workdir) {
            continue;
        }
        asked.push(&job.workdir);
        if let Some(warning) = perforce_login(home, job).and_then(|login| login.warning())
            && !said.contains(&warning)
        {
            said.push(warning.clone());
            login_warning(Some(warning));
        }
    }
}

pub fn list(home: &Home) -> Result<()> {
    let jobs = home.list_jobs()?;
    if jobs.is_empty() {
        say!("No jobs. In an agent chat, run /autopilot <what you want done>.");
        return Ok(());
    }
    let width = ui::width();
    let id_width = jobs
        .iter()
        .map(|(_, job)| job.id.chars().count())
        .max()
        .unwrap_or(10)
        .min(40);
    say!(
        "{}",
        paint(
            HEADING,
            format!(
                "  {}  {}  {}  PROJECT",
                ui::column("JOB", id_width),
                ui::column("STATUS", 11),
                ui::column("TASKS", 7)
            )
        )
    );
    for (dir, job) in &jobs {
        let (state, tasks) = match read_job(dir) {
            Ok(read) => read,
            Err(error) => {
                say!("{}", ui::warn(format!("{}: {error:#}", job.id)));
                continue;
            }
        };
        let (label, style, icon) = shown_status(&state, dir.is_running());
        let (done, _) = counts(&tasks);
        say!(
            "{} {}  {}  {}  {}",
            paint(style, icon),
            paint(BOLD, ui::column(&job.id, id_width)),
            paint(style, ui::column(&label, 11)),
            ui::column(&format!("{done}/{}", tasks.len()), 7),
            paint(
                DIM,
                ui::clip(
                    &job.project().display().to_string(),
                    width.saturating_sub(id_width + 26)
                )
            )
        );
    }
    login_warnings(home, &jobs);
    limit_lines(home)
}

fn read_job(dir: &JobDir) -> Result<(JobState, Vec<Task>)> {
    Ok((dir.load_state()?, dir.queue().tasks()?))
}

pub fn json(dir: &JobDir, job: &Job) -> Result<()> {
    let value = serde_json::json!({
        "job": job,
        "state": dir.load_state()?,
        "tasks": dir.queue().tasks()?,
        "running": dir.is_running(),
        "folder": dir.root(),
    });
    say!("{}", serde_json::to_string_pretty(&value)?);
    Ok(())
}

/// The progress line and the tasks that run, nothing else.
pub fn compact(dir: &JobDir, json: bool) -> Result<()> {
    let state = dir.load_state()?;
    let tasks = dir.queue().tasks()?;
    let running = dir.is_running();
    let (done, blocked) = counts(&tasks);
    let count = |status| tasks.iter().filter(|t| t.status == status).count();
    let active: Vec<&Task> = tasks
        .iter()
        .filter(|t| {
            matches!(
                t.status,
                Status::Active | Status::Reported | Status::Delivering
            )
        })
        .collect();
    let open = count(Status::Open);
    let cancelled = count(Status::Cancelled);
    if json {
        let value = serde_json::json!({
            "job": dir.id,
            "worker_running": running,
            "state": state.status.label(),
            "total": tasks.len(),
            "done": done,
            "blocked": blocked,
            "cancelled": cancelled,
            "open": open,
            "running": active.iter().map(|t| serde_json::json!({"id": t.id, "title": t.title, "status": format!("{:?}", t.status).to_lowercase()})).collect::<Vec<_>>(),
        });
        say!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    let worker = if running {
        "running"
    } else {
        state.status.label()
    };
    say!(
        "{}: {done}/{} done · {} running · {open} open · {blocked} blocked{} · worker {worker}",
        dir.id,
        tasks.len(),
        active.len(),
        if cancelled > 0 {
            format!(" · {cancelled} cancelled")
        } else {
            String::new()
        }
    );
    for t in active {
        say!("  {} {}", t.id, ui::clip(&t.title, 80));
    }
    Ok(())
}

/// Clears the screen and moves to its top. In a pipe nothing is cleared, so that a file gets whole frames.
/// The code is written past `anstream`, which drops every code but colors where it cannot tell that the
/// terminal understands it.
pub(super) fn clear_screen() {
    use std::io::IsTerminal;
    let mut out = std::io::stdout();
    if !out.is_terminal() || !enable_terminal_codes() {
        return;
    }
    let _ = out.write_all(b"\x1b[2J\x1b[3J\x1b[H");
    let _ = out.flush();
}

/// Windows consoles must be asked to understand the codes. Other systems always do.
fn enable_terminal_codes() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE,
            SetConsoleMode,
        };
        // SAFETY: plain calls on this process's own output handle.
        unsafe {
            let handle = GetStdHandle(STD_OUTPUT_HANDLE);
            let mut mode = 0;
            GetConsoleMode(handle, &mut mode) != 0
                && (mode & ENABLE_VIRTUAL_TERMINAL_PROCESSING != 0
                    || SetConsoleMode(handle, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0)
        }
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Shows the status again and again until the worker ends.
pub fn watch_status(dir: &JobDir, home: &Home, seconds: u64) -> Result<()> {
    loop {
        let running = dir.is_running();
        clear_screen();
        status(dir, home)?;
        if !running {
            return Ok(());
        }
        say!(
            "  {}",
            paint(
                DIM,
                format!("refreshes every {seconds} s · Ctrl+C to leave")
            )
        );
        thread::sleep(Duration::from_secs(seconds.max(1)));
    }
}

/// Reads what was added to a file, whole lines only.
struct Follower {
    position: u64,
    /// The file that it follows, for `watch`.
    path: PathBuf,
    /// For standard error files: the last line was `codex` or `exec`.
    after_marker: bool,
}

impl Follower {
    fn read(&mut self, path: &Path) -> Vec<String> {
        let Ok(mut file) = File::open(path) else {
            return Vec::new();
        };
        let length = file.metadata().map(|m| m.len()).unwrap_or(0);
        // The file started over.
        if length < self.position {
            self.position = 0;
        }
        let mut bytes = Vec::new();
        if file.seek(SeekFrom::Start(self.position)).is_err()
            || file.read_to_end(&mut bytes).is_err()
        {
            return Vec::new();
        }
        // A line that is still being written waits for the next read.
        let Some(end) = bytes.iter().rposition(|b| *b == b'\n') else {
            return Vec::new();
        };
        self.position += end as u64 + 1;
        String::from_utf8_lossy(&bytes[..end])
            .lines()
            .map(str::to_string)
            .collect()
    }
}

pub fn logs(dir: &JobDir, lines: usize, follow: bool) -> Result<()> {
    let path = dir.worker_log();
    let (last, length) = tail(&path, lines);
    for line in last {
        say!("{}", ui::log_line(&clean(&line)));
    }
    if !follow {
        return Ok(());
    }
    let mut follower = Follower {
        position: length,
        path: path.clone(),
        after_marker: false,
    };
    loop {
        thread::sleep(FOLLOW_PAUSE);
        for line in follower.read(&path) {
            say!("{}", ui::log_line(&clean(&line)));
        }
        std::io::stdout().flush()?;
    }
}

/// Shows what the agents are doing: the transcripts of the running sessions, or of one task or session.
pub fn watch(
    dir: &JobDir,
    task: Option<&str>,
    session: Option<u32>,
    lines: usize,
    follow: bool,
) -> Result<()> {
    let chosen = match (session, task) {
        (Some(number), _) => Some(number),
        (None, Some(id)) => {
            let task = dir.queue().get(id)?;
            Some(
                Some(task.session)
                    .filter(|n| *n > 0)
                    .with_context(|| format!("no session has worked on task {} yet", task.id))?,
            )
        }
        (None, None) => None,
    };
    let mut followers: HashMap<u32, Follower> = HashMap::new();
    let mut announced = false;
    loop {
        let state = dir.load_state()?;
        let running = dir.is_running();
        let targets: Vec<(u32, String)> = match chosen {
            Some(number) => vec![(number, String::new())],
            None if running => state
                .running
                .iter()
                .map(|r| (r.number, r.task.clone()))
                .collect(),
            // Nothing runs: the last session tells what happened.
            None => vec![(state.sessions, String::new())],
        };
        let several = targets.len() > 1;
        for (number, task) in &targets {
            // The file is chosen when the session is first seen, and kept.
            let path = match followers.get(number) {
                Some(follower) => follower.path.clone(),
                None => live_file(dir, *number),
            };
            if !followers.contains_key(number) {
                let (last, length) = live_tail(&path, lines);
                if length == 0 {
                    continue;
                }
                let label = state
                    .running
                    .iter()
                    .find(|r| r.number == *number)
                    .map(|r| format!(": {} ({})", r.label, r.agent))
                    .unwrap_or_default();
                say!(
                    "{}",
                    paint(HEADING, format!("── session {number}{label} ──"))
                );
                for line in last {
                    say!("{}", ui::transcript_line(&clean(&line)));
                }
                followers.insert(
                    *number,
                    Follower {
                        position: length,
                        path: path.clone(),
                        after_marker: false,
                    },
                );
                continue;
            }
            let follower = followers.get_mut(number).expect("inserted above");
            let mut new = follower.read(&path);
            if is_err(&path) {
                new = progress_lines(new, &mut follower.after_marker);
            }
            for line in new {
                let prefix = if several {
                    let name = if task.is_empty() { "review" } else { task };
                    paint(MAGENTA, format!("[{name}] "))
                } else {
                    String::new()
                };
                say!("{prefix}{}", ui::transcript_line(&clean(&line)));
            }
        }
        std::io::stdout().flush()?;
        let over = !running || chosen.is_some_and(|n| !state.running.iter().any(|r| r.number == n));
        if !follow || over {
            if followers.is_empty() {
                say!("No transcript yet.");
            }
            return Ok(());
        }
        if targets.is_empty() && !announced {
            say!("{}", paint(DIM, "No session runs right now. Waiting…"));
        }
        announced = targets.is_empty();
        thread::sleep(FOLLOW_PAUSE);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_line_keeps_its_start_and_its_end() {
        let line = format!("start {} end", "x ".repeat(100));
        let shown = elide(&line, 40);
        assert_eq!(shown.chars().count(), 40);
        assert!(shown.starts_with("start") && shown.ends_with("end"));
        assert_eq!(elide("short one", 40), "short one");
    }

    #[test]
    fn a_shell_command_loses_its_wrapper_and_doubled_backslashes() {
        let line =
            r#""C:\\Users\\k\\pwsh.exe" -Command 'Get-Content -LiteralPath C:\\a\\b.md -Raw'"#;
        assert_eq!(
            plain_command(line),
            r"pwsh: Get-Content -LiteralPath C:\a\b.md -Raw"
        );
        assert_eq!(plain_command("rg foo src"), "rg foo src");
    }

    #[test]
    fn codex_progress_keeps_what_it_says_runs_and_ends_but_not_the_output() {
        let text = "user\nRead the file x\ncodex\nI'll read the file.\nexec\nGet-Content x\n succeeded in 48ms:\n# header\nmore output\n\ncodex\nDone.\n";
        let lines = text.lines().map(str::to_string).collect();
        let kept = progress_lines(lines, &mut false);
        assert_eq!(
            kept,
            [
                "I'll read the file.",
                "Get-Content x",
                "  succeeded in 48ms:",
                "Done."
            ]
        );
    }
}
