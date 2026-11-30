//! One-way notes to Microsoft Teams (Workflows webhook), Slack (incoming webhook) and ntfy.
//! Sending never fails the caller. A webhook or topic URL is a secret: it never appears in a message or
//! an error.

use crate::store::Config;
use serde_json::{Value, json};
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
}

impl Channel {
    pub fn name(self) -> &'static str {
        match self {
            Self::Teams => "Teams",
            Self::Slack => "Slack",
            Self::Ntfy => "ntfy",
        }
    }

    /// The body of the request. `topic` is used by ntfy only.
    pub fn payload(self, note: &Note, topic: &str) -> Value {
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
                json!({
                    "topic": topic,
                    "title": title,
                    "message": message,
                    "priority": note.level.priority(),
                })
            }
            Self::Teams => {
                let mut body = vec![json!({
                    "type": "TextBlock", "text": title, "weight": "Bolder", "size": "Medium", "wrap": true
                })];
                body.extend(
                    lines
                        .iter()
                        .map(|line| json!({ "type": "TextBlock", "text": line, "wrap": true })),
                );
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
            Self::Slack => {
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
struct Target {
    channel: Channel,
    url: String,
    token: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct Notifier {
    targets: Vec<Target>,
}

impl Notifier {
    /// The addresses of the environment variables, else of the config file.
    pub fn from_config(config: &Config) -> Self {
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
                url,
                token,
            })
        })
        .collect();
        Self { targets }
    }

    pub fn is_configured(&self) -> bool {
        !self.targets.is_empty()
    }

    pub fn channels(&self) -> Vec<&'static str> {
        self.targets.iter().map(|t| t.channel.name()).collect()
    }

    /// Sends to every channel. Returns each channel with its result.
    pub fn send(&self, note: &Note) -> Vec<(Channel, Result<(), String>)> {
        self.targets
            .iter()
            .map(|target| {
                let (url, topic) = match target.channel {
                    Channel::Ntfy => split_topic(&target.url),
                    _ => (target.url.clone(), String::new()),
                };
                let payload = target.channel.payload(note, &topic);
                (
                    target.channel,
                    post(&url, target.token.as_deref(), &payload),
                )
            })
            .collect()
    }
}

fn post(url: &str, token: Option<&str>, payload: &Value) -> Result<(), String> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(SEND_TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    let body = payload.to_string();
    let mut failure = String::new();
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            thread::sleep(Duration::from_secs(1 << attempt));
        }
        let mut request = agent.post(url).header("Content-Type", "application/json");
        if let Some(token) = token {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        match request.send(body.as_str()) {
            Ok(response) => {
                let status = response.status();
                if status.is_success() {
                    return Ok(());
                }
                failure = format!("the webhook answered {status}");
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
        ureq::Error::BadUri(_) => "the webhook URL is not valid",
        ureq::Error::HostNotFound => "the webhook host was not found",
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
