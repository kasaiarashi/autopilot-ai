//! The command line.

mod create;

use crate::agents;
use crate::integrate::{self, Outcome};
use crate::notify::{Level, Note, Notifier};
use crate::store::{
    self, Config, Home, Job, JobDir, JobStatus, Kind, NewTask, Status, Task, normalized,
};
use crate::worker::{self, detach};
use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::process::Command as Program;
use std::thread;
use std::time::{Duration, Instant};

const START_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);
const STATUS_TASKS: usize = 5;

#[derive(Parser)]
#[command(
    name = "autopilot",
    version,
    about = "Runs AI coding agents unattended until a task is complete"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check the installed agents, the skill files and the settings
    Doctor,
    /// Show or change settings
    #[command(subcommand)]
    Config(ConfigCommand),
    /// Install the /autopilot skill into your agent CLIs
    Integrate(IntegrateArgs),
    /// Print an example plan file for `job create`
    Schema,
    /// Create and inspect jobs
    #[command(subcommand)]
    Job(JobCommand),
    /// Start the worker of a job in the background
    Start(JobArg),
    /// Run the worker of a job in this terminal
    Run(JobArg),
    /// End the worker and its current session now
    Stop(JobArg),
    /// End the worker after its current session
    Pause(JobArg),
    /// Cancel a pause, or start a stopped job again
    Resume(JobArg),
    /// Show how far a job is
    Status(StatusArgs),
    /// Show the worker log
    Logs(LogArgs),
    /// Read and change the task queue
    #[command(subcommand)]
    Task(TaskCommand),
    /// Check Teams and Slack notes
    #[command(subcommand)]
    Notify(NotifyCommand),
}

#[derive(Args)]
struct JobArg {
    /// The job id. Default: the newest job of the current folder
    #[arg(env = "AUTOPILOT_JOB")]
    job: Option<String>,
}

#[derive(Args)]
struct StatusArgs {
    #[command(flatten)]
    job: JobArg,
    /// List every job
    #[arg(long)]
    all: bool,
    /// Print JSON
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct LogArgs {
    #[command(flatten)]
    job: JobArg,
    /// Number of lines
    #[arg(short = 'n', long, default_value_t = 40)]
    lines: usize,
    /// Keep printing new lines
    #[arg(short, long)]
    follow: bool,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Show the settings (webhook URLs are hidden)
    Show,
    /// Change a setting: teams-webhook, slack-webhook, default-agent or heartbeat-minutes
    Set {
        key: String,
        /// The value, or `-` to read it from standard input (keeps a URL out of the shell history)
        value: String,
    },
    /// Remove a setting
    Unset { key: String },
}

#[derive(Args)]
struct IntegrateArgs {
    /// Agent names. Without names, every installed agent
    agents: Vec<String>,
    /// Every installed agent (the default when no name is given)
    #[arg(long, conflicts_with = "agents")]
    detected: bool,
    /// Remove the skill
    #[arg(long)]
    uninstall: bool,
    /// Replace a skill file that autopilot did not write
    #[arg(long)]
    force: bool,
}

#[derive(Subcommand)]
enum JobCommand {
    /// Create a job from a plan file
    Create(create::CreateArgs),
    /// List the jobs
    List,
    /// Print a job and its tasks as JSON
    Show(JobArg),
    /// Used by a review session: the goal is met
    Complete {
        #[arg(long)]
        summary: String,
        #[arg(long, env = "AUTOPILOT_JOB")]
        job: Option<String>,
    },
}

#[derive(Subcommand)]
enum TaskCommand {
    /// List the tasks
    List(TaskJob),
    /// Add a task at the end of the queue
    Add(AddArgs),
    /// Add an order that runs before the other open tasks
    Order {
        /// What you want done
        text: String,
        #[command(flatten)]
        job: TaskJob,
    },
    /// Report a task as done
    Done {
        id: String,
        #[arg(long)]
        result: String,
        #[command(flatten)]
        job: TaskJob,
    },
    /// Report that only the user can move a task on
    Block {
        id: String,
        #[arg(long)]
        reason: String,
        #[command(flatten)]
        job: TaskJob,
    },
    /// Open a blocked or done task again
    Reopen {
        id: String,
        /// What changed, for the next session
        #[arg(long, default_value = "")]
        note: String,
        #[command(flatten)]
        job: TaskJob,
    },
}

#[derive(Args)]
struct TaskJob {
    /// The job id. Default: the newest job of the current folder
    #[arg(long, env = "AUTOPILOT_JOB")]
    job: Option<String>,
}

#[derive(Args)]
struct AddArgs {
    #[arg(long)]
    title: String,
    #[arg(long, default_value = "")]
    details: String,
    #[arg(long, default_value = "")]
    acceptance: String,
    /// A shell command that must succeed before the task counts as done
    #[arg(long)]
    verify: Option<String>,
    /// Add a planning task
    #[arg(long, conflicts_with = "command")]
    plan: bool,
    /// Add a task that only runs this shell command
    #[arg(long)]
    command: Option<String>,
    #[command(flatten)]
    job: TaskJob,
}

#[derive(Subcommand)]
enum NotifyCommand {
    /// Send a test note to every configured channel
    Test,
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let home = Home::resolve()?;
    match cli.command {
        Command::Doctor => doctor(&home),
        Command::Config(command) => config(&home, command),
        Command::Integrate(args) => integrate_command(&home, args),
        Command::Schema => {
            println!("{}", create::EXAMPLE.trim_end());
            Ok(())
        }
        Command::Job(command) => job(&home, command),
        Command::Start(args) => start(&home, &resolve_job(&home, args.job)?),
        Command::Run(args) => run_foreground(&home, &resolve_job(&home, args.job)?),
        Command::Stop(args) => stop(&resolve_job(&home, args.job)?),
        Command::Pause(args) => pause(&resolve_job(&home, args.job)?),
        Command::Resume(args) => resume(&home, &resolve_job(&home, args.job)?),
        Command::Status(args) => status(&home, args),
        Command::Logs(args) => logs(&resolve_job(&home, args.job.job)?, args.lines, args.follow),
        Command::Task(command) => task(&home, command),
        Command::Notify(NotifyCommand::Test) => notify_test(&home),
    }
}

/// The named job, else the newest job whose folder holds the current folder.
fn resolve_job(home: &Home, id: Option<String>) -> Result<JobDir> {
    if let Some(id) = id.filter(|id| !id.is_empty()) {
        return home.open_job(&id);
    }
    let here = normalized(&std::env::current_dir()?);
    home.list_jobs()?
        .into_iter()
        .rev()
        .find(|(_, job)| {
            let folder = normalized(&job.workdir);
            here == folder || here.starts_with(&format!("{folder}/"))
        })
        .map(|(dir, _)| dir)
        .context("no job for this folder (see `autopilot job list`, or name the job id)")
}

fn refuse_inside_session(action: &str) -> Result<()> {
    if std::env::var_os("AUTOPILOT_SESSION").is_some() {
        bail!("a worker session cannot {action}");
    }
    Ok(())
}

fn start(home: &Home, dir: &JobDir) -> Result<()> {
    refuse_inside_session("start a worker")?;
    let job = dir.load_job()?;
    if dir.is_running() {
        println!("The worker of job {} already runs.", job.id);
        return Ok(());
    }
    check_ready(home, dir, &job)?;
    let before = dir.load_state()?;
    // A stale request must not end the new worker at once.
    for file in [dir.stop_file(), dir.pause_file(), dir.pid_file()] {
        let _ = std::fs::remove_file(file);
    }
    let executable = std::env::current_exe()?;
    // The environment carries AUTOPILOT_HOME on Unix and Windows alike.
    detach::start(&executable, &["run", &job.id], &job.workdir)?;
    let began = Instant::now();
    loop {
        let state = dir.load_state()?;
        // A short job can end before the first look.
        if (dir.is_running() && dir.pid_file().exists()) || state.sessions > before.sessions {
            break;
        }
        if state.updated != before.updated && state.status != JobStatus::Running {
            println!(
                "The worker ended: {} — {}",
                state.status.label(),
                state.summary
            );
            return Ok(());
        }
        if began.elapsed() > START_TIMEOUT {
            bail!(
                "the worker did not start within {} s (see {})",
                START_TIMEOUT.as_secs(),
                dir.worker_log().display()
            );
        }
        thread::sleep(Duration::from_millis(100));
    }
    println!("Started the worker of job {} in the background.", job.id);
    println!("Log: {}", dir.worker_log().display());
    Ok(())
}

// Problems that would end a background worker at once are reported to the caller instead.
fn check_ready(home: &Home, dir: &JobDir, job: &Job) -> Result<()> {
    let config = Config::load(home)?;
    if !job.workdir.is_dir() {
        bail!(
            "the working directory {} does not exist",
            job.workdir.display()
        );
    }
    let mut installed = false;
    let mut missing = Vec::new();
    for name in worker::agents_of(job, &config) {
        match agents::find(&config, &name)?.program() {
            Some(_) => installed = true,
            None => missing.push(name),
        }
    }
    if !installed {
        bail!(
            "agent not found on PATH: {} (run `autopilot doctor`)",
            missing.join(", ")
        );
    }
    if store::try_lock(&home.directory_lock(&job.workdir))?.is_none() {
        bail!(
            "another worker already runs in {} (see `autopilot status --all`)",
            job.workdir.display()
        );
    }
    if dir.load_state()?.status == JobStatus::Completed
        && !dir
            .queue()
            .tasks()?
            .iter()
            .any(|t| matches!(t.status, Status::Open | Status::Active))
    {
        bail!(
            "job {} is complete (add a task to give it more work)",
            job.id
        );
    }
    Ok(())
}

fn run_foreground(home: &Home, dir: &JobDir) -> Result<()> {
    refuse_inside_session("run a worker")?;
    // A background worker has no console: a crash must reach the log.
    let log = dir.worker_log();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log)
        {
            let _ = writeln!(file, "{} worker crashed: {info}", store::now());
        }
        previous(info);
    }));
    let result = worker::run(home, dir);
    if let Err(error) = &result
        && let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(dir.worker_log())
    {
        let _ = writeln!(file, "{} {error:#}", store::now());
    }
    match result? {
        JobStatus::Failed | JobStatus::NeedsInput => std::process::exit(2),
        _ => Ok(()),
    }
}

fn stop(dir: &JobDir) -> Result<()> {
    refuse_inside_session("stop a worker")?;
    if !dir.is_running() {
        println!("No worker runs for job {}.", dir.id);
        return Ok(());
    }
    store::write_atomic(&dir.stop_file(), "stop\n")?;
    let began = Instant::now();
    while dir.is_running() {
        if began.elapsed() > STOP_TIMEOUT {
            println!("Stop requested. The worker is still ending; check `autopilot status`.");
            return Ok(());
        }
        thread::sleep(Duration::from_millis(200));
    }
    println!("Stopped the worker of job {}.", dir.id);
    Ok(())
}

fn pause(dir: &JobDir) -> Result<()> {
    refuse_inside_session("pause a worker")?;
    if !dir.is_running() {
        println!("No worker runs for job {}.", dir.id);
        return Ok(());
    }
    store::write_atomic(&dir.pause_file(), "pause\n")?;
    println!("The worker pauses after its current session.");
    Ok(())
}

fn resume(home: &Home, dir: &JobDir) -> Result<()> {
    refuse_inside_session("resume a worker")?;
    if dir.is_running() {
        if dir.pause_file().exists() {
            std::fs::remove_file(dir.pause_file())?;
            println!("Cancelled the pause.");
        } else {
            println!("The worker already runs.");
        }
        return Ok(());
    }
    start(home, dir)
}

fn status(home: &Home, args: StatusArgs) -> Result<()> {
    if args.all {
        return list_jobs(home);
    }
    let dir = resolve_job(home, args.job.job)?;
    let job = dir.load_job()?;
    let state = dir.load_state()?;
    let tasks = dir.queue().tasks()?;
    let running = dir.is_running();
    if args.json {
        let value = serde_json::json!({
            "job": job, "state": state, "tasks": tasks, "running": running,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    println!("Job {} — {}", job.id, job.title);
    println!("Folder: {}", job.workdir.display());
    let mut label = state.status.label().to_string();
    // A worker that was killed or lost to a restart cannot record its end.
    if !running && matches!(state.status, JobStatus::Running | JobStatus::Waiting) {
        label = "not running (the worker ended unexpectedly; `autopilot resume` continues)".into();
    }
    if running && dir.pause_file().exists() {
        label.push_str(", pause requested");
    }
    println!("Status: {label}");
    if running && !state.current.is_empty() {
        println!("Current: {}", state.current);
        if let Ok(text) = std::fs::read_to_string(dir.status_file()) {
            println!("{}", text.lines().next().unwrap_or_default());
        }
    }
    if !running && !state.summary.is_empty() {
        println!("Summary: {}", state.summary);
    }
    let count = |status| tasks.iter().filter(|t| t.status == status).count();
    println!(
        "Tasks: {} done, {} active, {} open, {} blocked. Sessions: {}.",
        count(Status::Done),
        count(Status::Active),
        count(Status::Open),
        count(Status::Blocked),
        state.sessions
    );
    let done: Vec<&Task> = tasks.iter().filter(|t| t.status == Status::Done).collect();
    for task in done.iter().skip(done.len().saturating_sub(STATUS_TASKS)) {
        println!("  done     {} {}", task.id, task.title);
    }
    for task in tasks.iter().filter(|t| t.status == Status::Active) {
        println!("  active   {} {}", task.id, task.title);
    }
    for task in tasks
        .iter()
        .filter(|t| t.status == Status::Open)
        .take(STATUS_TASKS)
    {
        println!("  next     {} {}", task.id, task.title);
    }
    for task in tasks.iter().filter(|t| t.status == Status::Blocked) {
        let reason: String = task.result.chars().take(300).collect();
        println!("  BLOCKED  {} {} — {reason}", task.id, task.title);
    }
    println!("Log: {}", dir.worker_log().display());
    Ok(())
}

fn list_jobs(home: &Home) -> Result<()> {
    let jobs = home.list_jobs()?;
    if jobs.is_empty() {
        println!("No jobs.");
    }
    for (dir, job) in jobs {
        let state = dir.load_state()?;
        let running = if dir.is_running() { "*" } else { " " };
        println!(
            "{running} {}  {:<11}  {}  ({})",
            job.id,
            state.status.label(),
            job.title,
            job.workdir.display()
        );
    }
    Ok(())
}

fn logs(dir: &JobDir, lines: usize, follow: bool) -> Result<()> {
    let path = dir.worker_log();
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    for line in &all[all.len().saturating_sub(lines)..] {
        println!("{line}");
    }
    if !follow {
        return Ok(());
    }
    let mut position = text.len() as u64;
    loop {
        thread::sleep(Duration::from_secs(1));
        let Ok(mut file) = std::fs::File::open(&path) else {
            continue;
        };
        file.seek(SeekFrom::Start(position))?;
        let mut added = String::new();
        position += file.read_to_string(&mut added)? as u64;
        print!("{added}");
        std::io::stdout().flush()?;
    }
}

fn job(home: &Home, command: JobCommand) -> Result<()> {
    match command {
        JobCommand::Create(args) => {
            refuse_inside_session("create a job")?;
            let launch = args.start;
            let dir = create::create(home, args)?;
            if launch {
                start(home, &dir)?;
            } else {
                println!("Start it with: autopilot start {}", dir.id);
            }
            Ok(())
        }
        JobCommand::List => list_jobs(home),
        JobCommand::Show(args) => {
            let dir = resolve_job(home, args.job)?;
            let value = serde_json::json!({
                "job": dir.load_job()?,
                "state": dir.load_state()?,
                "tasks": dir.queue().tasks()?,
                "folder": dir.root(),
            });
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(())
        }
        JobCommand::Complete { summary, job } => {
            let dir = resolve_job(home, job)?;
            if summary.trim().is_empty() {
                bail!("a summary is needed");
            }
            store::write_atomic(&dir.completion_file(), &summary)?;
            println!("Recorded. The worker checks the job when this session ends.");
            Ok(())
        }
    }
}

fn task(home: &Home, command: TaskCommand) -> Result<()> {
    let queue = |job: TaskJob| -> Result<store::Queue> { Ok(resolve_job(home, job.job)?.queue()) };
    match command {
        TaskCommand::List(job) => {
            for task in queue(job)?.tasks()? {
                let status = format!("{:?}", task.status).to_lowercase();
                println!("{:<6} {status:<8} {}", task.id, task.title);
            }
        }
        TaskCommand::Add(args) => {
            let kind = match (&args.command, args.plan) {
                (Some(_), _) => Kind::Command,
                (None, true) => Kind::Plan,
                (None, false) => Kind::Work,
            };
            let task = queue(args.job)?.add(NewTask {
                title: args.title,
                kind,
                details: args.details,
                acceptance: args.acceptance,
                verify: args.verify,
                command: args.command,
                ..Default::default()
            })?;
            println!("Added task {}.", task.id);
        }
        TaskCommand::Order { text, job } => {
            let title: String = text
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(100)
                .collect();
            let task = queue(job)?.add(NewTask {
                title,
                details: text,
                priority: true,
                ..Default::default()
            })?;
            println!("Added order {}. It runs after the current task.", task.id);
        }
        TaskCommand::Done { id, result, job } => {
            queue(job)?.finish(&id, Status::Done, &result)?;
            println!("Task {id} is reported done.");
        }
        TaskCommand::Block { id, reason, job } => {
            queue(job)?.finish(&id, Status::Blocked, &reason)?;
            println!("Task {id} is blocked.");
        }
        TaskCommand::Reopen { id, note, job } => {
            queue(job)?.reopen(&id, &note)?;
            println!("Task {id} is open again.");
        }
    }
    Ok(())
}

fn config(home: &Home, command: ConfigCommand) -> Result<()> {
    let mut config = Config::load(home)?;
    match command {
        ConfigCommand::Show => {
            for url in [
                &mut config.notify.teams_webhook,
                &mut config.notify.slack_webhook,
            ] {
                if url.is_some() {
                    *url = Some("(set, hidden)".into());
                }
            }
            println!("# {}", home.config_file().display());
            print!("{}", toml::to_string_pretty(&config)?);
            return Ok(());
        }
        ConfigCommand::Set { key, value } => {
            refuse_inside_session("change the settings")?;
            let value = if value == "-" {
                eprintln!("Paste the value and press Enter:");
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                line.trim().to_string()
            } else {
                value
            };
            if value.is_empty() {
                bail!("the value is empty");
            }
            set_value(&mut config, &key, Some(value))?;
        }
        ConfigCommand::Unset { key } => {
            refuse_inside_session("change the settings")?;
            set_value(&mut config, &key, None)?;
        }
    }
    config.save(home)?;
    println!("Saved {}.", home.config_file().display());
    Ok(())
}

fn set_value(config: &mut Config, key: &str, value: Option<String>) -> Result<()> {
    let webhook = |value: Option<String>| -> Result<Option<String>> {
        // The message does not repeat the value: it is a secret.
        if value.as_deref().is_some_and(|v| !v.starts_with("https://")) {
            bail!("a webhook URL starts with https://");
        }
        Ok(value)
    };
    match key {
        "teams-webhook" => config.notify.teams_webhook = webhook(value)?,
        "slack-webhook" => config.notify.slack_webhook = webhook(value)?,
        "default-agent" => {
            if let Some(name) = &value {
                agents::find(config, name)?;
            }
            config.default_agent = value;
        }
        "heartbeat-minutes" => {
            config.notify.heartbeat_minutes = match value {
                Some(value) => value.parse().context("give a number of minutes")?,
                None => store::NotifyConfig::default().heartbeat_minutes,
            }
        }
        _ => bail!(
            "unknown setting '{key}' (teams-webhook, slack-webhook, default-agent, heartbeat-minutes)"
        ),
    }
    Ok(())
}

fn integrate_command(home: &Home, args: IntegrateArgs) -> Result<()> {
    refuse_inside_session("change your skills")?;
    let config = Config::load(home)?;
    let user_home = store::user_home()?;
    let program = std::env::current_exe()?;
    let named = !args.agents.is_empty();
    let selected: Vec<agents::Agent> = if named {
        args.agents
            .iter()
            .map(|name| agents::find(&config, name))
            .collect::<Result<_>>()?
    } else {
        // Removal covers every agent, also one that was uninstalled since.
        agents::all(&config)?
            .into_values()
            .filter(|a| args.uninstall || a.program().is_some())
            .filter(|a| a.skill_dir.is_some())
            .collect()
    };
    if selected.is_empty() {
        println!("No agent CLI found. Name one, for example: autopilot integrate claude");
    }
    let mut failures = 0;
    for agent in selected {
        let outcome = if args.uninstall {
            integrate::uninstall(&agent, &user_home, args.force)
        } else {
            integrate::install(&agent, &user_home, &program, args.force)
        };
        match outcome {
            Ok(Outcome::Written(path)) => println!(
                "{}: installed {}  (run it with {}; restart open sessions){}",
                agent.name,
                path.display(),
                agent.invoke,
                if agent.tested { "" } else { "  [experimental]" }
            ),
            Ok(Outcome::Removed(path)) => println!("{}: removed {}", agent.name, path.display()),
            Ok(Outcome::NotInstalled) => {
                if named {
                    println!("{}: nothing to remove", agent.name);
                }
            }
            Err(error) => {
                failures += 1;
                eprintln!("{}: {error:#}", agent.name);
            }
        }
    }
    if failures > 0 {
        bail!("{failures} skill(s) could not be changed");
    }
    Ok(())
}

fn doctor(home: &Home) -> Result<()> {
    println!("autopilot {}", env!("CARGO_PKG_VERSION"));
    println!("Home: {}", home.root().display());
    let config = Config::load(home)?;
    let user_home = store::user_home()?;
    println!("\nAgents:");
    for agent in agents::all(&config)?.into_values() {
        let note = if agent.tested { "" } else { " [experimental]" };
        let Some(program) = agent.program() else {
            println!("  - {}: not found{note}", agent.name);
            continue;
        };
        let version = Program::new(&program)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .next()
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "--version failed".into());
        let skill = match integrate::skill_file(&agent, &user_home) {
            Some(path) if path.exists() => "skill installed",
            Some(_) => "skill not installed",
            None => "no skill folder",
        };
        println!(
            "  + {}: {version} ({}), {skill}{note}",
            agent.name,
            program.display()
        );
    }
    let notifier_set = Notifier::from_config(&config).is_configured();
    println!(
        "\nTeams/Slack notes: {}",
        if notifier_set {
            "configured (test with `autopilot notify test`)"
        } else {
            "off (`autopilot config set teams-webhook -` or `slack-webhook -`)"
        }
    );
    Ok(())
}

fn notify_test(home: &Home) -> Result<()> {
    let notifier = Notifier::from_config(&Config::load(home)?);
    if !notifier.is_configured() {
        bail!("no webhook is set (`autopilot config set teams-webhook -` or `slack-webhook -`)");
    }
    let results = notifier.send(&Note {
        level: Level::Info,
        title: "autopilot test note".into(),
        lines: vec!["Notes reach this channel.".into()],
    });
    let mut failed = false;
    for (channel, result) in results {
        match result {
            Ok(()) => println!("{}: accepted", channel.name()),
            Err(error) => {
                failed = true;
                println!("{}: {error}", channel.name());
            }
        }
    }
    if failed {
        bail!("a test note was not accepted");
    }
    Ok(())
}

pub(crate) fn current_directory() -> Result<PathBuf> {
    Ok(std::env::current_dir()?)
}
