//! One-way notes to Microsoft Teams (Workflows webhook or bot), Slack (incoming webhook or bot) and
//! ntfy. Sending never fails the caller. A webhook or topic URL, like a bot's secret, never appears in a
//! message or an error.

use crate::azure::{self, Container};
use crate::bot::{self, Sender};
use crate::store::{BotKind, Config, NO_BOT};
use crate::who::Who;
use chrono::Utc;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

const SEND_TIMEOUT: Duration = Duration::from_secs(15);
const ATTEMPTS: u32 = 3;
/// Teams rejects messages over 28 KB. These limits keep a note far below that.
const MAX_LINES: usize = 20;
const MAX_LINE_CHARS: usize = 600;
const MAX_TITLE_CHARS: usize = 140;
/// ntfy turns a message over 4096 bytes into an attachment.
const NTFY_MAX_BYTES: usize = 3500;
/// The ids of the elements of a Teams card that say who sent it.
const FOOTER: &str = "autopilot-footer";
const SENDER: &str = "autopilot-sender";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Good,
    Warning,
    Error,
}

impl Level {
    /// The ntfy priority, from 1 (min) to 5 (max).
    fn priority(self) -> u8 {
        match self {
            Self::Info => 2,
            Self::Good => 3,
            Self::Warning => 4,
            Self::Error => 5,
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Info => "ℹ️",
            Self::Good => "✅",
            Self::Warning => "⚠️",
            Self::Error => "❌",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Note {
    pub level: Level,
    pub title: String,
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub enum Channel {
    Teams,
    Slack,
    Ntfy,
    TeamsBot,
    SlackBot,
}

impl Channel {
    pub fn name(self) -> &'static str {
        match self {
            Self::Teams => "Teams",
            Self::Slack => "Slack",
            Self::Ntfy => "ntfy",
            Self::TeamsBot => "Teams bot",
            Self::SlackBot => "Slack bot",
        }
    }

    /// The body of the request. `topic` is used by ntfy only. A bot's message has the form of its
    /// service's webhook.
    pub fn payload(self, note: &Note, topic: &str) -> Value {
        self.payload_by(note, topic, None)
    }

    /// As `payload`, with the developer who sends the note: a line at the end of the note. Teams has no
    /// field for data of our own in a message, so a card also holds a hidden element, `autopilot-sender`,
    /// that a program can read.
    pub fn payload_by(self, note: &Note, topic: &str, who: Option<&Who>) -> Value {
        let title = clip(
            &format!("{} {}", note.level.icon(), note.title),
            MAX_TITLE_CHARS,
        );
        let lines: Vec<String> = note
            .lines
            .iter()
            .filter(|line| !line.trim().is_empty())
            .take(MAX_LINES)
            .map(|line| clip(line.trim(), MAX_LINE_CHARS))
            .collect();
        match self {
            Self::Ntfy => {
                let mut message = lines.join("\n");
                if message.len() > NTFY_MAX_BYTES {
                    let mut end = NTFY_MAX_BYTES;
                    while !message.is_char_boundary(end) {
                        end -= 1;
                    }
                    message.truncate(end);
                    message.push('…');
                }
                if let Some(who) = who {
                    message.push_str(&format!("\n— {}", who.line()));
                }
                json!({
                    "topic": topic,
                    "title": title,
                    "message": message,
                    "priority": note.level.priority(),
                })
            }
            Self::Teams | Self::TeamsBot => {
                let mut body = vec![json!({
                    "type": "TextBlock", "text": title, "weight": "Bolder", "size": "Medium", "wrap": true
                })];
                body.extend(
                    lines
                        .iter()
                        .map(|line| json!({ "type": "TextBlock", "text": line, "wrap": true })),
                );
                if let Some(who) = who {
                    body.push(json!({
                        "type": "TextBlock", "id": FOOTER, "text": format!("Sent by {}", who.line()),
                        "size": "Small", "isSubtle": true, "wrap": true, "spacing": "Medium"
                    }));
                    body.push(json!({
                        "type": "TextBlock", "id": SENDER, "isVisible": false, "text": who.json().to_string()
                    }));
                }
                json!({
                    "type": "message",
                    "attachments": [{
                        "contentType": "application/vnd.microsoft.card.adaptive",
                        "content": {
                            "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
                            "type": "AdaptiveCard",
                            "version": "1.4",
                            "body": body
                        }
                    }]
                })
            }
            Self::Slack | Self::SlackBot => {
                let mut blocks = vec![json!({
                    "type": "section",
                    "text": { "type": "mrkdwn", "text": format!("*{}*", slack_escape(&title)) }
                })];
                blocks.extend(lines.iter().map(|line| {
                    json!({
                        "type": "section",
                        "text": { "type": "mrkdwn", "text": slack_escape(line) }
                    })
                }));
                if let Some(who) = who {
                    blocks.push(json!({
                        "type": "context",
                        "elements": [{ "type": "mrkdwn", "text": slack_escape(&format!("Sent by {}", who.line())) }]
                    }));
                }
                json!({ "text": slack_escape(&title), "blocks": blocks })
            }
        }
    }
}

// Escaping these also stops text from a task or an agent from mentioning people (<!channel>).
fn slack_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn clip(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    text.chars().take(limit - 1).chain(['…']).collect()
}

/// ntfy takes JSON at the server's root, with the topic in the body. Splits a topic URL into the two.
fn split_topic(url: &str) -> (String, String) {
    let url = url.trim_end_matches('/');
    match url.rsplit_once('/') {
        Some((server, topic)) => (server.to_string(), topic.to_string()),
        None => (url.to_string(), String::new()),
    }
}

#[derive(Debug, Clone)]
enum Route {
    Address {
        url: String,
        token: Option<String>,
    },
    /// A chosen bot, or why it cannot send.
    Bot(Result<Sender, String>),
}

#[derive(Debug, Clone)]
struct Target {
    channel: Channel,
    route: Route,
}

#[derive(Debug, Clone, Default)]
pub struct Notifier {
    targets: Vec<Target>,
    who: Option<Who>,
}

impl Notifier {
    /// The addresses of the environment variables, else of the config file, and the bot of the project
    /// folder.
    pub fn from_config(config: &Config, folder: &Path) -> Self {
        let pick = |variable: &str, value: &Option<String>| {
            std::env::var(variable)
                .ok()
                .or_else(|| value.clone())
                .filter(|url| !url.trim().is_empty())
        };
        let notify = &config.notify;
        let token = pick("AUTOPILOT_NTFY_TOKEN", &notify.ntfy_token);
        let targets = [
            (
                Channel::Teams,
                pick("AUTOPILOT_TEAMS_WEBHOOK", &notify.teams_webhook),
                None,
            ),
            (
                Channel::Slack,
                pick("AUTOPILOT_SLACK_WEBHOOK", &notify.slack_webhook),
                None,
            ),
            (
                Channel::Ntfy,
                pick("AUTOPILOT_NTFY_URL", &notify.ntfy_url),
                token,
            ),
        ]
        .into_iter()
        .filter_map(|(channel, url, token)| {
            url.map(|url| Target {
                channel,
                route: Route::Address { url, token },
            })
        })
        .chain(chosen_bot(config, folder))
        .collect();
        Self {
            targets,
            who: crate::who::find(folder),
        }
    }

    /// The developer who sends the notes.
    pub fn who(&self) -> Option<&Who> {
        self.who.as_ref()
    }

    /// Why a chosen bot cannot send, or cannot send pictures.
    pub fn problems(&self) -> Vec<&str> {
        self.targets
            .iter()
            .filter_map(|target| match &target.route {
                Route::Bot(Err(why)) => Some(why.as_str()),
                Route::Bot(Ok(Sender::Teams {
                    storage: Some(Err(why)),
                    ..
                })) => Some(why.as_str()),
                _ => None,
            })
            .collect()
    }

    /// True when a bot shows pictures in its notes.
    pub fn takes_pictures(&self) -> bool {
        self.targets.iter().any(|target| {
            matches!(
                target.route,
                Route::Bot(Ok(Sender::Teams {
                    storage: Some(_),
                    ..
                }))
            )
        })
    }

    pub fn is_configured(&self) -> bool {
        !self.targets.is_empty()
    }

    pub fn channels(&self) -> Vec<&'static str> {
        self.targets.iter().map(|t| t.channel.name()).collect()
    }

    /// Sends to every channel. Returns each channel with its result.
    pub fn send(&self, note: &Note) -> Vec<(Channel, Result<(), String>)> {
        self.send_with(note, &[])
    }

    /// As `send`, with pictures for a bot that shows them. A picture that cannot go does not keep the
    /// note back: it is one more failed result of that channel.
    pub fn send_with(
        &self,
        note: &Note,
        pictures: &[PathBuf],
    ) -> Vec<(Channel, Result<(), String>)> {
        let mut results = Vec::new();
        for target in &self.targets {
            let mut left_out = Vec::new();
            let sent = deliver(target, note, pictures, self.who.as_ref(), &mut left_out);
            results.push((target.channel, sent));
            results.extend(left_out.into_iter().map(|why| (target.channel, Err(why))));
        }
        results
    }
}

/// The bot that is chosen for a project folder. A choice that cannot work stays in the list, so that
/// each note says why it did not arrive.
fn chosen_bot(config: &Config, folder: &Path) -> Option<Target> {
    let choice = config.bots.choice(folder)?;
    if choice.bot == NO_BOT {
        return None;
    }
    let name = &choice.bot;
    let Some(found) = config.bots.list.get(name) else {
        return Some(Target {
            // The kind of a bot that is not there is unknown.
            channel: Channel::TeamsBot,
            route: Route::Bot(Err(format!("there is no bot '{name}'"))),
        });
    };
    let channel = match found.kind {
        BotKind::Teams => Channel::TeamsBot,
        BotKind::Slack => Channel::SlackBot,
    };
    let mut chosen = found.clone();
    if choice.storage.is_some() {
        chosen.storage = choice.storage.clone();
    }
    let sender = Sender::new(&chosen, choice.channel.as_deref())
        .map_err(|error| format!("bot '{name}': {error}"));
    Some(Target {
        channel,
        route: Route::Bot(sender),
    })
}

enum Body<'a> {
    Json(String),
    Form(&'a [(&'a str, &'a str)]),
    /// A picture, which is put into a container.
    Picture(&'a [u8]),
}

/// Puts each picture into the container. Returns the name and the link of each one that is there.
fn upload(
    container: &Container,
    pictures: &[PathBuf],
    left_out: &mut Vec<String>,
) -> Vec<(String, String)> {
    let mut links = Vec::new();
    for picture in pictures {
        let name = picture
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let put = std::fs::read(picture)
            .map_err(|error| error.to_string())
            .and_then(|bytes| {
                let address = container.upload(&name, Utc::now());
                post(&address.write, None, &Body::Picture(&bytes)).map(|_| address.read)
            });
        match put {
            Ok(link) => links.push((name, link)),
            Err(why) => left_out.push(format!("the picture {name} was not uploaded: {why}")),
        }
    }
    links
}

/// Adds the pictures to a Teams card, which then takes the full width.
fn show(message: &mut Value, pictures: &[(String, String)]) {
    if pictures.is_empty() {
        return;
    }
    let card = &mut message["attachments"][0]["content"];
    card["msteams"] = json!({ "width": "Full" });
    if let Some(body) = card["body"].as_array_mut() {
        // Before the line that says who sent the note, which stays last.
        let at = body
            .iter()
            .position(|element| element["id"] == FOOTER)
            .unwrap_or(body.len());
        let images: Vec<Value> = pictures
            .iter()
            .map(|(name, link)| {
                json!({
                    "type": "Image", "url": link, "altText": name, "size": "Stretch",
                    "spacing": "Medium",
                    "selectAction": { "type": "Action.OpenUrl", "url": link },
                })
            })
            .collect();
        body.splice(at..at, images);
    }
}

fn deliver(
    target: &Target,
    note: &Note,
    pictures: &[PathBuf],
    who: Option<&Who>,
    left_out: &mut Vec<String>,
) -> Result<(), String> {
    match &target.route {
        Route::Address { url, token } => {
            let (url, topic) = match target.channel {
                Channel::Ntfy => split_topic(url),
                _ => (url.clone(), String::new()),
            };
            let payload = target.channel.payload_by(note, &topic, who);
            post(&url, token.as_deref(), &Body::Json(payload.to_string())).map(drop)
        }
        Route::Bot(Err(why)) => Err(why.clone()),
        Route::Bot(Ok(Sender::Teams {
            token_url,
            app_id,
            secret,
            url,
            tenant,
            channel,
            storage,
        })) => {
            let fields = Sender::sign_in(app_id, secret);
            let answer = post(token_url, None, &Body::Form(&fields))
                .map_err(|error| format!("the bot could not sign in: {error}"))?;
            let token = serde_json::from_str::<Value>(&answer)
                .ok()
                .and_then(|answer| answer["access_token"].as_str().map(str::to_string))
                .ok_or("the bot could not sign in: the answer held no token")?;
            let mut message = target.channel.payload_by(note, "", who);
            match storage {
                Some(Ok(container)) => show(&mut message, &upload(container, pictures, left_out)),
                Some(Err(why)) if !pictures.is_empty() => {
                    left_out.push(format!("the note has no pictures: {why}"));
                }
                _ => {}
            }
            let payload = Sender::channel_post(app_id, tenant, channel, message);
            post(url, Some(&token), &Body::Json(payload.to_string())).map(drop)
        }
        Route::Bot(Ok(Sender::Slack {
            url,
            token,
            channel,
        })) => {
            let mut payload = target.channel.payload_by(note, "", who);
            payload["channel"] = json!(channel);
            // Slack keeps data of our own with a message.
            if let Some(who) = who {
                payload["metadata"] =
                    json!({ "event_type": "autopilot_note", "event_payload": who.json() });
            }
            let answer = post(url, Some(token), &Body::Json(payload.to_string()))?;
            // Slack answers 200 to a message that it refuses too.
            if serde_json::from_str::<Value>(&answer).is_ok_and(|answer| answer["ok"] == true) {
                return Ok(());
            }
            Err(match bot::error_code(&answer) {
                Some(code) => format!("Slack refused the message: {code}"),
                None => "Slack refused the message".into(),
            })
        }
    }
}

/// Returns what the service answered.
fn post(url: &str, token: Option<&str>, body: &Body) -> Result<String, String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(SEND_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    let mut failure = String::new();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            thread::sleep(Duration::from_secs(1 << attempt));
        }
        let mut request = match body {
            Body::Picture(_) => agent
                .put(url)
                .header("x-ms-blob-type", "BlockBlob")
                .header("x-ms-version", azure::VERSION),
            _ => agent.post(url),
        };
        if let Some(token) = token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let sent = match body {
            Body::Json(text) => request
                .header("Content-Type", "application/json; charset=utf-8")
                .send(text.as_str()),
            Body::Form(fields) => request.send_form(fields.iter().copied()),
            Body::Picture(bytes) => request.header("Content-Type", "image/png").send(*bytes),
        };
        match sent {
            Ok(mut response) => {
                let status = response.status();
                let answer = response.body_mut().read_to_string().unwrap_or_default();
                if status.is_success() {
                    return Ok(answer);
                }
                failure = match bot::error_code(&answer) {
                    Some(code) => format!("the service answered {status} ({code})"),
                    None => format!("the service answered {status}"),
                };
                if status.as_u16() != 429 && !status.is_server_error() {
                    break;
                }
            }
            // The library's error text can hold the URL, so it is not passed on.
            Err(error) => failure = describe(&error).to_string(),
        }
    }
    Err(failure)
}

fn describe(error: &ureq::Error) -> &'static str {
    match error {
        ureq::Error::Timeout(_) => "the request timed out",
        ureq::Error::BadUri(_) => "the URL is not valid",
        ureq::Error::HostNotFound => "the host was not found",
        ureq::Error::Io(_) | ureq::Error::ConnectionFailed => "the connection failed",
        _ => "the request failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note() -> Note {
        Note {
            level: Level::Good,
            title: "Done <!channel>".into(),
            lines: vec!["a".repeat(5000); 100],
        }
    }

    #[test]
    fn a_note_says_who_sent_it_where_the_service_has_room_for_it() {
        let who = Who {
            name: "Ada <b>Lovelace</b>".into(),
            email: "ada@example.com".into(),
            host: "PC-1".into(),
        };
        let short = Note {
            level: Level::Info,
            title: "t".into(),
            lines: vec!["line".into()],
        };
        let teams = Channel::Teams.payload_by(&short, "", Some(&who));
        let body = teams["attachments"][0]["content"]["body"]
            .as_array()
            .unwrap();
        let (footer, hidden) = (&body[body.len() - 2], &body[body.len() - 1]);
        assert_eq!(footer["id"], FOOTER);
        assert_eq!(
            footer["text"],
            "Sent by Ada <b>Lovelace</b> (ada@example.com)"
        );
        assert_eq!(hidden["id"], SENDER);
        assert_eq!(hidden["isVisible"], false);
        let read: Value = serde_json::from_str(hidden["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            (read["email"].as_str(), read["host"].as_str()),
            (Some("ada@example.com"), Some("PC-1"))
        );
        let slack = Channel::Slack.payload_by(&short, "", Some(&who));
        let last = slack["blocks"].as_array().unwrap().last().unwrap().clone();
        assert_eq!(last["type"], "context");
        assert!(!last.to_string().contains("<b>"), "{last}");
        let ntfy = Channel::Ntfy.payload_by(&short, "t", Some(&who));
        assert!(
            ntfy["message"]
                .as_str()
                .unwrap()
                .ends_with("(ada@example.com)")
        );
        // A long note keeps the line that says who sent it.
        let long = Channel::Ntfy.payload_by(&note(), "t", Some(&who));
        assert!(
            long["message"]
                .as_str()
                .unwrap()
                .ends_with("(ada@example.com)")
        );
        // Nobody is named: nothing is added.
        let plain = Channel::Teams.payload_by(&short, "", None);
        assert_eq!(
            plain["attachments"][0]["content"]["body"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        // The pictures of a card go before the line that says who sent it.
        let mut card = teams.clone();
        show(&mut card, &[("a.png".into(), "https://x/a".into())]);
        let body = card["attachments"][0]["content"]["body"]
            .as_array()
            .unwrap();
        assert_eq!(body[body.len() - 3]["type"], "Image");
        assert_eq!(body[body.len() - 2]["id"], FOOTER);
    }

    #[test]
    fn payloads_have_the_expected_shape_and_size() {
        let teams = Channel::Teams.payload(&note(), "");
        assert_eq!(teams["type"], "message");
        assert_eq!(teams["attachments"][0]["content"]["type"], "AdaptiveCard");
        assert!(teams.to_string().len() < 28 * 1024);
        let slack = Channel::Slack.payload(&note(), "");
        assert!(!slack.to_string().contains("<!channel>"));
        assert!(slack["blocks"].as_array().unwrap().len() <= MAX_LINES + 1);
        let (server, topic) = split_topic("https://ntfy.example/base/my-topic/");
        assert_eq!(
            (server.as_str(), topic.as_str()),
            ("https://ntfy.example/base", "my-topic")
        );
        let ntfy = Channel::Ntfy.payload(&note(), &topic);
        assert_eq!(ntfy["topic"], "my-topic");
        assert_eq!(ntfy["priority"], 3);
        assert!(ntfy["message"].as_str().unwrap().len() <= NTFY_MAX_BYTES + 3);
    }
}
