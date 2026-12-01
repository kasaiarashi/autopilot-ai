//! Notes through a chat bot: an Azure Bot in Microsoft Teams, or a Slack app. Like the webhooks, they
//! are one-way. A bot's secret never appears in a message or an error.

use crate::azure::Container;
use crate::store::{BOT_VARIABLES, Bot, BotKind, Storage};
use anyhow::{Result, bail};

const TEAMS_SERVICE: &str = "https://smba.trafficmanager.net/teams";
const TEAMS_LOGIN: &str = "https://login.microsoftonline.com";
const TEAMS_SCOPE: &str = "https://api.botframework.com/.default";
const SLACK_SERVICE: &str = "https://slack.com/api";

/// What a bot needs to send one message.
#[derive(Debug, Clone)]
pub enum Sender {
    Teams {
        token_url: String,
        app_id: String,
        secret: String,
        url: String,
        tenant: String,
        channel: String,
        /// Where pictures go, or why they cannot. A note's text goes out either way.
        storage: Option<Result<Container, String>>,
    },
    Slack {
        url: String,
        token: String,
        channel: String,
    },
}

/// A bot's name goes into command lines and the settings, so it holds plain characters only.
pub fn check_name(name: &str) -> Result<()> {
    let plain = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    if !plain || name.is_empty() || name.starts_with('-') || name.len() > 40 {
        bail!("a bot name has up to 40 letters, digits, '-' or '_', and does not start with '-'");
    }
    if name == crate::store::NO_BOT {
        bail!("'{name}' stands for no bot");
    }
    Ok(())
}

fn percent_decoded(text: &str) -> Option<String> {
    let mut bytes = Vec::new();
    let mut rest = text.bytes();
    while let Some(byte) = rest.next() {
        if byte == b'%' {
            let pair = [rest.next()?, rest.next()?];
            bytes.push(u8::from_str_radix(std::str::from_utf8(&pair).ok()?, 16).ok()?);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).ok()
}

/// The channel as the service names it. For Teams, the link of "Get link to channel" works too.
pub fn channel(kind: BotKind, given: &str) -> Result<String> {
    let given = given.trim();
    // Only what the service's own ids and names hold passes.
    let only = |text: &str, others: &str| {
        !text.is_empty()
            && text
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || others.contains(c))
    };
    match kind {
        BotKind::Teams => {
            let id = match given.split_once("/l/channel/") {
                Some((_, rest)) => {
                    percent_decoded(rest.split(['/', '?']).next().unwrap_or("")).unwrap_or_default()
                }
                None => given.to_string(),
            };
            if !id.starts_with("19:") || !only(&id, ":@._-=") {
                bail!(
                    "give a Teams channel id such as 19:...@thread.tacv2, or the link that 'Get link to channel' copies"
                );
            }
            Ok(id)
        }
        BotKind::Slack => {
            if !only(given.strip_prefix('#').unwrap_or(given), "._-") {
                bail!("give a Slack channel id such as C0123456789, or its name");
            }
            Ok(given.to_string())
        }
    }
}

/// A secret travels to these addresses, so they use https. Plain http works for this computer only.
pub fn check_url(url: &str) -> Result<()> {
    if url.starts_with("https://") {
        return Ok(());
    }
    if let Some(rest) = url.strip_prefix("http://") {
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = authority.split(':').next().unwrap_or("");
        if !authority.contains('@') && matches!(host, "127.0.0.1" | "localhost") {
            return Ok(());
        }
    }
    bail!("a bot's address starts with https://")
}

/// How long a command for a secret may take.
const COMMAND_SECONDS: u64 = 30;
/// A secret is short. More than this is not one.
const LONGEST_SECRET: u64 = 16 * 1024;

/// The output of a command, such as `sops decrypt --extract ...`. Nothing that the command prints is
/// passed on in an error: it could be the secret.
pub fn from_command(line: &str, what: &str) -> Result<String> {
    use crate::worker::process::{self, Output};
    use std::io::Read;
    let home = crate::store::user_home()?;
    let errors = std::env::temp_dir().join(format!(
        "autopilot-secret-{}-{}.err",
        std::process::id(),
        chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    let started = process::spawn(
        process::shell_command(line),
        &home,
        &[],
        Output::Pipe,
        &errors,
    );
    let ended = started.and_then(|mut running| {
        let output = running.take_output();
        let reader = std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(output) = output {
                let _ = output.take(LONGEST_SECRET).read_to_string(&mut text);
            }
            text
        });
        let end = running.wait(
            std::time::Duration::from_secs(COMMAND_SECONDS),
            std::time::Duration::from_millis(50),
            || false,
        )?;
        Ok((end, reader.join().unwrap_or_default()))
    });
    let _ = std::fs::remove_file(&errors);
    let (end, text) =
        ended.map_err(|_| anyhow::anyhow!("the command for the {what} did not start"))?;
    if !end.succeeded() {
        bail!("the command for the {what} failed ({})", end.describe());
    }
    let text = text.trim();
    if text.is_empty() {
        bail!("the command for the {what} printed nothing");
    }
    Ok(text.to_string())
}

/// A secret from its command, else from the variable that is named, else from the settings.
fn secret(
    own: &Option<String>,
    variable: &Option<String>,
    command: &Option<String>,
    what: &str,
) -> Result<String> {
    if let Some(line) = command {
        return from_command(line, what);
    }
    let found = match variable {
        Some(variable) => {
            if !variable.starts_with(BOT_VARIABLES) {
                bail!("the variable of a bot's {what} starts with {BOT_VARIABLES}");
            }
            std::env::var(variable)
                .map_err(|_| anyhow::anyhow!("the variable {variable} is not set"))?
        }
        None => own.clone().unwrap_or_default(),
    };
    if found.trim().is_empty() {
        bail!("it has no {what}");
    }
    Ok(found.trim().to_string())
}

/// Azure's rule for the names of accounts and containers. They go into addresses.
pub fn check_storage_name(name: &str) -> Result<()> {
    let plain = name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !plain || !(3..=63).contains(&name.len()) {
        bail!("a storage account or container name has 3 to 63 small letters, digits or '-'");
    }
    Ok(())
}

fn container(storage: &Storage) -> Result<Container> {
    check_storage_name(&storage.account)?;
    check_storage_name(&storage.container)?;
    let url = match &storage.url {
        Some(url) => url.trim_end_matches('/').to_string(),
        None => format!("https://{}.blob.core.windows.net", storage.account),
    };
    check_url(&url)?;
    let key = secret(
        &storage.key,
        &storage.key_env,
        &storage.key_command,
        "storage key",
    )?;
    Container::new(
        url,
        storage.account.clone(),
        storage.container.clone(),
        &key,
        storage.link_days,
    )
    .map_err(anyhow::Error::msg)
}

impl Sender {
    /// Checks that the bot has all it needs. `channel_of_choice` goes over the bot's own channel.
    pub fn new(bot: &Bot, channel_of_choice: Option<&str>) -> Result<Self> {
        let Some(given) = channel_of_choice.or(bot.channel.as_deref()) else {
            bail!("it has no channel");
        };
        let channel = channel(bot.kind, given)?;
        let address = |own: &Option<String>, usual: &str| -> Result<String> {
            let url = own.as_deref().unwrap_or(usual);
            check_url(url)?;
            Ok(url.trim_end_matches('/').to_string())
        };
        Ok(match bot.kind {
            BotKind::Teams => {
                let (Some(tenant), Some(app_id)) = (&bot.tenant, &bot.app_id) else {
                    bail!("a Teams bot needs a tenant id and an app id");
                };
                if !tenant
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
                {
                    bail!("the tenant id is not valid");
                }
                let login = address(&bot.login_url, TEAMS_LOGIN)?;
                let service = address(&bot.service_url, TEAMS_SERVICE)?;
                Self::Teams {
                    token_url: format!("{login}/{tenant}/oauth2/v2.0/token"),
                    app_id: app_id.clone(),
                    secret: secret(&bot.secret, &bot.secret_env, &bot.secret_command, "secret")?,
                    url: format!("{service}/v3/conversations"),
                    tenant: tenant.clone(),
                    channel,
                    storage: bot
                        .storage
                        .as_ref()
                        .map(|storage| container(storage).map_err(|error| format!("{error:#}"))),
                }
            }
            BotKind::Slack => Self::Slack {
                url: format!(
                    "{}/chat.postMessage",
                    address(&bot.service_url, SLACK_SERVICE)?
                ),
                token: secret(&bot.secret, &bot.secret_env, &bot.secret_command, "secret")?,
                channel,
            },
        })
    }

    /// The request that starts a new post in a Teams channel with a message.
    pub fn channel_post(
        app_id: &str,
        tenant: &str,
        channel: &str,
        message: serde_json::Value,
    ) -> serde_json::Value {
        serde_json::json!({
            "isGroup": true,
            "bot": { "id": format!("28:{app_id}") },
            "channelData": { "channel": { "id": channel } },
            "tenantId": tenant,
            "activity": message,
        })
    }

    /// The fields of the sign-in request of a Teams bot.
    pub fn sign_in<'a>(app_id: &'a str, secret: &'a str) -> [(&'static str, &'a str); 4] {
        [
            ("grant_type", "client_credentials"),
            ("client_id", app_id),
            ("client_secret", secret),
            ("scope", TEAMS_SCOPE),
        ]
    }
}

/// An error code that a service answered with. Only a plain word passes: the rest of an answer could
/// repeat what was sent.
pub fn error_code(answer: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(answer).ok()?;
    let code = value["error"]
        .as_str()
        .or_else(|| value["error"]["code"].as_str())?;
    (code.len() <= 60 && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        .then(|| code.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_teams_channel_comes_from_its_id_or_its_link() {
        let id = "19:abc_123@thread.tacv2";
        assert_eq!(channel(BotKind::Teams, id).unwrap(), id);
        let link =
            "https://teams.microsoft.com/l/channel/19%3Aabc_123%40thread.tacv2/General?groupId=1";
        assert_eq!(channel(BotKind::Teams, link).unwrap(), id);
        for bad in ["General", "19:a/../b", "19:a?x=1", ""] {
            assert!(channel(BotKind::Teams, bad).is_err(), "{bad}");
        }
        assert!(channel(BotKind::Slack, "#build-notes").is_ok());
        assert!(channel(BotKind::Slack, "a b").is_err());
    }

    #[test]
    fn a_secret_is_not_sent_in_plain_text_to_another_computer() {
        for good in [
            "https://x.example",
            "http://127.0.0.1:80/a",
            "http://localhost",
        ] {
            assert!(check_url(good).is_ok(), "{good}");
        }
        for bad in [
            "http://x.example",
            "http://localhost.example",
            "http://127.0.0.1:80@x.example",
            "ftp://x",
        ] {
            assert!(check_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_secret_comes_from_the_output_of_a_command_and_nothing_else_leaks() {
        assert_eq!(from_command("echo  s3cret ", "secret").unwrap(), "s3cret");
        let failed = from_command("echo leaked-value && exit 3", "secret").unwrap_err();
        assert!(
            !format!("{failed:#}").contains("leaked-value"),
            "{failed:#}"
        );
        assert!(format!("{failed:#}").contains("exit code 3"), "{failed:#}");
        assert!(
            from_command("exit 0", "secret").is_err(),
            "no output is no secret"
        );
    }

    #[test]
    fn an_error_code_is_a_plain_word() {
        assert_eq!(
            error_code("{\"ok\":false,\"error\":\"not_in_channel\"}").as_deref(),
            Some("not_in_channel")
        );
        assert_eq!(
            error_code("{\"error\":{\"code\":\"BotNotInConversationRoster\"}}").as_deref(),
            Some("BotNotInConversationRoster")
        );
        assert_eq!(error_code("{\"error\":\"secret: abc.def\"}"), None);
    }
}
