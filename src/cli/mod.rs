//! The command line.

pub(crate) mod autostart;
mod board;
mod bot;
mod create;
mod import;
mod link;
mod session;
mod team;
pub mod update;
mod view;

use crate::agents;
use crate::cleanup;
use crate::integrate::{self, Outcome};
use crate::links;
use crate::notify::{Level, Note, Notifier};
use crate::perforce::check;
use crate::perforce::hook::{self, Reply};
use crate::perforce::open::{Answer, State};
use crate::say;
use crate::store::{
    self, Config, Delivery, Home, Job, JobDir, JobStatus, Kind, NewTask, Permissions, Place,
    Project, SharedLimits, Status, Task, is_waiting, lane_name, normalized,
};
use crate::ui::{self, BOLD, CYAN, DIM, HEADING, paint};
use crate::worker::{self, detach};
use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command as Program;
use std::thread;
use std::time::{Duration, Instant};

const START_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

const STYLES: clap::builder::Styles = clap::builder::Styles::styled()
    .header(HEADING)
    .usage(HEADING)
    .literal(BOLD)
    .placeholder(CYAN);

#[derive(Parser)]
#[command(
    name = "autopilot",
    version,
    styles = STYLES,
    about = "Runs AI coding agents unattended until a task is complete"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create the .autopilot folder of a project, with its settings file
    Init,
    /// Trust the safeguards ([policy]) in this project's config. Read them first
    Trust,
    /// Used by the reviewer of a change
    #[command(subcommand)]
    Review(ReviewCommand),
    /// Used by a session of a Perforce job: open its files in the task's changelist
    #[command(subcommand)]
    P4(P4Command),
    /// Replace this program with the latest release
    Update {
        /// Only say whether there is a newer release
        #[arg(long)]
        check: bool,
        /// A release such as v0.2.1. Default: the latest
        #[arg(long)]
        version: Option<String>,
        /// Install it also when it is this version or an older one
        #[arg(long)]
        force: bool,
    },
    /// Check the installed agents, the skill files and the settings
    Doctor,
    /// Give jobs an orchestrator, which plans, checks each finished task and reviews. For all jobs, use
    /// `config set orchestrator`
    Orchestrator {
        /// `agent` or `agent/model` (such as claude/opus), `off`, or `default` for the one of the settings
        value: String,
        /// The job ids. Default: the newest job of the current folder
        jobs: Vec<String>,
    },
    /// Show the version, the author and the repository
    About,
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
    /// End the worker and its current sessions now
    Stop(ControlArgs),
    /// End the worker after its current sessions
    Pause(ControlArgs),
    /// Cancel a pause, or start a stopped job again
    Resume(JobArg),
    /// Start a job's worker again when you log on (Windows, macOS and Linux)
    Autostart {
        #[command(flatten)]
        job: JobArg,
        /// Remove the startup entry
        #[arg(long)]
        remove: bool,
        /// Only say whether the job starts at logon
        #[arg(long, conflicts_with = "remove")]
        status: bool,
        #[command(flatten)]
        session: SessionArgs,
    },
    /// What the startup entry runs
    #[command(hide = true)]
    Logon {
        job: String,
        #[arg(long)]
        home: PathBuf,
        /// Do not wait for the rest of the logon
        #[arg(long)]
        now: bool,
        /// Set on the hidden process that does the waiting
        #[arg(long)]
        waiting: bool,
        /// The Claude Code session to open
        #[arg(long)]
        session: Option<String>,
    },
    /// What the terminal of a startup session runs
    #[command(hide = true)]
    OpenSession {
        key: String,
        #[arg(long)]
        home: PathBuf,
    },
    /// Answers the hook of a startup session, which it reads from standard input
    #[command(hide = true)]
    NoteSession { file: PathBuf },
    /// Run a worker's processes at low CPU and GPU priority, or at normal priority again (Windows)
    Priority {
        /// low or normal
        #[arg(value_parser = ["low", "normal"])]
        level: String,
        #[command(flatten)]
        job: JobArg,
    },
    /// Show how far a job is
    Status(StatusArgs),
    /// Wait until a task is done, blocked or cancelled, and print its result line
    Wait {
        id: String,
        /// Give up after this time, such as 90s, 30m or 2h
        #[arg(long, value_name = "TIME")]
        timeout: Option<String>,
        #[command(flatten)]
        job: TaskJob,
    },
    /// Show the worker log
    Logs(LogArgs),
    /// Show what the agents are doing, as it happens
    Watch(WatchArgs),
    /// Show or clear the usage limits of the agents
    Limits {
        #[command(subcommand)]
        command: Option<LimitCommand>,
    },
    /// Delete old logs, left-over worktrees and old completed jobs
    Clean {
        /// Only say what would be deleted
        #[arg(long)]
        dry_run: bool,
        /// Delete every completed job now, whatever its age
        #[arg(long)]
        finished: bool,
    },
    /// Read and change the task queue
    #[command(subcommand)]
    Task(TaskCommand),
    /// Check Teams and Slack notes
    #[command(subcommand)]
    Notify(NotifyCommand),
    /// The team board: a lead hands out tasks, every developer's autopilot takes its own
    #[command(subcommand)]
    Board(board::BoardCommand),
    /// Linked queues: tasks of one project that wait for another, or ask it for work
    #[command(subcommand)]
    Link(link::LinkCommand),
    /// A team across projects and computers: its board, and a lead that splits goals among it
    #[command(subcommand)]
    Team(team::TeamCommand),
    /// Chat bots for notes: set them up once, and share them or give a project its own
    #[command(subcommand)]
    Bot(bot::BotCommand),
}

#[derive(Args)]
struct JobArg {
    /// The job id. Default: the newest job of the current folder
    #[arg(env = "AUTOPILOT_JOB")]
    job: Option<String>,
}

/// The Claude Code session that opens at logon, with Remote Control on.
#[derive(Args)]
struct SessionArgs {
    /// The session's name. Default: the name it has, else a random one
    #[arg(long = "session", value_name = "NAME", conflicts_with_all = ["remove", "status"])]
    name: Option<String>,
    /// Open no Claude Code session, only start the worker again
    #[arg(long, conflicts_with_all = ["name", "new_session", "auto", "skip_permissions", "open", "remove", "status"])]
    no_session: bool,
    /// Give up the project's session and start another one
    #[arg(long, conflicts_with_all = ["remove", "status"])]
    new_session: bool,
    /// Start the session in Claude Code's auto mode
    #[arg(long, conflicts_with_all = ["remove", "status"])]
    auto: bool,
    /// The session asks for no permission. Whoever controls it can run any command on this computer.
    /// Without this or --auto, the `session-permissions` setting decides
    #[arg(long, conflicts_with_all = ["auto", "remove", "status"])]
    skip_permissions: bool,
    /// Open the session now too
    #[arg(long, conflicts_with_all = ["remove", "status"])]
    open: bool,
}

#[derive(Args)]
struct ControlArgs {
    #[command(flatten)]
    job: JobArg,
    /// Every running worker
    #[arg(long, conflicts_with = "job")]
    all: bool,
}

#[derive(Args)]
struct WatchArgs {
    #[command(flatten)]
    job: JobArg,
    /// The last session of this task
    #[arg(long)]
    task: Option<String>,
    /// This session number
    #[arg(long, conflicts_with = "task")]
    session: Option<u32>,
    /// Lines to show before the new ones
    #[arg(short = 'n', long, default_value_t = 30)]
    lines: usize,
    /// Print what is there and return
    #[arg(long)]
    no_follow: bool,
}

#[derive(Subcommand)]
enum LimitCommand {
    /// Forget a limit, for example after your quota came back early
    Clear {
        /// The agent. Default: all
        agent: Option<String>,
    },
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
    /// Only the open tasks, all of them, in the order they run
    #[arg(long, conflicts_with_all = ["all", "json", "watch"])]
    open: bool,
    /// Only the blocked tasks, all of them, with their reasons
    #[arg(long, conflicts_with_all = ["all", "json", "watch"])]
    blocked: bool,
    /// Only the finished tasks, all of them, the newest first
    #[arg(long, conflicts_with_all = ["all", "json", "watch"])]
    done: bool,
    /// Only the progress line and the tasks that run, no log lines (with --json: as JSON)
    #[arg(long, conflicts_with_all = ["all", "open", "blocked", "done", "watch"])]
    compact: bool,
    /// Refresh every few seconds until the worker ends
    #[arg(short, long, visible_alias = "live", value_name = "SECONDS", num_args = 0..=1, default_missing_value = "3")]
    watch: Option<u64>,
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
    /// Show the settings (webhook URLs and keys are hidden)
    Show,
    /// Change a setting: teams-webhook, slack-webhook, ntfy-url, ntfy-token, default-agent,
    /// orchestrator, auto-decide, fallback-agents, claude-api-key, claude-api-key-command, perforce, session-permissions, temp-dir, state-dir, notify-command, picture-dir, low-priority, worktree-dir, heartbeat-minutes, desktop-notifications, auto-update, keep-sessions, log-days, job-days or max-transcript-mb
    Set {
        key: String,
        /// The value, or `-` to read it from standard input (keeps a URL out of the shell history)
        value: String,
        /// Write the project's .autopilot/config.toml instead of your own
        #[arg(long)]
        project: bool,
    },
    /// Remove a setting
    Unset {
        key: String,
        /// The project's .autopilot/config.toml
        #[arg(long)]
        project: bool,
    },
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
    /// Delete a job and its worktrees. Its branch stays
    Remove {
        id: String,
        /// Also delete worktrees with uncommitted changes
        #[arg(long)]
        force: bool,
    },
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
    /// List the tasks, all or only some
    List(ListArgs),
    /// Print one task in full
    Show(ShowArgs),
    /// Add a task at the end of the queue, or next to another task
    Add(Box<AddArgs>),
    /// Move open tasks to stand right before or behind another task. Several tasks keep the order given
    Move(Box<MoveArgs>),
    /// Add an order that runs before the other open tasks (the newest first), or, without text, list
    /// the open tasks in the order they run
    Order(Box<OrderArgs>),
    /// Take over the queue of another task loop, from its JSON file
    Import(Box<ImportArgs>),
    /// Report a task as done
    Done(DoneArgs),
    /// Report that only the user can move a task on
    Block {
        id: String,
        #[arg(long)]
        reason: String,
        #[command(flatten)]
        job: TaskJob,
    },
    /// Close a task that waits or is blocked, without counting it as done
    Cancel {
        id: String,
        #[arg(long, default_value = "")]
        reason: String,
        #[command(flatten)]
        job: TaskJob,
    },
    /// Change the id or title of a task, and update what waits for it
    Rename(RenameArgs),
    /// Change the title of a task
    Retitle {
        id: String,
        title: String,
        #[command(flatten)]
        job: TaskJob,
    },
    /// Change a task: its title, agent, model, details, acceptance or what it waits for
    Set(Box<SetArgs>),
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
struct ShowArgs {
    id: String,
    /// Print only this field, as raw text: details, acceptance, result, last_failure, handoff, status,
    /// kind, agent, model, depends_on, after, waits_for, changelist, minutes, attempts, title, lane
    #[arg(long, value_name = "NAME", conflicts_with = "json")]
    field: Option<String>,
    /// Print the whole task as JSON
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    job: TaskJob,
}

#[derive(Args)]
struct MoveArgs {
    #[arg(required = true, value_name = "ID")]
    ids: Vec<String>,
    /// Stand right before this task
    #[arg(
        long,
        value_name = "ID",
        conflicts_with = "after",
        required_unless_present = "after"
    )]
    before: Option<String>,
    /// Stand right behind this task
    #[arg(long, value_name = "ID")]
    after: Option<String>,
    /// Forget what the tasks wait for, so that they may stand in front of it
    #[arg(long)]
    drop_dependency: bool,
    #[command(flatten)]
    job: TaskJob,
}

#[derive(Args)]
struct OrderArgs {
    /// What you want done. Without it the open tasks are listed
    #[arg(required_unless_present_any = ["from", "limit", "json"])]
    text: Option<String>,
    /// Listing: start at this task
    #[arg(long, value_name = "ID", conflicts_with = "text")]
    from: Option<String>,
    /// Listing: at most this many tasks
    #[arg(long, value_name = "N", conflicts_with = "text")]
    limit: Option<usize>,
    /// Listing: print JSON
    #[arg(long, conflicts_with = "text")]
    json: bool,
    /// The id of the task. Default: the next free T number
    #[arg(long)]
    id: Option<String>,
    /// How to tell that it is done
    #[arg(long, default_value = "")]
    acceptance: String,
    /// Add a planning task
    #[arg(long)]
    plan: bool,
    /// Run it right behind these tasks, and only when they are done, not before all open tasks
    #[arg(long, value_delimiter = ',', value_name = "ID")]
    after: Vec<String>,
    #[command(flatten)]
    job: TaskJob,
}

#[derive(Args)]
struct ImportArgs {
    /// A file with { "items": [ { "id", "title", "kind", "status", "owner", "acceptance", "result", "command" } ] }
    #[arg(long)]
    from: PathBuf,
    /// What the arguments of a command item follow, such as the name of the project's tool
    #[arg(long, default_value = "")]
    command_prefix: String,
    /// Check the file and show the result, but add nothing
    #[arg(long)]
    dry_run: bool,
    #[command(flatten)]
    job: TaskJob,
}

#[derive(Args)]
struct DoneArgs {
    id: String,
    #[arg(long)]
    result: String,
    /// The Perforce changelist that holds the work (jobs in Perforce)
    #[arg(long, conflicts_with = "no_changes")]
    changelist: Option<u32>,
    /// The task changed no files (jobs in Perforce)
    #[arg(long)]
    no_changes: bool,
    #[command(flatten)]
    job: TaskJob,
}

#[derive(Args)]
struct RenameArgs {
    id: String,
    /// The new id of the task
    #[arg(required_unless_present = "title")]
    new_id: Option<String>,
    /// Also change the title (or change only the title when no new id is given)
    #[arg(long)]
    title: Option<String>,
    #[command(flatten)]
    job: TaskJob,
}

#[derive(Args)]
struct SetArgs {
    id: String,
    /// New title
    #[arg(long)]
    title: Option<String>,
    /// The agent, or "-" for the job's
    #[arg(long)]
    agent: Option<String>,
    /// The model, or "-" for the default
    #[arg(long)]
    model: Option<String>,
    /// New details
    #[arg(long)]
    details: Option<String>,
    /// New details from a file, or "-" for standard input
    #[arg(long, value_name = "PATH", conflicts_with = "details")]
    details_file: Option<String>,
    /// Add text to the end of the details, after a blank line
    #[arg(long, value_name = "TEXT", conflicts_with_all = ["details", "details_file"])]
    append_details: Option<String>,
    /// As --append-details, with the text from a file, or "-" for standard input
    #[arg(long, value_name = "PATH", conflicts_with_all = ["details", "details_file", "append_details"])]
    append_details_file: Option<String>,
    /// New acceptance
    #[arg(long)]
    acceptance: Option<String>,
    /// New acceptance from a file, or "-" for standard input
    #[arg(long, value_name = "PATH", conflicts_with = "acceptance")]
    acceptance_file: Option<String>,
    /// The task waits for these tasks (replaces what it waited for)
    #[arg(
        long,
        value_delimiter = ',',
        value_name = "ID",
        conflicts_with = "no_dependency"
    )]
    after: Vec<String>,
    /// The task waits for no task
    #[arg(long)]
    no_dependency: bool,
    #[command(flatten)]
    job: TaskJob,
}

#[derive(Args)]
struct ListArgs {
    /// Only finished tasks
    #[arg(long)]
    done: bool,
    /// Only blocked tasks
    #[arg(long)]
    blocked: bool,
    /// Only tasks that run now or wait to be checked
    #[arg(long)]
    running: bool,
    /// Only tasks changed within this time, such as 90m, 12h or 7d
    #[arg(long, value_name = "TIME")]
    since: Option<String>,
    /// Only tasks whose id starts with this
    #[arg(long, value_name = "PREFIX")]
    id_prefix: Option<String>,
    /// Print JSON
    #[arg(long)]
    json: bool,
    #[command(flatten)]
    job: TaskJob,
}

#[derive(Args)]
struct TaskJob {
    /// The job id. Default: the newest job of the current folder
    #[arg(long, env = "AUTOPILOT_JOB")]
    job: Option<String>,
}

#[derive(Args)]
struct AddArgs {
    /// The id of the task. Default: the next free T number
    #[arg(long)]
    id: Option<String>,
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
    /// The agent for this task
    #[arg(long)]
    agent: Option<String>,
    /// The model for this task
    #[arg(long)]
    model: Option<String>,
    /// The lane. Lanes run at the same time (needs a job with a git worktree)
    #[arg(long)]
    lane: Option<String>,
    /// Tasks that must be done first. The task also goes right behind the last of them in the queue
    #[arg(long, value_delimiter = ',', value_name = "ID")]
    after: Vec<String>,
    /// Put the task right before this task, not at the end of the queue
    #[arg(long, value_name = "ID")]
    before: Option<String>,
    /// Run it before all other open tasks, as an order does (not for sessions)
    #[arg(long, conflicts_with_all = ["before", "after"])]
    priority: bool,
    #[command(flatten)]
    job: TaskJob,
}

#[derive(Subcommand)]
enum P4Command {
    /// Open files before you change them with a shell command or a tool
    Edit {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Add new files that you made
    Add {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Delete files, on disk and in Perforce
    Delete {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Move or rename a file
    Move { from: PathBuf, to: PathBuf },
    /// Take a change that this task made without opening the file into its changelist
    Claim {
        /// How you know that this task made the change
        #[arg(long)]
        why: String,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Say that an unopened change is not this task's. The file stays as it is
    Disclaim {
        /// How you know that this task did not make the change
        #[arg(long)]
        why: String,
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
    /// Answers a hook of the agent, which it reads from standard input
    #[command(hide = true)]
    Hook,
}

#[derive(Subcommand)]
enum ReviewCommand {
    /// The change may be delivered
    Approve {
        #[arg(long)]
        findings: String,
    },
    /// The change must not be delivered
    Reject {
        #[arg(long)]
        findings: String,
    },
}

#[derive(Subcommand)]
enum NotifyCommand {
    /// Send a test note to every configured channel
    Test {
        /// A PNG file to show in the note of a bot that takes pictures
        #[arg(long)]
        picture: Vec<PathBuf>,
    },
}

pub fn run() -> Result<()> {
    let cli = Cli::parse();
    let home = Home::resolve()?;
    // Not for the worker, the sessions' own commands, or `update` itself.
    if !matches!(
        cli.command,
        Command::Update { .. } | Command::Run(_) | Command::Review(_) | Command::P4(_)
    ) && let Ok(config) = Config::load(&home)
    {
        update::auto(&home, &config);
    }
    match cli.command {
        Command::Init => {
            refuse_inside_session("set up a project")?;
            let project = current_project(&home)?;
            project.ensure(&home)?;
            say!(
                "{}",
                ui::ok(format!("Ready: {}", project.folder().display()))
            );
            say!(
                "  {} {}",
                paint(DIM, "settings"),
                project.config_file().display()
            );
            say!("  {} {}", paint(DIM, "temp"), project.temp_dir().display());
            bot::offer_setup(&home, project.folder());
            Ok(())
        }
        Command::Trust => {
            refuse_inside_session("trust a policy")?;
            let project = current_project(&home)?;
            match store::trust(&home, &project)? {
                Some(policy) => {
                    say!("{policy}");
                    say!(
                        "{}",
                        ui::ok(format!(
                            "Trusted this policy of {}. A change to it needs a new `autopilot trust`.",
                            project.folder().display()
                        ))
                    );
                }
                None => say!("This project has no [policy] in its config."),
            }
            Ok(())
        }
        Command::Review(command) => {
            let verdict = std::env::var_os("AUTOPILOT_VERDICT")
                .context("only the reviewer of a change gives a verdict")?;
            let (word, findings) = match command {
                ReviewCommand::Approve { findings } => ("approve", findings),
                ReviewCommand::Reject { findings } => ("reject", findings),
            };
            store::write_atomic(
                std::path::Path::new(&verdict),
                &format!("{word}\n{findings}"),
            )?;
            say!("Recorded: {word}.");
            Ok(())
        }
        Command::P4(command) => p4(command),
        Command::Update {
            check,
            version,
            force,
        } => {
            refuse_inside_session("update autopilot")?;
            update::update(
                &home,
                update::Options {
                    check,
                    version,
                    force,
                },
            )
        }
        Command::Doctor => doctor(&home),
        Command::About => {
            say!("autopilot {}", env!("CARGO_PKG_VERSION"));
            say!("{}", env!("CARGO_PKG_DESCRIPTION"));
            say!("Author:     {}", env!("CARGO_PKG_AUTHORS"));
            say!("Repository: {}", env!("CARGO_PKG_REPOSITORY"));
            say!("License:    {}", env!("CARGO_PKG_LICENSE"));
            Ok(())
        }
        Command::Config(command) => config(&home, command),
        Command::Integrate(args) => integrate_command(&home, args),
        Command::Schema => {
            say!("{}", create::EXAMPLE.trim_end());
            Ok(())
        }
        Command::Job(command) => job(&home, command),
        Command::Start(args) => start(&home, &resolve_job(&home, args.job)?),
        Command::Run(args) => run_foreground(&home, &resolve_job(&home, args.job)?),
        Command::Stop(args) => control(&home, args, stop),
        Command::Pause(args) => control(&home, args, pause),
        Command::Resume(args) => resume(&home, &resolve_job(&home, args.job)?),
        Command::Autostart {
            job,
            remove,
            status,
            session,
        } => {
            if status {
                return autostart::report(&home, &resolve_job(&home, job.job)?);
            }
            refuse_inside_session("change what starts at logon")?;
            let dir = resolve_job(&home, job.job)?;
            if remove {
                return autostart::remove(&dir.id);
            }
            let wanted = (!session.no_session).then(|| autostart::Wanted {
                asked: session.name.is_some()
                    || session.new_session
                    || session.auto
                    || session.skip_permissions
                    || session.open,
                name: session.name,
                fresh: session.new_session,
                permissions: match (session.skip_permissions, session.auto) {
                    (true, _) => Some(Permissions::Skip),
                    (false, true) => Some(Permissions::Auto),
                    (false, false) => None,
                },
                open: session.open,
            });
            autostart::autostart(&home, &dir, wanted)
        }
        Command::Logon {
            job,
            home,
            now,
            waiting,
            session: key,
        } => {
            if !now && !waiting {
                // The window of the startup entry closes at once: a hidden process waits instead, so
                // that nobody can end the wait by closing a window.
                let folder = home.display().to_string();
                let mut again = vec!["logon", &job, "--home", &folder, "--waiting"];
                if let Some(key) = &key {
                    again.extend(["--session", key]);
                }
                detach::start(&std::env::current_exe()?, &again, &home)?;
                return Ok(());
            }
            // The worker that this starts reads its home from the environment, where a logon has none.
            // SAFETY: this process has one thread here, so nothing reads the environment meanwhile.
            unsafe { std::env::set_var("AUTOPILOT_HOME", &home) };
            let home = Home::new(home);
            if !now {
                autostart::wait_after_logon();
            }
            // The session opens whatever became of the job, which cleanup may have removed.
            let opened = key.map(|key| session::open(&home, &key));
            let started = home.open_job(&job).and_then(|dir| {
                if autostart::was_lost(&dir)? {
                    start(&home, &dir)?;
                }
                Ok(())
            });
            match opened {
                Some(opened) => opened.map(|_| ()),
                None => started,
            }
        }
        Command::OpenSession { key, home } => session::run(&Home::new(home), &key),
        Command::NoteSession { file } => session::note(&file),
        Command::Priority { level, job } => {
            refuse_inside_session("change the priority")?;
            if !crate::worker::priority::SUPPORTED {
                bail!("low priority is supported on Windows only");
            }
            let dir = resolve_job(&home, job.job)?;
            store::write_atomic(&dir.priority_file(), &format!("{level}\n"))?;
            say!(
                "{}",
                ui::ok(format!("Job {} runs at {level} priority.", dir.id))
            );
            Ok(())
        }
        Command::Status(args) => status(&home, args),
        Command::Wait { id, timeout, job } => wait(&home, &id, timeout.as_deref(), job),
        Command::Logs(args) => {
            view::logs(&resolve_job(&home, args.job.job)?, args.lines, args.follow)
        }
        Command::Watch(args) => view::watch(
            &resolve_job(&home, args.job.job)?,
            args.task.as_deref(),
            args.session,
            args.lines,
            !args.no_follow,
        ),
        Command::Orchestrator { value, jobs } => orchestrator(&home, &value, jobs),
        Command::Limits { command } => match command {
            None => view::limits(&home),
            Some(LimitCommand::Clear { agent }) => {
                refuse_inside_session("clear limits")?;
                SharedLimits::new(&home).clear(agent.as_deref())?;
                say!("{}", ui::ok("Cleared."));
                Ok(())
            }
        },
        Command::Clean { dry_run, finished } => clean(&home, dry_run, finished),
        Command::Task(command) => task(&home, command),
        Command::Notify(NotifyCommand::Test { picture }) => notify_test(&home, &picture),
        Command::Bot(command) => bot::run(&home, command),
        Command::Board(command) => board::run(&home, command),
        Command::Link(command) => link::run(&home, command),
        Command::Team(command) => team::run(&home, command),
    }
}

/// The named job, else the newest job whose folder holds the current folder.
fn check_orchestrator(config: &Config, value: &str) -> Result<()> {
    if value != store::NO_ORCHESTRATOR {
        agents::find(config, &store::agent_and_model(value).0)?;
    }
    Ok(())
}

fn orchestrator(home: &Home, value: &str, jobs: Vec<String>) -> Result<()> {
    refuse_inside_session("choose the orchestrator")?;
    let value = Some(value.to_string()).filter(|value| value != "default");
    let ids = if jobs.is_empty() {
        vec![None]
    } else {
        jobs.into_iter().map(Some).collect()
    };
    // Every job is checked before the first one changes.
    let mut found = Vec::new();
    for id in ids {
        let dir = resolve_job(home, id)?;
        let job = dir.load_job()?;
        if let Some(value) = &value {
            check_orchestrator(&job_config(home, &job)?, value)?;
        }
        found.push((dir, job));
    }
    for (dir, job) in found {
        dir.change_job(|job| {
            job.orchestrator = value.clone();
            Ok(())
        })?;
        let said = value.as_deref().unwrap_or("as the settings say");
        say!(
            "{}",
            ui::ok(format!("{}: the orchestrator is {said}.", job.id))
        );
    }
    say!("  A worker that runs takes it after `autopilot pause` and `autopilot resume`.");
    Ok(())
}

/// Creates a job from a plan file, for the parts of the program that make queues of their own.
pub(crate) fn create_job(home: &Home, from: &Path, workdir: &Path) -> Result<JobDir> {
    create::create(
        home,
        create::CreateArgs {
            from: from.to_path_buf(),
            workdir: Some(workdir.to_path_buf()),
            agent: None,
            model: None,
            worktree: false,
            perforce: None,
            temp_dir: None,
            state_dir: None,
            id: None,
            keep_worktree: false,
            start: false,
        },
    )
}

/// Splits what a task waits for into tasks of this job and references to other queues.
fn local_and_linked(after: &[String]) -> (Vec<String>, Vec<String>) {
    after
        .iter()
        .cloned()
        .partition(|id| !links::is_reference(id))
}

/// Looks the references up for a task of the job in `dir`.
fn resolve_links(home: &Home, dir: &JobDir, references: &[String]) -> Result<Vec<store::Link>> {
    if references.is_empty() {
        return Ok(Vec::new());
    }
    links::check_worker_knows_links(dir)?;
    references
        .iter()
        .map(|reference| links::resolve(home, &dir.id, reference))
        .collect()
}

fn resolve_job(home: &Home, id: Option<String>) -> Result<JobDir> {
    if let Some(id) = id.filter(|id| !id.is_empty()) {
        return home.open_job(&id);
    }
    let here = normalized(&std::env::current_dir()?);
    let inside = |folder: &std::path::Path| {
        let folder = normalized(folder);
        here == folder || here.starts_with(&format!("{folder}/"))
    };
    let mut matching: Vec<JobDir> = home
        .list_jobs()?
        .into_iter()
        .filter(|(_, job)| inside(job.project()) || inside(&job.workdir))
        .map(|(dir, _)| dir)
        .collect();
    // A running job is the one the user means; else the newest.
    let running = matching.iter().rposition(JobDir::is_running);
    match running {
        Some(index) => Ok(matching.swap_remove(index)),
        None => matching
            .pop()
            .context("no job for this folder (see `autopilot job list`, or name the job id)"),
    }
}

/// Runs `stop` or `pause` on one job, or on every running one.
fn control(home: &Home, args: ControlArgs, action: fn(&JobDir) -> Result<()>) -> Result<()> {
    if !args.all {
        return action(&resolve_job(home, args.job.job)?);
    }
    let running: Vec<JobDir> = home
        .list_jobs()?
        .into_iter()
        .map(|(dir, _)| dir)
        .filter(JobDir::is_running)
        .collect();
    if running.is_empty() {
        say!("No worker runs.");
    }
    for dir in running {
        action(&dir)?;
    }
    Ok(())
}

fn clean(home: &Home, dry_run: bool, finished: bool) -> Result<()> {
    refuse_inside_session("clean up")?;
    let mut done = cleanup::sweep(home, dry_run)?;
    if finished {
        for (dir, _) in home.list_jobs()? {
            if dir.load_state()?.status == JobStatus::Completed && !dir.is_running() {
                if dry_run {
                    done.push(format!("{}: the completed job", dir.id));
                } else {
                    match cleanup::remove_job(home, &dir, false) {
                        Ok(lines) => done.extend(lines),
                        Err(error) => say!("{}", ui::warn(format!("{}: {error:#}", dir.id))),
                    }
                }
            }
        }
    }
    if done.is_empty() {
        say!("{}", ui::ok("Nothing to clean."));
    }
    let prefix = if dry_run { "would remove" } else { "removed" };
    for line in done {
        say!("{} {line}", paint(DIM, prefix));
    }
    Ok(())
}

/// The project of the current folder: the nearest folder up that has a `.autopilot`, else this one.
fn current_project(home: &Home) -> Result<Project> {
    let here = std::env::current_dir()?;
    Ok(Project::find(home, &here).unwrap_or_else(|| Project::new(&here)))
}

fn current_config(home: &Home) -> Result<Config> {
    Config::for_project(home, &current_project(home)?)
}

fn job_config(home: &Home, job: &Job) -> Result<Config> {
    Config::for_project(home, &Project::new(job.project()))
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
        say!("The worker of job {} already runs.", job.id);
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
    // From the project folder: a worker that sits in the job's worktree would keep Windows from removing it.
    detach::start(&executable, &["run", &job.id], job.project())?;
    let began = Instant::now();
    loop {
        let state = dir.load_state()?;
        // A short job can end before the first look.
        if (dir.is_running() && dir.pid_file().exists()) || state.sessions > before.sessions {
            break;
        }
        if state.updated != before.updated && state.status != JobStatus::Running {
            say!(
                "{}",
                ui::warn(format!(
                    "The worker ended: {} — {}",
                    state.status.label(),
                    state.summary
                ))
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
    say!(
        "{}",
        ui::ok(format!(
            "Started the worker of job {} in the background.",
            paint(BOLD, &job.id)
        ))
    );
    say!(
        "  {}",
        paint(
            DIM,
            "autopilot status · autopilot watch · autopilot logs -f"
        )
    );
    say!("  {} {}", paint(DIM, "log"), dir.worker_log().display());
    Ok(())
}

// Problems that would end a background worker at once are reported to the caller instead.
fn check_ready(home: &Home, dir: &JobDir, job: &Job) -> Result<()> {
    store::require_trust(home, &Project::new(job.project()))?;
    let config = job_config(home, job)?;
    // A job worktree that was removed comes back from its branch, so the repository is what must exist.
    let needed = job
        .worktree
        .as_ref()
        .map_or(&job.workdir, |tree| &tree.repo);
    if !needed.is_dir() {
        bail!("the folder {} does not exist", needed.display());
    }
    let mut installed = false;
    let mut missing = Vec::new();
    let tasks = dir.queue().tasks()?;
    for name in worker::agents_of(job, &tasks, &config) {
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
    if store::try_lock_for(&home.directory_lock(&job.workdir), store::LOCK_PATIENCE)?.is_none()
        && !links::is_linked(home, dir)?
    {
        bail!(
            "another worker already runs in {} (see `autopilot status --all`)",
            job.workdir.display()
        );
    }
    if dir.load_state()?.status == JobStatus::Completed && !tasks.iter().any(is_waiting) {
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
    if autostart::was_lost(dir)? {
        let mut state = dir.load_state()?;
        state.status = JobStatus::Stopped;
        state.current.clear();
        state.running.clear();
        state.updated = store::now();
        dir.save_state(&state)?;
    }
    if !dir.is_running() {
        say!("No worker runs for job {}.", dir.id);
        return Ok(());
    }
    store::write_atomic(&dir.stop_file(), "stop\n")?;
    let began = Instant::now();
    while dir.is_running() {
        if began.elapsed() > STOP_TIMEOUT {
            say!(
                "{}",
                ui::warn("Stop requested. The worker is still ending; check `autopilot status`.")
            );
            return Ok(());
        }
        thread::sleep(Duration::from_millis(200));
    }
    say!(
        "{}",
        ui::ok(format!("Stopped the worker of job {}.", dir.id))
    );
    Ok(())
}

fn pause(dir: &JobDir) -> Result<()> {
    refuse_inside_session("pause a worker")?;
    if !dir.is_running() {
        say!("No worker runs for job {}.", dir.id);
        return Ok(());
    }
    store::write_atomic(&dir.pause_file(), "pause\n")?;
    say!(
        "{}",
        ui::ok(format!(
            "The worker of job {} pauses after its running sessions.",
            dir.id
        ))
    );
    Ok(())
}

fn resume(home: &Home, dir: &JobDir) -> Result<()> {
    refuse_inside_session("resume a worker")?;
    if dir.is_running() {
        if dir.pause_file().exists() {
            std::fs::remove_file(dir.pause_file())?;
            say!("{}", ui::ok("Cancelled the pause."));
        } else {
            say!("The worker already runs.");
        }
        return Ok(());
    }
    start(home, dir)
}

fn status(home: &Home, args: StatusArgs) -> Result<()> {
    if args.all {
        return view::list(home);
    }
    let dir = match resolve_job(home, args.job.job.clone()) {
        Ok(dir) => dir,
        // Outside a project, the useful answer is every job.
        Err(_) if args.job.job.is_none() => return view::list(home),
        Err(error) => return Err(error),
    };
    if args.compact {
        return view::compact(&dir, args.json);
    }
    if args.json {
        return view::json(&dir, &dir.load_job()?);
    }
    let asked = view::Sections {
        open: args.open,
        blocked: args.blocked,
        done: args.done,
    };
    if asked.any() {
        return view::sections(&dir, asked);
    }
    match args.watch {
        Some(seconds) => view::watch_status(&dir, home, seconds),
        None => view::status(&dir, home),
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
                say!("Start it with: autopilot start {}", dir.id);
            }
            Ok(())
        }
        JobCommand::List => view::list(home),
        JobCommand::Remove { id, force } => {
            refuse_inside_session("remove a job")?;
            for line in cleanup::remove_job(home, &home.open_job(&id)?, force)? {
                say!("{}", ui::ok(line));
            }
            Ok(())
        }
        JobCommand::Show(args) => {
            let dir = resolve_job(home, args.job)?;
            view::json(&dir, &dir.load_job()?)
        }
        JobCommand::Complete { summary, job } => {
            let dir = resolve_job(home, job)?;
            own_job_only(&dir)?;
            if summary.trim().is_empty() {
                bail!("a summary is needed");
            }
            store::write_atomic(&dir.completion_file(), &summary)?;
            say!("Recorded. The worker checks the job when this session ends.");
            Ok(())
        }
    }
}

/// A session works on the queue of its own job. Without this, `--job` would reach every queue of the
/// computer.
fn own_job_only(dir: &JobDir) -> Result<()> {
    if std::env::var_os("AUTOPILOT_SESSION").is_some() {
        let own = std::env::var("AUTOPILOT_JOB").unwrap_or_default();
        if !own.is_empty() && own != dir.id {
            bail!(
                "this session works on job '{own}' and cannot change job '{}'. To ask another queue for work, use `autopilot link request`",
                dir.id
            );
        }
    }
    Ok(())
}

/// The task that the session's check is about, when the session is a check: what it adds fixes that task.
fn checked_task(queue: &store::Queue) -> String {
    let Ok(own) = std::env::var("AUTOPILOT_TASK") else {
        return String::new();
    };
    queue
        .get(&own)
        .ok()
        .filter(|task| task.kind == Kind::Check)
        .and_then(|task| task.depends_on.into_iter().next())
        .unwrap_or_default()
}

/// A session reports on its own task only: other sessions can run beside it.
fn own_task_only(id: &str) -> Result<()> {
    if std::env::var_os("AUTOPILOT_SESSION").is_some() {
        let own = std::env::var("AUTOPILOT_TASK").unwrap_or_default();
        if !id.eq_ignore_ascii_case(&own) {
            bail!("this session can only report its own task '{own}', not '{id}'");
        }
    }
    Ok(())
}

/// After a change of the order of tasks, while a worker runs.
fn say_if_running(dir: &JobDir) {
    if dir.is_running() {
        say!(
            "  The worker runs now. It reads the queue each time it takes the next task, so this counts when its current session ends. A task that runs is not moved."
        );
    }
}

fn task(home: &Home, command: TaskCommand) -> Result<()> {
    let open = |job: TaskJob| -> Result<(JobDir, store::Queue)> {
        let dir = resolve_job(home, job.job)?;
        let queue = dir.queue();
        Ok((dir, queue))
    };
    match command {
        TaskCommand::List(args) => {
            let tasks = open(args.job)?.1.tasks()?;
            let since = args.since.as_deref().map(parse_age).transpose()?;
            let by_status = args.done || args.blocked || args.running;
            let tasks: Vec<Task> = tasks
                .into_iter()
                .filter(|t| {
                    !by_status
                        || (args.done && matches!(t.status, Status::Done | Status::Cancelled))
                        || (args.blocked && t.status == Status::Blocked)
                        || (args.running
                            && matches!(
                                t.status,
                                Status::Active | Status::Reported | Status::Delivering
                            ))
                })
                .filter(|t| since.is_none_or(|age| changed_within(&t.updated, age)))
                .filter(|t| {
                    args.id_prefix
                        .as_deref()
                        .is_none_or(|p| t.id.to_lowercase().starts_with(&p.to_lowercase()))
                })
                .collect();
            if args.json {
                let rows: Vec<_> = tasks
                    .iter()
                    .map(|t| {
                        serde_json::json!({
                            "id": t.id,
                            "title": t.title,
                            "status": status_name(t.status),
                            "changelist": t.changelist,
                            "minutes": t.seconds / 60,
                            "updated": t.updated,
                            "result": first_line(&t.result),
                        })
                    })
                    .collect();
                say!("{}", serde_json::to_string_pretty(&rows)?);
                return Ok(());
            }
            // Ids are never cut: they are what the other commands take.
            let width = tasks
                .iter()
                .map(|t| t.id.chars().count())
                .max()
                .unwrap_or(0);
            for task in tasks {
                let (icon, style) = ui::task_style(task.status);
                let status = status_name(task.status);
                let tail = if by_status && !task.result.is_empty() {
                    let cl = task
                        .changelist
                        .map_or(String::new(), |c| format!(" CL {c}"));
                    format!(
                        "{}  [{}m{cl}] {}",
                        task.title,
                        task.seconds / 60,
                        ui::clip(&first_line(&task.result), 100)
                    )
                } else {
                    task.title.clone()
                };
                say!(
                    "{} {} {} {}",
                    paint(style, icon),
                    paint(BOLD, ui::column(&task.id, width.max(6))),
                    paint(style, ui::column(status, 9)),
                    tail
                );
            }
        }
        TaskCommand::Show(ShowArgs {
            id,
            field,
            json,
            job,
        }) => {
            let task = open(job)?.1.get(&id)?;
            if json {
                say!("{}", serde_json::to_string_pretty(&task)?);
            } else if let Some(name) = field {
                say!("{}", task_field(&task, &name)?);
            } else {
                show_task(&task);
            }
        }
        TaskCommand::Add(args) => {
            let args = *args;
            let (dir, queue) = open(args.job)?;
            own_job_only(&dir)?;
            let kind = match (&args.command, args.plan) {
                (Some(_), _) => Kind::Command,
                (None, true) => Kind::Plan,
                (None, false) => Kind::Work,
            };
            // A task that a session adds stays in the session's lane unless it says otherwise.
            let lane = args
                .lane
                .or_else(|| std::env::var("AUTOPILOT_LANE").ok())
                .unwrap_or_default();
            let (after, references) = local_and_linked(&args.after);
            let waits = resolve_links(home, &dir, &references)?;
            if !lane_name(&lane)?.is_empty() && dir.load_job()?.worktree.is_none() {
                bail!("lanes need a job with a git worktree (this job works in place)");
            }
            if let Some(agent) = &args.agent {
                agents::find(&job_config(home, &dir.load_job()?)?, agent)?;
            }
            // The user decides what jumps the queue or goes before another task, not a session.
            if (args.priority || args.before.is_some())
                && std::env::var_os("AUTOPILOT_SESSION").is_some()
            {
                bail!("a worker session cannot give priority or put a task before another");
            }
            let place = match (&args.before, after.is_empty()) {
                (Some(id), _) => Place::Before(id.clone()),
                (None, false) => Place::After(after.clone()),
                (None, true) => Place::Usual,
            };
            let placed = place != Place::Usual || args.priority;
            let task = queue.add_placed(
                NewTask {
                    id: args.id,
                    title: args.title,
                    kind,
                    details: args.details,
                    acceptance: args.acceptance,
                    verify: args.verify,
                    command: args.command,
                    agent: args.agent,
                    model: args.model,
                    lane,
                    depends_on: after,
                    after: references,
                    links: waits,
                    priority: args.priority,
                    follows: checked_task(&queue),
                    ..Default::default()
                },
                place.clone(),
            )?;
            let said = match &place {
                Place::Before(id) => format!(" It stands right before {id}."),
                Place::After(ids) => format!(" It stands right behind {}.", ids.join(", ")),
                Place::Usual if args.priority => " It runs before all other open tasks.".into(),
                Place::Usual => String::new(),
            };
            say!("{}", ui::ok(format!("Added task {}.{said}", task.id)));
            if placed {
                say_if_running(&dir);
            }
        }
        TaskCommand::Move(args) => {
            let MoveArgs {
                ids,
                before,
                after,
                drop_dependency,
                job,
            } = *args;
            refuse_inside_session("move tasks")?;
            let (dir, queue) = open(job)?;
            let (place, said) = match (before, after) {
                (Some(other), _) => (Place::Before(other.clone()), format!("before {other}")),
                (None, Some(other)) => {
                    (Place::After(vec![other.clone()]), format!("behind {other}"))
                }
                (None, None) => bail!("give --before or --after"),
            };
            let moved = queue.move_tasks(&ids, place, drop_dependency)?;
            say!(
                "{}",
                ui::ok(format!("Moved {} right {said}.", ids.join(", ")))
            );
            if moved.iter().any(|m| m.was_priority) {
                say!(
                    "  A priority task does not jump the queue any more: where it stands decides."
                );
            }
            say_if_running(&dir);
        }
        TaskCommand::Order(args) => {
            let OrderArgs {
                text,
                from,
                limit,
                json,
                id,
                acceptance,
                plan,
                after,
                job,
            } = *args;
            let Some(text) = text else {
                let tasks = open(job)?.1.tasks()?;
                task_order(&tasks, from.as_deref(), limit, json)?;
                return Ok(());
            };
            refuse_inside_session("give orders")?;
            let title: String = text
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(100)
                .collect();
            let (dir, queue) = open(job)?;
            let (local, references) = local_and_linked(&after);
            let waits = resolve_links(home, &dir, &references)?;
            // Behind a task, an order waits for it and takes its place in the list, so it does not
            // jump the queue.
            let place = if local.is_empty() {
                Place::Usual
            } else {
                Place::After(local.clone())
            };
            let task = queue.add_placed(
                NewTask {
                    id,
                    title,
                    details: text,
                    acceptance,
                    kind: if plan { Kind::Plan } else { Kind::Work },
                    priority: after.is_empty(),
                    depends_on: local,
                    after: references,
                    links: waits,
                    ..Default::default()
                },
                place,
            )?;
            if after.is_empty() {
                say!(
                    "{}",
                    ui::ok(format!(
                        "Added order {}. It runs after the current task of the main lane.",
                        task.id
                    ))
                );
            } else {
                say!(
                    "{}",
                    ui::ok(format!(
                        "Added order {}. It runs right behind {}, when that is done.",
                        task.id,
                        after.join(", ")
                    ))
                );
            }
            say_if_running(&dir);
        }
        TaskCommand::Import(args) => {
            let ImportArgs {
                from,
                command_prefix,
                dry_run,
                job,
            } = *args;
            refuse_inside_session("import a queue")?;
            import::import(&open(job)?.1, &from, &command_prefix, dry_run)?;
        }
        TaskCommand::Done(DoneArgs {
            id,
            result,
            changelist,
            no_changes,
            job,
        }) => {
            own_task_only(&id)?;
            let (dir, queue) = open(job)?;
            own_job_only(&dir)?;
            if std::env::var_os("AUTOPILOT_SESSION").is_some()
                && dir.load_job()?.perforce != Delivery::Off
                && queue.get(&id)?.kind == Kind::Work
                && changelist.is_none()
                && !no_changes
            {
                bail!(
                    "this job is in Perforce: report with --changelist <number>, or --no-changes if no file changed"
                );
            }
            // A session's word is checked first; the worker then marks the task done.
            let status = if std::env::var_os("AUTOPILOT_SESSION").is_some() {
                Status::Reported
            } else {
                Status::Done
            };
            // 0 stands for the changelist that is made when Perforce is back.
            queue.report(&id, status, &result, changelist.filter(|n| *n != 0))?;
            say!("{}", ui::ok(format!("Task {id} is reported done.")));
        }
        TaskCommand::Block { id, reason, job } => {
            own_task_only(&id)?;
            let (dir, queue) = open(job)?;
            own_job_only(&dir)?;
            queue.finish(&id, Status::Blocked, &reason)?;
            say!("{}", ui::warn(format!("Task {id} is blocked.")));
        }
        TaskCommand::Cancel { id, reason, job } => {
            refuse_inside_session("cancel tasks")?;
            let (dir, queue) = open(job)?;
            queue.cancel(&id, &reason)?;
            say!("{}", ui::ok(format!("Task {id} is cancelled.")));
            say_if_running(&dir);
        }
        TaskCommand::Rename(RenameArgs {
            id,
            new_id,
            title,
            job,
        }) => {
            refuse_inside_session("rename tasks")?;
            match new_id {
                None => {
                    let title = title.unwrap_or_default().trim().to_string();
                    if title.is_empty() {
                        bail!("the title is empty");
                    }
                    let canonical = open(job)?.1.update(&id, |task| {
                        task.title = title;
                        Ok(task.id.clone())
                    })?;
                    say!("{}", ui::ok(format!("Task {canonical} has a new title.")));
                }
                Some(new_id) => {
                    let (dir, queue) = open(job)?;
                    let job = dir.load_job()?;
                    let task = queue.get(&id)?;
                    if job.board.is_some() && task.team.is_empty() {
                        bail!(
                            "task '{}' belongs to the team board and keeps its board id",
                            task.id
                        );
                    }
                    let is_conflict = dir.load_state()?.lanes.values().any(|known| {
                        known
                            .conflict_task
                            .as_deref()
                            .is_some_and(|c| c.eq_ignore_ascii_case(&task.id))
                    });
                    if is_conflict && dir.is_running() {
                        bail!(
                            "task '{}' resolves a lane merge conflict while the worker runs: pause the job before renaming it",
                            task.id
                        );
                    }
                    let (old_id, new_id) = queue.rename(&id, &new_id, title.as_deref())?;
                    let mut updated_links = 0;
                    if old_id != new_id {
                        if is_conflict {
                            let mut state = dir.load_state()?;
                            for known in state.lanes.values_mut() {
                                if known
                                    .conflict_task
                                    .as_deref()
                                    .is_some_and(|c| c.eq_ignore_ascii_case(&old_id))
                                {
                                    known.conflict_task = Some(new_id.clone());
                                }
                            }
                            dir.save_state(&state)?;
                        }
                        rename_task_files(&dir, &job, &old_id, &new_id)?;
                        updated_links = links::rename_task(home, &dir.id, &old_id, &new_id)?;
                    }
                    match (old_id == new_id, title.is_some()) {
                        (true, true) => {
                            say!("{}", ui::ok(format!("Task {old_id} has a new title.")))
                        }
                        (true, false) => say!(
                            "{}",
                            ui::ok(format!("Task {old_id} is already named {new_id}."))
                        ),
                        (false, true) => say!(
                            "{}",
                            ui::ok(format!(
                                "Renamed task {old_id} to {new_id} with a new title."
                            ))
                        ),
                        (false, false) => {
                            say!("{}", ui::ok(format!("Renamed task {old_id} to {new_id}.")))
                        }
                    }
                    if updated_links > 0 {
                        say!("  Updated {updated_links} link(s) in other jobs.");
                    }
                }
            }
        }
        TaskCommand::Retitle { id, title, job } => {
            refuse_inside_session("retitle tasks")?;
            let title = title.trim().to_string();
            if title.is_empty() {
                bail!("the title is empty");
            }
            open(job)?.1.update(&id, |task| {
                task.title = title;
                Ok(())
            })?;
            say!("{}", ui::ok(format!("Task {id} has a new title.")));
        }
        TaskCommand::Set(args) => {
            let SetArgs {
                id,
                title,
                agent,
                model,
                details,
                details_file,
                append_details,
                append_details_file,
                acceptance,
                acceptance_file,
                after,
                no_dependency,
                job,
            } = *args;
            // The orchestrator steers the tasks that wait. No other session changes a task.
            let orchestrator = std::env::var_os(store::ORCHESTRATOR_VARIABLE).is_some();
            if !orchestrator {
                refuse_inside_session("change tasks")?;
            }
            // Standard input can be read once.
            let mut stdin_used = false;
            let mut read_text = |path: Option<String>| -> Result<Option<String>> {
                let Some(path) = path else { return Ok(None) };
                if path == "-" {
                    if std::mem::replace(&mut stdin_used, true) {
                        bail!("standard input can serve one option only");
                    }
                    let mut text = String::new();
                    std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)
                        .context("cannot read standard input")?;
                    Ok(Some(text))
                } else {
                    Ok(Some(
                        std::fs::read_to_string(&path)
                            .with_context(|| format!("cannot read {path}"))?,
                    ))
                }
            };
            let title = match title {
                Some(title) => {
                    let title = title.trim().to_string();
                    if title.is_empty() {
                        bail!("the title is empty");
                    }
                    Some(title)
                }
                None => None,
            };
            let details = details.or(read_text(details_file)?);
            let appended = append_details.or(read_text(append_details_file)?);
            let acceptance = acceptance.or(read_text(acceptance_file)?);
            let dependency = no_dependency || !after.is_empty();
            if title.is_none()
                && agent.is_none()
                && model.is_none()
                && details.is_none()
                && appended.is_none()
                && acceptance.is_none()
                && !dependency
            {
                bail!(
                    "give --title, --agent, --model, --details, --append-details, --acceptance, --after or --no-dependency"
                );
            }
            let (dir, queue) = open(job)?;
            own_job_only(&dir)?;
            if orchestrator && queue.get(&id)?.status != Status::Open {
                bail!("only a task that waits can be changed: add a new task instead");
            }
            if let Some(agent) = agent.as_deref().filter(|a| *a != "-") {
                agents::find(&job_config(home, &dir.load_job()?)?, agent)?;
            }
            // First what can be refused, so that a refusal changes nothing.
            if dependency {
                let (local, references) = local_and_linked(&after);
                let waits = resolve_links(home, &dir, &references)?;
                links::check_circle(home, &dir.id, &queue.get(&id)?.id, &waits, &local)?;
                queue.set_dependencies(&id, local)?;
                queue.update(&id, |task| {
                    task.after = waits;
                    Ok(())
                })?;
            }
            let value = |text: String| Some(text).filter(|t| t != "-");
            queue.update(&id, |task| {
                if let Some(title) = title {
                    task.title = title;
                }
                if let Some(agent) = agent {
                    task.agent = value(agent);
                    task.ran_by.clear();
                }
                if let Some(model) = model {
                    task.model = value(model);
                    task.ran_by.clear();
                }
                if let Some(details) = details {
                    task.details = details;
                }
                if let Some(more) = appended {
                    let more = more.trim_end();
                    if task.details.trim().is_empty() {
                        task.details = more.to_string();
                    } else {
                        task.details = format!("{}\n\n{more}", task.details.trim_end());
                    }
                }
                if let Some(acceptance) = acceptance {
                    task.acceptance = acceptance;
                }
                Ok(())
            })?;
            say!(
                "{}",
                ui::ok(format!(
                    "Changed task {id}. It counts from its next session."
                ))
            );
            if dependency {
                say_if_running(&dir);
            }
        }
        TaskCommand::Reopen { id, note, job } => {
            // A session that decides blocked tasks may open them again, with its decision.
            let deciding = std::env::var(store::ORCHESTRATOR_VARIABLE)
                .is_ok_and(|v| v == store::DECIDER_VALUE);
            if !deciding {
                refuse_inside_session("reopen tasks")?;
            }
            let (dir, queue) = open(job)?;
            own_job_only(&dir)?;
            if deciding {
                let decision = note.trim();
                if decision.is_empty() {
                    bail!("give the decision with --note");
                }
                let task = queue.get(&id)?;
                if task.status != Status::Blocked {
                    bail!("only a blocked task can be decided");
                }
                queue.reopen(&id, "")?;
                queue.update(&id, |t| {
                    t.details = format!(
                        "{}\n\n### Decision (the user was not asked)\nIt was blocked: {}\nDecided: {decision}",
                        t.details.trim_end(),
                        task.result.trim()
                    );
                    Ok(())
                })?;
            } else {
                queue.reopen(&id, &note)?;
            }
            say!("{}", ui::ok(format!("Task {id} is open again.")));
        }
    }
    Ok(())
}

/// Renames per-task sidecar files and updates Perforce offline leader references.
fn rename_task_files(dir: &JobDir, job: &Job, old_id: &str, new_id: &str) -> Result<()> {
    let pairs = [
        (
            dir.root().join(format!("p4-{old_id}.json")),
            dir.root().join(format!("p4-{new_id}.json")),
        ),
        (
            dir.root().join(format!("baseline-{old_id}.json")),
            dir.root().join(format!("baseline-{new_id}.json")),
        ),
        (
            dir.root().join(format!("requests-{old_id}.json")),
            dir.root().join(format!("requests-{new_id}.json")),
        ),
        (
            job.temp.join(format!("description-{old_id}.txt")),
            job.temp.join(format!("description-{new_id}.txt")),
        ),
        (
            job.temp.join(format!("deliver-{old_id}.json")),
            job.temp.join(format!("deliver-{new_id}.json")),
        ),
    ];
    for (from, to) in pairs {
        if from.exists() && from != to {
            std::fs::rename(&from, &to)
                .with_context(|| format!("cannot rename {} to {}", from.display(), to.display()))?;
        }
    }
    if let Ok(entries) = std::fs::read_dir(dir.root()) {
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with("p4-")
                && name.ends_with(".json")
                && name != "p4-theirs.json"
                && check::Journal::load(&path)
                    .is_ok_and(|journal| journal.joined.eq_ignore_ascii_case(old_id))
            {
                check::Journal::update(&path, |journal| {
                    if journal.joined.eq_ignore_ascii_case(old_id) {
                        journal.joined = new_id.to_string();
                    }
                    Ok(())
                })?;
            }
        }
    }
    Ok(())
}

fn status_name(status: Status) -> &'static str {
    match status {
        Status::Open => "open",
        Status::Active => "active",
        Status::Reported => "reported",
        Status::Delivering => "delivering",
        Status::Done => "done",
        Status::Blocked => "blocked",
        Status::Cancelled => "cancelled",
    }
}

fn first_line(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .to_string()
}

/// "90s", "30m", "12h", "7d" (a bare number is seconds) as seconds.
fn parse_age(text: &str) -> Result<u64> {
    let text = text.trim();
    let split = text
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(text.len());
    let number: u64 = text[..split]
        .parse()
        .with_context(|| format!("'{text}' is not a time: use 90s, 30m, 12h or 7d"))?;
    let unit = match &text[split..] {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => bail!("'{text}' is not a time: use 90s, 30m, 12h or 7d"),
    };
    Ok(number * unit)
}

/// True when a task's `updated` time (local, as written by `store::now`) is within `age` seconds.
fn changed_within(updated: &str, age: u64) -> bool {
    chrono::NaiveDateTime::parse_from_str(updated, "%Y-%m-%d %H:%M:%S")
        .map(|then| (chrono::Local::now().naive_local() - then).num_seconds() <= age as i64)
        .unwrap_or(true)
}

fn task_field(task: &Task, name: &str) -> Result<String> {
    let list = |items: &[String]| items.join(", ");
    Ok(match name {
        "id" => task.id.clone(),
        "title" => task.title.clone(),
        "status" => status_name(task.status).to_string(),
        "kind" => format!("{:?}", task.kind).to_lowercase(),
        "agent" => task.agent.clone().unwrap_or_default(),
        "model" => task.model.clone().unwrap_or_default(),
        "lane" => task.lane.clone(),
        "depends_on" => list(&task.depends_on),
        "after" => task
            .after
            .iter()
            .map(|link| link.name.as_str())
            .collect::<Vec<_>>()
            .join(","),
        "waits_for" => list(&task.waits_for),
        "changelist" => task.changelist.map(|c| c.to_string()).unwrap_or_default(),
        "minutes" => (task.seconds / 60).to_string(),
        "attempts" => task.attempts.to_string(),
        "details" => task.details.clone(),
        "acceptance" => task.acceptance.clone(),
        "result" => task.result.clone(),
        "last_failure" => task.last_failure.clone(),
        "handoff" => task.handoff.clone(),
        other => bail!("unknown field '{other}'"),
    })
}

fn show_task(task: &Task) {
    let (icon, style) = ui::task_style(task.status);
    say!(
        "{} {}  {}",
        paint(style, icon),
        paint(BOLD, &task.id),
        task.title
    );
    let line = |name: &str, value: String| {
        if !value.is_empty() {
            say!("  {:<13}{value}", name);
        }
    };
    for name in [
        "status",
        "kind",
        "agent",
        "model",
        "lane",
        "depends_on",
        "after",
        "waits_for",
        "changelist",
        "minutes",
        "attempts",
    ] {
        line(name, task_field(task, name).unwrap_or_default());
    }
    for name in ["details", "acceptance", "result", "last_failure", "handoff"] {
        let text = task_field(task, name).unwrap_or_default();
        if !text.trim().is_empty() {
            say!("\n  {}", paint(BOLD, name));
            for l in text.lines() {
                say!("    {l}");
            }
        }
    }
}

/// The open tasks in the order they run, one line each.
fn task_order(tasks: &[Task], from: Option<&str>, limit: Option<usize>, json: bool) -> Result<()> {
    let mut open: Vec<&Task> = tasks.iter().filter(|t| store::is_waiting(t)).collect();
    open.sort_by_key(|t| (t.status != Status::Active, !t.priority));
    let start = match from {
        Some(id) => open
            .iter()
            .position(|t| t.id.eq_ignore_ascii_case(id.trim()))
            .with_context(|| format!("task '{id}' is not open"))?,
        None => 0,
    };
    let shown: Vec<&Task> = open
        .into_iter()
        .skip(start)
        .take(limit.unwrap_or(usize::MAX))
        .collect();
    if json {
        let rows: Vec<_> = shown
            .iter()
            .map(|t| {
                serde_json::json!({
                    "id": t.id,
                    "status": status_name(t.status),
                    "model": t.model,
                    "title": ui::clip(&t.title, 60),
                    "depends_on": t.depends_on,
                })
            })
            .collect();
        say!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    for t in shown {
        let after = if t.depends_on.is_empty() {
            String::new()
        } else {
            format!(" after {}", t.depends_on.join(","))
        };
        say!(
            "{}\t{}\t{}\t{}{after}",
            t.id,
            status_name(t.status),
            t.model.as_deref().unwrap_or("-"),
            ui::clip(&t.title, 60)
        );
    }
    Ok(())
}

fn wait(home: &Home, id: &str, timeout: Option<&str>, job: TaskJob) -> Result<()> {
    let dir = resolve_job(home, job.job)?;
    let queue = dir.queue();
    let limit = timeout.map(parse_age).transpose()?;
    let started = std::time::Instant::now();
    loop {
        let task = queue.get(id)?;
        let finished = matches!(
            task.status,
            Status::Done | Status::Blocked | Status::Cancelled
        );
        if finished {
            say!(
                "{} {}: {}",
                task.id,
                status_name(task.status),
                first_line(&task.result)
            );
            if task.status == Status::Done {
                return Ok(());
            }
            std::process::exit(2);
        }
        if !dir.is_running() {
            bail!(
                "task {} is {}, and no worker runs",
                task.id,
                status_name(task.status)
            );
        }
        if limit.is_some_and(|l| started.elapsed().as_secs() >= l) {
            say!(
                "{} is still {} after {}",
                task.id,
                status_name(task.status),
                timeout.unwrap_or_default()
            );
            std::process::exit(3);
        }
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
}

fn p4(command: P4Command) -> Result<()> {
    if let P4Command::Hook = command {
        p4_hook();
        return Ok(());
    }
    let workspace = hook::current()?;
    let full = |path: &PathBuf| std::path::absolute(path);
    let mut refused = Vec::new();
    let mut run = |path: &Path, answer: Result<Answer>| -> Result<()> {
        match answer? {
            Answer::Done => say!("{}", ui::ok(path.display())),
            Answer::Refused(why) => refused.push(why),
        }
        Ok(())
    };
    match command {
        P4Command::Edit { files } => {
            for file in files {
                let file = full(&file)?;
                // A server that cannot be asked is `before_write`'s matter.
                let answer = match workspace.state(&file) {
                    Ok(State::Untracked) if !workspace.is_offline()? => {
                        Ok(Answer::Refused(format!(
                            "{} is not in Perforce: make it, then run `autopilot p4 add`",
                            file.display()
                        )))
                    }
                    _ => workspace.before_write(&file),
                };
                run(&file, answer)?;
            }
        }
        P4Command::Add { files } => {
            for file in files {
                let file = full(&file)?;
                run(&file, workspace.add(&file))?;
            }
        }
        P4Command::Delete { files } => {
            for file in files {
                let file = full(&file)?;
                run(&file, workspace.delete(&file))?;
            }
        }
        P4Command::Move { from, to } => {
            let (from, to) = (full(&from)?, full(&to)?);
            run(&to, workspace.rename(&from, &to))?;
        }
        P4Command::Claim { why, files } => {
            let journal = hook::journal_file().context("this session has no task changelist")?;
            for file in files {
                let file = full(&file)?;
                check::claim(&workspace, &journal, &file, &why)?;
                say!("{}", ui::ok(format!("claimed {}", file.display())));
            }
        }
        P4Command::Disclaim { why, files } => {
            let journal = hook::journal_file().context("this session has no task changelist")?;
            for file in files {
                let file = full(&file)?;
                check::disclaim(&journal, &file, &why)?;
                say!("{}", ui::ok(format!("disclaimed {}", file.display())));
            }
        }
        P4Command::Hook => {}
    }
    if !refused.is_empty() {
        bail!("{}", refused.join("\n"));
    }
    Ok(())
}

/// A hook refuses with exit code 2. So does everything that goes wrong here.
fn p4_hook() {
    let mut input = String::new();
    let reply = std::io::stdin()
        .read_to_string(&mut input)
        .map_err(anyhow::Error::from)
        .and_then(|_| hook::answer(&input));
    let complaint = match reply {
        Ok(Reply::Allow) => return,
        Ok(Reply::Deny(why)) => {
            say!(
                "{}",
                serde_json::json!({ "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "deny",
                    "permissionDecisionReason": why,
                }})
            );
            return;
        }
        Ok(Reply::Complain(why)) => why,
        Err(error) => format!("autopilot could not check this call, so it is refused: {error:#}"),
    };
    anstream::eprintln!("{complaint}");
    std::process::exit(2);
}

fn config(home: &Home, command: ConfigCommand) -> Result<()> {
    let (key, value, in_project) = match command {
        ConfigCommand::Show => {
            let project = current_project(home)?;
            let mut config = Config::for_project(home, &project)?;
            for url in [
                &mut config.notify.teams_webhook,
                &mut config.notify.slack_webhook,
                &mut config.notify.ntfy_url,
                &mut config.notify.ntfy_token,
            ] {
                if url.is_some() {
                    *url = Some("(set, hidden)".into());
                }
            }
            if config.claude_api.key.is_some() {
                config.claude_api.key = Some("(set, hidden)".into());
            }
            let choices = config
                .bots
                .default
                .iter_mut()
                .chain(config.bots.projects.values_mut());
            for storage in choices.filter_map(|choice| choice.storage.as_mut()) {
                if storage.key.is_some() {
                    storage.key = Some("(set, hidden)".into());
                }
            }
            for found in config.bots.list.values_mut() {
                let key = found.storage.as_mut().map(|storage| &mut storage.key);
                for secret in std::iter::once(&mut found.secret).chain(key) {
                    if secret.is_some() {
                        *secret = Some("(set, hidden)".into());
                    }
                }
            }
            say!(
                "{}",
                paint(DIM, format!("# {}", home.config_file().display()))
            );
            if project.config_file().is_file() && !project.is_home(home) {
                let over = format!("# with {} over it", project.config_file().display());
                say!("{}", paint(DIM, over));
            }
            for line in toml::to_string_pretty(&config)?.lines() {
                match line.split_once(" = ") {
                    Some((key, value)) => say!("{} = {value}", paint(CYAN, key)),
                    None => say!("{}", paint(HEADING, line)),
                }
            }
            return Ok(());
        }
        ConfigCommand::Set {
            key,
            value,
            project,
        } => {
            refuse_inside_session("change the settings")?;
            let value = if value == "-" {
                anstream::eprintln!("Paste the value and press Enter:");
                let mut line = String::new();
                std::io::stdin().lock().read_line(&mut line)?;
                line.trim().to_string()
            } else {
                value
            };
            if value.is_empty() {
                bail!("the value is empty");
            }
            (key, Some(value), project)
        }
        ConfigCommand::Unset { key, project } => {
            refuse_inside_session("change the settings")?;
            (key, None, project)
        }
    };
    // The permissions of one project's session are kept in your own file: a project's file cannot set
    // them.
    let path = if key == "session-permissions" && in_project {
        let _guard = store::lock(&home.root().join("config.lock"))?;
        let mut config = Config::load(home)?;
        let folder = current_project(home)?.folder().to_path_buf();
        config
            .session
            .set_folder(&folder, permissions(value.as_deref())?);
        config.save(home)?;
        home.config_file()
    } else if in_project {
        if key == "auto-update" || key.starts_with("claude-api-") {
            bail!("{key} is only in your own settings: leave out --project");
        }
        let project = current_project(home)?;
        if project.is_home(home) {
            bail!("this folder has no project settings of its own");
        }
        project.ensure(home)?;
        // Checks the value as for your own file, then writes only this key.
        let mut checked = Config::for_project(home, &project)?;
        set_value(&mut checked, &key, value.clone())?;
        project.write_setting(&key, value.is_some().then_some(&checked))?;
        project.config_file()
    } else {
        let _guard = store::lock(&home.root().join("config.lock"))?;
        let mut config = Config::load(home)?;
        set_value(&mut config, &key, value)?;
        config.save(home)?;
        home.config_file()
    };
    say!("{}", ui::ok(format!("Saved {}.", path.display())));
    Ok(())
}

fn permissions(value: Option<&str>) -> Result<Option<Permissions>> {
    Ok(match value {
        None => None,
        Some("usual") => Some(Permissions::Usual),
        Some("auto") => Some(Permissions::Auto),
        Some("skip") => Some(Permissions::Skip),
        Some(_) => bail!("session-permissions is usual, auto or skip"),
    })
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
        // A self-hosted ntfy server can be plain http on a private network.
        "ntfy-url" => {
            if value.as_deref().is_some_and(|v| {
                let rest = v
                    .strip_prefix("https://")
                    .or_else(|| v.strip_prefix("http://"));
                !rest.is_some_and(|r| r.trim_end_matches('/').contains('/'))
            }) {
                bail!("give the topic URL, such as https://ntfy.sh/your-topic");
            }
            config.notify.ntfy_url = value;
        }
        "ntfy-token" => config.notify.ntfy_token = value,
        // One source of the key: setting one removes the other.
        "claude-api-key" => {
            config.claude_api = store::ClaudeApi {
                key: value,
                key_command: None,
            }
        }
        "claude-api-key-command" => {
            config.claude_api = store::ClaudeApi {
                key: None,
                key_command: value,
            }
        }
        "session-permissions" => config.session.permissions = permissions(value.as_deref())?,
        "temp-dir" => config.temp_dir = value,
        "notify-command" => config.notify.command = value,
        "picture-dir" => config.notify.picture_dir = value,
        "auto-decide" => {
            config.auto_decide = match value.as_deref() {
                None => None,
                Some("true") => Some(true),
                Some("false") => Some(false),
                Some(_) => bail!("auto-decide is true or false"),
            }
        }
        "low-priority" => {
            config.low_priority = match value.as_deref() {
                None | Some("false") => false,
                Some("true") => true,
                Some(_) => bail!("low-priority is true or false"),
            }
        }
        "state-dir" => config.state_dir = value,
        "perforce" => {
            config.perforce = match value.as_deref() {
                None => None,
                Some("off") => Some(Delivery::Off),
                Some("changelist") => Some(Delivery::Changelist),
                Some("submit") => Some(Delivery::Submit),
                Some(_) => bail!("perforce is off, changelist or submit"),
            }
        }
        "worktree-dir" => config.worktree_dir = value,
        "fallback-agents" => {
            let names: Vec<String> = value
                .unwrap_or_default()
                .split(',')
                .map(|name| name.trim().to_string())
                .filter(|name| !name.is_empty())
                .collect();
            for name in &names {
                agents::find(config, name)?;
            }
            config.fallback_agents = names;
        }
        "keep-sessions" | "log-days" | "job-days" | "max-transcript-mb" | "notes-max-kb"
        | "temp-days" => {
            let defaults = store::CleanupConfig::default();
            let number: Option<u64> = match value {
                Some(value) => Some(
                    value
                        .parse()
                        .context("give a whole number (0 turns it off)")?,
                ),
                None => None,
            };
            let rules = &mut config.cleanup;
            match key {
                "keep-sessions" => {
                    rules.keep_sessions = number.map_or(defaults.keep_sessions, |n| n as usize)
                }
                "log-days" => rules.log_days = number.unwrap_or(defaults.log_days),
                "job-days" => rules.job_days = number.unwrap_or(defaults.job_days),
                "notes-max-kb" => rules.notes_max_kb = number.unwrap_or(defaults.notes_max_kb),
                "temp-days" => rules.temp_days = number.unwrap_or(defaults.temp_days),
                _ => rules.max_transcript_mb = number.unwrap_or(defaults.max_transcript_mb),
            }
        }
        "orchestrator" => {
            if let Some(value) = &value {
                check_orchestrator(config, value)?;
            }
            config.orchestrator = value;
        }
        "default-agent" => {
            if let Some(name) = &value {
                agents::find(config, name)?;
            }
            config.default_agent = value;
        }
        "auto-update" => {
            config.auto_update = match value.as_deref() {
                None | Some("false") => false,
                Some("true") => true,
                Some(_) => bail!("auto-update is true or false"),
            }
        }
        "desktop-notifications" => {
            config.notify.desktop = match value.as_deref() {
                None | Some("true") => true,
                Some("false") => false,
                Some(_) => bail!("desktop-notifications is true or false"),
            }
        }
        "heartbeat-minutes" => {
            config.notify.heartbeat_minutes = match value {
                Some(value) => value.parse().context("give a number of minutes")?,
                None => store::NotifyConfig::default().heartbeat_minutes,
            }
        }
        _ => bail!("unknown setting '{key}' (see `autopilot config set --help`)"),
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
        say!("No agent CLI found. Name one, for example: autopilot integrate claude");
    }
    let mut failures = 0;
    for agent in selected {
        let outcome = if args.uninstall {
            integrate::uninstall(&agent, &user_home, args.force)
        } else {
            integrate::install(&agent, &user_home, &program, args.force)
        };
        match outcome {
            Ok(Outcome::Written(path)) => say!(
                "{}",
                ui::ok(format!(
                    "{}: installed {}  {}{}",
                    paint(BOLD, &agent.name),
                    path.display(),
                    paint(
                        DIM,
                        format!("(run it with {}; restart open sessions)", agent.invoke)
                    ),
                    if agent.tested { "" } else { "  [experimental]" }
                ))
            ),
            Ok(Outcome::Removed(path)) => say!(
                "{}",
                ui::ok(format!("{}: removed {}", agent.name, path.display()))
            ),
            Ok(Outcome::NotInstalled) => {
                if named {
                    say!("{}: nothing to remove", agent.name);
                }
            }
            Err(error) => {
                failures += 1;
                anstream::eprintln!("{}", ui::fail(format!("{}: {error:#}", agent.name)));
            }
        }
    }
    if failures > 0 {
        bail!("{failures} skill(s) could not be changed");
    }
    Ok(())
}

fn doctor(home: &Home) -> Result<()> {
    say!("{} {}", paint(BOLD, "autopilot"), env!("CARGO_PKG_VERSION"));
    say!("{} {}", paint(DIM, "home"), home.root().display());
    let project = current_project(home)?;
    if project.data().is_dir() && !project.is_home(home) {
        say!("{} {}", paint(DIM, "project"), project.data().display());
    }
    let config = current_config(home)?;
    let user_home = store::user_home()?;
    let limits = SharedLimits::new(home).active()?;
    let queues = links::all(home)?;
    if !queues.is_empty() {
        say!("\n{}", paint(HEADING, "LINKED QUEUES"));
        for (name, queue) in queues {
            let state = if queue.path.is_dir() {
                String::new()
            } else {
                paint(DIM, "  the folder is not there: `autopilot link remove`")
            };
            say!(
                "  {} {}{state}",
                ui::column(&name, 10),
                queue.path.display()
            );
        }
    }
    say!("\n{}", paint(HEADING, "AGENTS"));
    for agent in agents::all(&config)?.into_values() {
        let note = if agent.tested {
            String::new()
        } else {
            paint(DIM, " [experimental]")
        };
        let name = ui::column(&agent.name, 10);
        let Some(program) = agent.program() else {
            say!(
                "  {} {} {}{note}",
                paint(DIM, "-"),
                name,
                paint(DIM, "not found")
            );
            let folders =
                std::env::var_os("PATH").map_or(0, |path| std::env::split_paths(&path).count());
            say!(
                "      {}",
                paint(
                    DIM,
                    format!(
                        "looked for {} in the {folders} folders of PATH. If it is installed, this terminal may hold an older PATH: open a new one",
                        agent.commands.join(" or ")
                    )
                )
            );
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
            });
        let mark = match &version {
            Some(_) => paint(ui::GREEN, "✓"),
            None => paint(ui::YELLOW, "!"),
        };
        let skill = match integrate::skill_file(&agent, &user_home) {
            Some(path) if path.exists() => paint(ui::GREEN, "skill installed"),
            Some(_) => paint(ui::YELLOW, "skill not installed"),
            None => paint(DIM, "no skill folder"),
        };
        let limited = match limits.get(&agent.name) {
            Some(limit) => paint(
                ui::YELLOW,
                format!(" · at its limit until {}", limit.until.format("%H:%M")),
            ),
            None => String::new(),
        };
        say!(
            "  {mark} {} {}  {skill}{limited}{note}",
            paint(BOLD, name),
            ui::column(version.as_deref().unwrap_or("--version failed"), 24)
        );
        say!("      {}", paint(DIM, program.display()));
        if integrate::skill_file(&agent, &user_home).is_some_and(|path| !path.exists()) {
            say!(
                "      {}",
                paint(
                    DIM,
                    format!("install its skill: autopilot integrate {}", agent.name)
                )
            );
        }
    }
    say!("\n{}", paint(HEADING, "SETTINGS"));
    let notifier = Notifier::from_config(&config, project.folder());
    for problem in notifier.problems() {
        say!("  {}", ui::warn(problem));
    }
    let mut channels = notifier.channels();
    // The command itself is not shown: it can hold a secret.
    if config.notify.command.is_some() {
        channels.push("your notify command");
    }
    if channels.is_empty() {
        say!(
            "  {}",
            ui::warn(
                "notes are off (`autopilot config set teams-webhook -`, `slack-webhook -`, `ntfy-url -` or `notify-command <command>`, or `autopilot bot add`)"
            )
        );
    } else {
        say!(
            "  {}",
            ui::ok(format!(
                "notes go to {} (test with `autopilot notify test`)",
                channels.join(", ")
            ))
        );
    }
    let fallback = if config.fallback_agents.is_empty() {
        "none: at a usage limit, work waits unless the job names a fallback".to_string()
    } else {
        config.fallback_agents.join(", ")
    };
    say!("  {} {fallback}", paint(DIM, "fallback agents:"));
    if let Some(lead) = &config.orchestrator {
        say!("  {} {lead}", paint(DIM, "orchestrator:"));
    }
    say!(
        "  {} {}",
        paint(DIM, "auto-decide:"),
        if config.auto_decide.unwrap_or(true) {
            "on: blocked tasks go to another model before a job asks you"
        } else {
            "off: a job with blocked tasks waits for you"
        }
    );
    if config.claude_api.is_set() {
        say!(
            "  {} claude-api (your API key) runs before claude",
            paint(DIM, "claude:")
        );
    }
    Ok(())
}

fn notify_test(home: &Home, pictures: &[PathBuf]) -> Result<()> {
    let config = current_config(home)?;
    let notifier = Notifier::from_config(&config, current_project(home)?.folder());
    if !notifier.is_configured() && config.notify.command.is_none() {
        bail!(
            "no channel is set (`autopilot config set teams-webhook -`, `slack-webhook -`, `ntfy-url -` or `notify-command <command>`, or `autopilot bot add`)"
        );
    }
    if !pictures.is_empty() && !notifier.takes_pictures() {
        bail!("no bot of this project takes pictures (see `autopilot bot add --storage-account`)");
    }
    if let Some(missing) = pictures.iter().find(|picture| !picture.is_file()) {
        bail!("there is no file {}", missing.display());
    }
    let note = Note {
        level: Level::Info,
        title: "autopilot test note".into(),
        lines: vec!["Notes reach this channel.".into()],
    };
    if config.notify.command.is_some() {
        let scratch = home.root().join("notify-test");
        std::fs::create_dir_all(&scratch)?;
        crate::notify_command::send(
            &crate::notify_command::Call {
                config: &config.notify,
                folder: &std::env::current_dir()?,
                scratch: &scratch,
                pictures: None,
                sent: &scratch.join("sent.json"),
                who: notifier.who(),
            },
            &note,
        )?;
        say!("{}", ui::ok("command: accepted"));
    }
    let results = notifier.send_with(&note, pictures);
    let mut failed = false;
    for (channel, result) in results {
        match result {
            Ok(()) => say!("{}", ui::ok(format!("{}: accepted", channel.name()))),
            Err(error) => {
                failed = true;
                say!("{}", ui::fail(format!("{}: {error}", channel.name())));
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
