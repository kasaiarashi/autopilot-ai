//! `bot`: chat bots for notes. A bot is set up once, in your own settings, and every project can share
//! it. A project can also have another channel, another bot or none. That choice is kept in your own
//! settings too: a project's file must not send notes anywhere.

use super::{current_project, refuse_inside_session};
use crate::bot::{self, Sender};
use crate::say;
use crate::store::{BOT_VARIABLES, Bot, BotChoice, BotKind, Config, Home, NO_BOT, Storage};
use crate::{teams_app, ui};
use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use std::io::{BufRead, Write};
use std::path::PathBuf;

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
    let mut config = Config::load(home)?;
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
