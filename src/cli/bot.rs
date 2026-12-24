//! `bot`: chat bots for notes. A bot is set up once, in your own settings, and every project can share
//! it. A project can also have another channel, another bot or none. That choice is kept in your own
//! settings too: a project's file must not send notes anywhere.

use super::{current_project, refuse_inside_session};
use crate::bot::{self, Sender};
use crate::say;
use crate::store::{
    self, BOT_VARIABLES, Bot, BotChoice, BotKind, Config, Home, NO_BOT, SetupRecord, Storage,
};
use crate::{teams_app, ui};
use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

/// The setup of a bot for a project, to keep in the project and share. It has no secret: the commands in
/// it get them (`sops decrypt ...`), and `{folder}` stands for the project folder of whoever imports it.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Setup {
    bot: SetupBot,
    project: SetupProject,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupBot {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    tenant: Option<String>,
    #[serde(default)]
    app_id: Option<String>,
    #[serde(default)]
    service_url: Option<String>,
    #[serde(default)]
    login_url: Option<String>,
    secret_command: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupProject {
    channel: String,
    #[serde(default)]
    storage: Option<SetupStorage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SetupStorage {
    account: String,
    container: String,
    key_command: String,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    link_days: Option<u32>,
}

/// A command that autopilot will run: one line, and not a page.
fn check_command(what: &str, line: &str) -> Result<()> {
    if line.trim().is_empty() || line.contains(['\n', '\r']) || line.len() > 2000 {
        bail!("the command for {what} is empty, has more than one line or is too long");
    }
    Ok(())
}

/// Reads and checks a shared setup. Nothing is run. Returns the bot and the choice for the project.
fn setup_from(text: &str, folder: &Path) -> Result<(Bot, BotChoice)> {
    let setup: Setup = serde_json::from_str(text)
        .map_err(|error| anyhow::anyhow!("the setup file is not valid: {error}"))?;
    let (bot, project) = (setup.bot, setup.project);
    bot::check_name(&bot.name)?;
    let kind = match bot.kind.as_str() {
        "teams" => BotKind::Teams,
        "slack" => BotKind::Slack,
        _ => bail!("the type of the bot is teams or slack"),
    };
    if kind == BotKind::Slack
        && (bot.tenant.is_some()
            || bot.app_id.is_some()
            || bot.login_url.is_some()
            || project.storage.is_some())
    {
        bail!("tenant, app_id, login_url and storage are for Teams bots");
    }
    for url in [&bot.service_url, &bot.login_url].into_iter().flatten() {
        bot::check_url(url)?;
    }
    let here = folder.display().to_string();
    let filled = |line: &str| line.replace("{folder}", &here);
    check_command("the secret", &bot.secret_command)?;
    let channel = bot::channel(kind, &project.channel)?;
    let storage = match project.storage {
        Some(storage) => {
            bot::check_storage_name(&storage.account)?;
            bot::check_storage_name(&storage.container)?;
            check_command("the storage key", &storage.key_command)?;
            if let Some(url) = &storage.url {
                bot::check_url(url)?;
            }
            let days = storage.link_days.unwrap_or_else(Storage::usual_link_days);
            if !(1..=3650).contains(&days) {
                bail!("link_days is 1 to 3650");
            }
            Some(Storage {
                account: storage.account,
                container: storage.container,
                key: None,
                key_env: None,
                key_command: Some(filled(&storage.key_command)),
                url: storage.url,
                link_days: days,
            })
        }
        None => None,
    };
    let new = Bot {
        kind,
        channel: None,
        secret: None,
        secret_env: None,
        secret_command: Some(filled(&bot.secret_command)),
        tenant: bot.tenant,
        app_id: bot.app_id,
        service_url: bot.service_url,
        login_url: bot.login_url,
        storage: None,
    };
    // It must be a bot that can send: nothing is run to find out, the command works where the worker runs.
    let mut checked = new.clone();
    checked.secret_command = None;
    checked.secret = Some("set elsewhere".into());
    Sender::new(&checked, Some(&channel))
        .map_err(|error| anyhow::anyhow!("bot '{}' cannot be used: {error:#}", bot.name))?;
    let choice = BotChoice {
        bot: bot.name,
        channel: Some(channel),
        storage,
    };
    Ok((new, choice))
}

/// The file of the shared setup of a project, in the project folder.
pub const SETUP_FILE: &str = "autopilot-bot.json";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A setup file that is read and checked, and what it would set.
struct Prepared {
    folder: PathBuf,
    hash: String,
    bot: Bot,
    choice: BotChoice,
}

fn prepare(folder: &Path, file: &Path) -> Result<Prepared> {
    let bytes = std::fs::read(file).with_context(|| format!("cannot read {}", file.display()))?;
    if bytes.len() > 64 * 1024 {
        bail!("{} is too big for a setup file", file.display());
    }
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow::anyhow!("{} is not text", file.display()))?;
    // A Windows editor can put a byte order mark first.
    let (bot, choice) = setup_from(text.trim_start_matches('\u{feff}'), folder)?;
    Ok(Prepared {
        folder: folder.to_path_buf(),
        hash: hex(&Sha256::digest(&bytes)),
        bot,
        choice,
    })
}

/// Says what a setup would do, with the commands that autopilot would run.
fn describe(prepared: &Prepared, replaces: bool) {
    say!(
        "This sets up the bot {} for {}{}:",
        prepared.choice.bot,
        prepared.folder.display(),
        if replaces {
            ", and replaces the bot of that name"
        } else {
            ""
        }
    );
    say!(
        "  channel: {}",
        prepared.choice.channel.as_deref().unwrap_or_default()
    );
    if let Some(storage) = &prepared.choice.storage {
        say!(
            "  pictures: {}/{}, links work {} days",
            storage.account,
            storage.container,
            storage.link_days
        );
    }
    say!("  To get its secrets, autopilot runs these commands where the worker runs:");
    say!(
        "    {}",
        prepared.bot.secret_command.as_deref().unwrap_or_default()
    );
    if let Some(command) = prepared
        .choice
        .storage
        .as_ref()
        .and_then(|storage| storage.key_command.as_deref())
    {
        say!("    {command}");
    }
}

fn confirm() -> Result<bool> {
    anstream::eprint!("Only continue if you trust this file. Continue? [y/N] ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

/// Sets the bot and the choice for the project, and notes what the user said about this file.
fn apply(home: &Home, prepared: &Prepared, approved: bool) -> Result<()> {
    let _guard = store::lock(&home.root().join("config.lock"))?;
    let mut config = Config::load(home)?;
    if approved {
        config
            .bots
            .list
            .insert(prepared.choice.bot.clone(), prepared.bot.clone());
        config
            .bots
            .set_folder(&prepared.folder, Some(prepared.choice.clone()));
    }
    config.bots.set_setup(
        &prepared.folder,
        SetupRecord {
            hash: prepared.hash.clone(),
            approved,
        },
    );
    config.save(home)
}

fn import(home: &Home, file: &Path, yes: bool) -> Result<()> {
    let folder = current_project(home)?.folder().to_path_buf();
    let prepared = prepare(&folder, file)?;
    let config = Config::load(home)?;
    describe(
        &prepared,
        config.bots.list.contains_key(&prepared.choice.bot),
    );
    if !yes {
        if !std::io::stdin().is_terminal() {
            bail!(
                "to import without being asked, read the commands above and add --yes: they run on your computer"
            );
        }
        if !confirm()? {
            bail!("nothing was changed");
        }
    }
    apply(home, &prepared, true)?;
    say!(
        "{}",
        ui::ok(format!(
            "The bot {} is set up for this project.",
            prepared.choice.bot
        ))
    );
    say!(
        "  Check it with `autopilot notify test`. It needs sops, and a sign-in that opens the secrets."
    );
    Ok(())
}

/// When autopilot is set up in a project that has a setup file for its bot: sets the bot up, as the user
/// agrees. A file that arrives with a clone makes autopilot run its commands, so the user reads them and
/// says yes once. The file's hash is kept: a changed file is asked about again, a turned down one is not.
/// Without a terminal nothing is set up, and a line says how to. It never fails the caller.
pub(super) fn offer_setup(home: &Home, folder: &Path) {
    if std::env::var_os("AUTOPILOT_SESSION").is_some() {
        return;
    }
    let file = folder.join(SETUP_FILE);
    if !file.is_file() {
        return;
    }
    if let Err(error) = offer(home, folder, &file) {
        say!(
            "{}",
            ui::warn(format!(
                "The bot setup file {SETUP_FILE} was not used: {error:#}"
            ))
        );
    }
}

fn offer(home: &Home, folder: &Path, file: &Path) -> Result<()> {
    let prepared = prepare(folder, file)?;
    let config = Config::load(home)?;
    match config.bots.setup_for(folder) {
        Some(known) if known.hash == prepared.hash && known.approved => {
            // Approved before: keep the settings as the file says, without asking.
            let same = config.bots.list.get(&prepared.choice.bot) == Some(&prepared.bot)
                && config.bots.choice(folder) == Some(&prepared.choice);
            if !same {
                apply(home, &prepared, true)?;
                say!(
                    "{}",
                    ui::ok(format!(
                        "Set up the bot {} for this project from {SETUP_FILE} (you approved this file before).",
                        prepared.choice.bot
                    ))
                );
            }
            return Ok(());
        }
        Some(known) if known.hash == prepared.hash => return Ok(()),
        _ => {}
    }
    if !std::io::stdin().is_terminal() {
        say!(
            "A bot setup file ({SETUP_FILE}) is here. Run `autopilot bot import {SETUP_FILE}` in a terminal to read it and use it."
        );
        return Ok(());
    }
    say!("This project has a bot setup file ({SETUP_FILE}).");
    describe(
        &prepared,
        config.bots.list.contains_key(&prepared.choice.bot),
    );
    if confirm()? {
        apply(home, &prepared, true)?;
        say!(
            "{}",
            ui::ok(format!(
                "The bot {} is set up for this project. Check it with `autopilot notify test`.",
                prepared.choice.bot
            ))
        );
    } else {
        apply(home, &prepared, false)?;
        say!(
            "Not set up. `autopilot bot import {SETUP_FILE}` asks again, and so does a changed file."
        );
    }
    Ok(())
}

#[derive(Subcommand)]
pub(super) enum BotCommand {
    /// Set up a bot, or replace the one of this name. Its secret is read from standard input
    Add(Box<AddArgs>),
    /// Show the bots and where each one is used
    List,
    /// Choose the bot of every project, or with --project of this one. `none` turns bots off
    Use {
        /// A bot's name, or `none`
        name: String,
        /// Another channel than the bot's own
        #[arg(long)]
        channel: Option<String>,
        /// For this project only
        #[arg(long)]
        project: bool,
        #[command(flatten)]
        storage: Box<StorageArgs>,
    },
    /// Take a choice back. A project then uses the default bot again
    Unset {
        /// The choice of this project, not the default
        #[arg(long)]
        project: bool,
    },
    /// Delete a bot that is used nowhere
    Remove { name: String },
    /// Set up a bot and its choice for this project from a file that the project shares
    Import {
        /// A JSON file with the bot, the channel and, for Teams, the storage of the pictures. It holds no
        /// secret, only the commands that get them
        file: PathBuf,
        /// Do not ask. Only after you have read the commands that the file makes autopilot run
        #[arg(long)]
        yes: bool,
    },
    /// Make the app file of a Teams bot, with the autopilot logo, to upload to Teams
    TeamsApp {
        name: String,
        /// Default: autopilot-teams-<name>.zip in this folder
        #[arg(long)]
        out: Option<PathBuf>,
        /// The app's version. Raise it to update an app that Teams has
        #[arg(long, default_value = "1.0.0")]
        version: String,
        /// Who made the app, as Teams shows it
        #[arg(long)]
        developer: Option<String>,
        /// The address of the developer's website. Also the default for the next two
        #[arg(long, value_name = "URL")]
        website: Option<String>,
        #[arg(long, value_name = "URL")]
        privacy_url: Option<String>,
        #[arg(long, value_name = "URL")]
        terms_url: Option<String>,
    },
}

/// What the options of `teams-app` say about the developer. Teams wants https addresses.
fn developer(args: &[Option<String>; 4]) -> Result<teams_app::Developer> {
    let [name, website, privacy, terms] = args;
    let mut developer = teams_app::Developer::default();
    if let Some(name) = name {
        developer.name.clone_from(name);
    }
    if let Some(website) = website {
        developer.website.clone_from(website);
        developer.privacy.clone_from(website);
        developer.terms.clone_from(website);
    }
    if let Some(privacy) = privacy {
        developer.privacy.clone_from(privacy);
    }
    if let Some(terms) = terms {
        developer.terms.clone_from(terms);
    }
    for url in [&developer.website, &developer.privacy, &developer.terms] {
        if !url.starts_with("https://") {
            bail!("Teams wants https addresses for the developer");
        }
    }
    Ok(developer)
}

fn teams_app(
    home: &Home,
    name: &str,
    out: Option<PathBuf>,
    version: &str,
    developer: &teams_app::Developer,
) -> Result<()> {
    let config = Config::load(home)?;
    let found = config
        .bots
        .list
        .get(name)
        .with_context(|| format!("there is no bot '{name}' (see `autopilot bot list`)"))?;
    let (BotKind::Teams, Some(app_id)) = (found.kind, &found.app_id) else {
        bail!("only a Teams bot with an app id has a Teams app");
    };
    let out = out.unwrap_or_else(|| PathBuf::from(format!("autopilot-teams-{name}.zip")));
    // A file that is there may be an app that somebody changed by hand.
    let mut file = std::fs::File::create_new(&out)
        .with_context(|| format!("cannot create {}", out.display()))?;
    file.write_all(&teams_app::package(app_id, developer, version)?)?;
    say!("{}", ui::ok(format!("Made {}.", out.display())));
    say!(
        "  In Teams: Apps, Manage your apps, Upload an app. Then add it to each team that gets notes."
    );
    Ok(())
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Type {
    /// An Azure Bot in Microsoft Teams
    Teams,
    /// A Slack app
    Slack,
}

#[derive(Args, Clone)]
pub(super) struct StorageArgs {
    /// Teams: the Azure storage account for the pictures of notes. Its key is asked for, after any
    /// other secret
    #[arg(long, value_name = "ACCOUNT", requires = "storage_container")]
    storage_account: Option<String>,
    /// Teams: a private container of that account
    #[arg(long, value_name = "CONTAINER", requires = "storage_account")]
    storage_container: Option<String>,
    /// Keep the storage key in this environment variable. Its name starts with AUTOPILOT_BOT_
    #[arg(long, value_name = "VARIABLE", requires = "storage_account")]
    storage_key_env: Option<String>,
    /// Get the storage key from the output of this command, such as `sops decrypt --extract ...`
    #[arg(
        long,
        value_name = "COMMAND",
        requires = "storage_account",
        conflicts_with = "storage_key_env"
    )]
    storage_key_command: Option<String>,
    /// The address of the blob service, instead of the account's public one
    #[arg(long, value_name = "URL", requires = "storage_account")]
    storage_url: Option<String>,
    /// How many days the link to a picture works
    #[arg(long, value_name = "DAYS", requires = "storage_account", value_parser = clap::value_parser!(u32).range(1..=3650))]
    link_days: Option<u32>,
}

impl StorageArgs {
    /// Checks the options. `key` is `None` when an environment variable holds it.
    fn built(self, key: Option<String>) -> Result<Option<Storage>> {
        let (Some(account), Some(container)) = (self.storage_account, self.storage_container)
        else {
            return Ok(None);
        };
        bot::check_storage_name(&account)?;
        bot::check_storage_name(&container)?;
        if let Some(url) = &self.storage_url {
            bot::check_url(url)?;
        }
        if let Some(variable) = &self.storage_key_env
            && !variable.starts_with(BOT_VARIABLES)
        {
            bail!("the name of the variable starts with {BOT_VARIABLES}");
        }
        Ok(Some(Storage {
            account,
            container,
            key,
            key_env: self.storage_key_env,
            key_command: self.storage_key_command,
            url: self.storage_url,
            link_days: self.link_days.unwrap_or_else(Storage::usual_link_days),
        }))
    }

    fn asks_for_a_key(&self) -> bool {
        self.storage_account.is_some()
            && self.storage_key_env.is_none()
            && self.storage_key_command.is_none()
    }
}

#[derive(Args, Clone)]
pub(super) struct AddArgs {
    /// Your name for the bot
    name: String,
    #[arg(long = "type", value_name = "TYPE")]
    kind: Type,
    /// Teams: a channel id or link. Slack: a channel id or name. A choice of the bot can name another
    #[arg(long)]
    channel: Option<String>,
    /// Teams: the directory (tenant) id
    #[arg(long, required_if_eq("kind", "teams"))]
    tenant: Option<String>,
    /// Teams: the bot's application (client) id
    #[arg(long, required_if_eq("kind", "teams"))]
    app_id: Option<String>,
    /// Keep the secret in this environment variable, not in your settings. Its name starts with
    /// AUTOPILOT_BOT_
    #[arg(long, value_name = "VARIABLE")]
    secret_env: Option<String>,
    /// Get the secret from the output of this command, such as `sops decrypt --extract ...`. It is run
    /// where the worker runs
    #[arg(long, value_name = "COMMAND", conflicts_with = "secret_env")]
    secret_command: Option<String>,
    /// Where messages are sent, instead of the public service
    #[arg(long, value_name = "URL")]
    service_url: Option<String>,
    /// Teams: where the bot signs in, instead of the public service
    #[arg(long, value_name = "URL")]
    login_url: Option<String>,
    #[command(flatten)]
    storage: StorageArgs,
}

/// A secret or key is `None` when an environment variable holds it.
fn built(args: AddArgs, secret: Option<String>, key: Option<String>) -> Result<(String, Bot)> {
    let kind = match args.kind {
        Type::Teams => BotKind::Teams,
        Type::Slack => BotKind::Slack,
    };
    if kind == BotKind::Slack
        && (args.tenant.is_some()
            || args.app_id.is_some()
            || args.login_url.is_some()
            || args.storage.storage_account.is_some())
    {
        bail!("--tenant, --app-id, --login-url and the storage options are for Teams bots");
    }
    for url in [&args.service_url, &args.login_url].into_iter().flatten() {
        bot::check_url(url)?;
    }
    let storage = args.storage.built(key)?;
    let channel = args
        .channel
        .map(|given| bot::channel(kind, &given))
        .transpose()?;
    Ok((
        args.name,
        Bot {
            kind,
            channel,
            secret,
            secret_env: args.secret_env,
            secret_command: args.secret_command,
            tenant: args.tenant,
            app_id: args.app_id,
            service_url: args.service_url,
            login_url: args.login_url,
            storage,
        },
    ))
}

fn ask(what: &str) -> Result<String> {
    anstream::eprintln!("Paste the {what} and press Enter:");
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let line = line.trim().to_string();
    if line.is_empty() {
        bail!("the {what} is empty");
    }
    Ok(line)
}

fn add(home: &Home, args: AddArgs) -> Result<()> {
    bot::check_name(&args.name)?;
    // Before the questions: nobody should paste a secret for a command that then fails.
    if let Some(variable) = &args.secret_env
        && !variable.starts_with(BOT_VARIABLES)
    {
        bail!("the name of the variable starts with {BOT_VARIABLES}");
    }
    built(args.clone(), None, None)?;
    let secret = match (
        &args.secret_env.as_ref().or(args.secret_command.as_ref()),
        args.kind,
    ) {
        (Some(_), _) => None,
        (None, Type::Teams) => Some(ask("bot's client secret")?),
        (None, Type::Slack) => Some(ask("bot's token (xoxb-...)")?),
    };
    let key = if args.storage.asks_for_a_key() {
        Some(ask("storage account key")?)
    } else {
        None
    };
    let (name, new) = built(args, secret, key)?;
    let _guard = store::lock(&home.root().join("config.lock"))?;
    let mut config = Config::load(home)?;
    let replaced = config.bots.list.insert(name.clone(), new).is_some();
    config.save(home)?;
    let done = if replaced { "Replaced" } else { "Added" };
    say!("{}", ui::ok(format!("{done} the bot {name}.")));
    if config.bots.users(&name).is_empty() {
        say!(
            "  It is not used yet: `autopilot bot use {name}`, with --project for this project only."
        );
    }
    Ok(())
}

fn described(storage: &Storage) -> String {
    let key = match (&storage.key_command, &storage.key_env) {
        (Some(_), _) => "key from a command".to_string(),
        (None, Some(variable)) => format!("key in {variable}"),
        (None, None) => "key in your settings".to_string(),
    };
    format!(
        "{}/{}, links work {} days, {key}",
        storage.account, storage.container, storage.link_days
    )
}

fn list(home: &Home) -> Result<()> {
    let bots = Config::load(home)?.bots;
    if bots.list.is_empty() {
        say!("No bot is set up. See `autopilot bot add --help`.");
    }
    for (name, found) in &bots.list {
        let kind = match found.kind {
            BotKind::Teams => "Teams",
            BotKind::Slack => "Slack",
        };
        let secret = match (&found.secret_command, &found.secret_env) {
            (Some(_), _) => "secret from a command".to_string(),
            (None, Some(variable)) => format!("secret in {variable}"),
            (None, None) => "secret in your settings".to_string(),
        };
        let channel = found.channel.as_deref().unwrap_or("no channel of its own");
        say!("{name}: {kind}, {channel}, {secret}");
        if let Some(storage) = &found.storage {
            say!("  pictures: {}", described(storage));
        }
    }
    let shown = |choice: &BotChoice| {
        let mut text = match &choice.channel {
            Some(channel) => format!("{} in {channel}", choice.bot),
            None => choice.bot.clone(),
        };
        if let Some(storage) = &choice.storage {
            text.push_str(&format!(", pictures in {}", described(storage)));
        }
        text
    };
    if let Some(choice) = &bots.default {
        say!("default: {}", shown(choice));
    }
    for (folder, choice) in &bots.projects {
        say!("{folder}: {}", shown(choice));
    }
    let folder = current_project(home)?.folder().to_path_buf();
    match bots.choice(&folder) {
        Some(choice) if choice.bot != NO_BOT => say!("This project uses {}.", shown(choice)),
        _ => say!("This project uses no bot."),
    }
    Ok(())
}

fn choose(
    home: &Home,
    name: String,
    channel: Option<String>,
    in_project: bool,
    storage: StorageArgs,
) -> Result<()> {
    let config = Config::load(home)?;
    // Checked before the question for the key.
    let wants_storage = storage.clone().built(None)?.is_some();
    if wants_storage
        && !config
            .bots
            .list
            .get(&name)
            .is_some_and(|b| b.kind == BotKind::Teams)
    {
        bail!("only a Teams bot takes picture storage");
    }
    let channel = if name == NO_BOT {
        if channel.is_some() {
            bail!("'{NO_BOT}' takes no channel");
        }
        None
    } else {
        let found = config
            .bots
            .list
            .get(&name)
            .with_context(|| format!("there is no bot '{name}' (see `autopilot bot list`)"))?;
        let channel = channel
            .map(|given| bot::channel(found.kind, &given))
            .transpose()?;
        // A variable that is not set here may be set where the worker runs.
        let mut checked = found.clone();
        // Neither a command nor a variable is run or read here: they work where the worker runs.
        if checked
            .secret_env
            .take()
            .or(checked.secret_command.take())
            .is_some()
        {
            checked.secret = Some("set elsewhere".into());
        }
        // Pictures do not decide whether the bot can be chosen.
        checked.storage = None;
        Sender::new(&checked, channel.as_deref())
            .map_err(|error| anyhow::anyhow!("bot '{name}' cannot be used: {error:#}"))?;
        channel
    };
    let key = if storage.asks_for_a_key() {
        Some(ask("storage account key")?)
    } else {
        None
    };
    let choice = BotChoice {
        bot: name.clone(),
        channel,
        storage: storage.built(key)?,
    };
    // Read again: the questions above can take long, and another command may have changed the file.
    let _guard = store::lock(&home.root().join("config.lock"))?;
    let mut config = Config::load(home)?;
    let scope = if in_project {
        let folder = current_project(home)?.folder().to_path_buf();
        config.bots.set_folder(&folder, Some(choice));
        folder.display().to_string()
    } else {
        config.bots.default = Some(choice);
        "every project without a choice of its own".to_string()
    };
    config.save(home)?;
    let what = if name == NO_BOT {
        "No bot".to_string()
    } else {
        format!("The bot {name}")
    };
    say!("{}", ui::ok(format!("{what} for {scope}.")));
    say!("  Check it with `autopilot notify test`. Workers that run now take it after a restart.");
    Ok(())
}

pub(super) fn run(home: &Home, command: BotCommand) -> Result<()> {
    if !matches!(command, BotCommand::List) {
        refuse_inside_session("change the bots")?;
    }
    match command {
        BotCommand::Add(args) => add(home, *args),
        BotCommand::List => list(home),
        BotCommand::Import { file, yes } => import(home, &file, yes),
        BotCommand::TeamsApp {
            name,
            out,
            version,
            developer: who,
            website,
            privacy_url,
            terms_url,
        } => teams_app(
            home,
            &name,
            out,
            &version,
            &developer(&[who, website, privacy_url, terms_url])?,
        ),
        BotCommand::Use {
            name,
            channel,
            project,
            storage,
        } => choose(home, name, channel, project, *storage),
        BotCommand::Unset { project } => {
            let _guard = store::lock(&home.root().join("config.lock"))?;
            let mut config = Config::load(home)?;
            if project {
                let folder = current_project(home)?.folder().to_path_buf();
                config.bots.set_folder(&folder, None);
            } else {
                config.bots.default = None;
            }
            config.save(home)?;
            say!("{}", ui::ok("The choice is taken back."));
            Ok(())
        }
        BotCommand::Remove { name } => {
            let _guard = store::lock(&home.root().join("config.lock"))?;
            let mut config = Config::load(home)?;
            // A project whose choice just went away would send its notes to the default bot.
            let users = config.bots.users(&name);
            if !users.is_empty() {
                bail!(
                    "the bot {name} is chosen for {}: take that back first (`autopilot bot unset`)",
                    users.join(", ")
                );
            }
            if config.bots.list.remove(&name).is_none() {
                bail!("there is no bot '{name}'");
            }
            config.save(home)?;
            say!("{}", ui::ok(format!("Removed the bot {name}.")));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SETUP: &str = r#"{
      "bot": { "name": "shared", "type": "teams", "tenant": "contoso", "app_id": "app-1",
               "service_url": "https://smba.example/in/",
               "secret_command": "sops decrypt --extract \"[\\\"s\\\"]\" \"{folder}/secrets/p.yaml\"" },
      "project": { "channel": "19:abc@thread.tacv2",
                   "storage": { "account": "acct", "container": "shots", "key_command": "key-of {folder}" } }
    }"#;

    #[test]
    fn a_shared_setup_is_read_checked_and_filled_with_the_project_folder() {
        let (bot, choice) = setup_from(SETUP, Path::new("/work/app")).unwrap();
        assert_eq!(choice.bot, "shared");
        assert_eq!(choice.channel.as_deref(), Some("19:abc@thread.tacv2"));
        let command = bot.secret_command.unwrap();
        assert!(command.contains("/work/app/secrets/p.yaml"), "{command}");
        let storage = choice.storage.unwrap();
        assert_eq!(storage.key_command.as_deref(), Some("key-of /work/app"));
        assert_eq!((storage.link_days, storage.key.is_none()), (30, true));
        assert!(bot.secret.is_none() && bot.secret_env.is_none());
    }

    #[test]
    fn a_shared_setup_cannot_carry_a_secret_or_a_bad_value() {
        let with = |from: &str, to: &str| SETUP.replace(from, to);
        let folder = Path::new("/w");
        // A secret in the file is not accepted: only commands are.
        let secret = with("\"tenant\"", "\"secret\": \"abc\", \"tenant\"");
        assert!(setup_from(&secret, folder).is_err());
        for bad in [
            with("19:abc@thread.tacv2", "not a channel"),
            with("\"teams\"", "\"slack\""),
            with("https://smba.example/in/", "http://elsewhere.example"),
            with("\"acct\"", "\"A B\""),
            with("key-of {folder}", "one\\ntwo"),
            with(
                "\"container\": \"shots\"",
                "\"container\": \"shots\", \"link_days\": 0",
            ),
        ] {
            assert!(setup_from(&bad, folder).is_err(), "{bad}");
        }
    }
}
