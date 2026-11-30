//! One-way notes to Microsoft Teams (Workflows webhook) and Slack (incoming webhook).
//! Sending never fails the caller. A webhook URL is a secret: it never appears in a message or an error.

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Good,
    Warning,
    Error,
}

impl Level {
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
}

impl Channel {
    pub fn name(self) -> &'static str {
        match self {
            Self::Teams => "Teams",
            Self::Slack => "Slack",
        }
    }

    pub fn payload(self, note: &Note) -> Value {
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

#[derive(Debug, Clone, Default)]
pub struct Notifier {
    targets: Vec<(Channel, String)>,
}

impl Notifier {
    /// The webhooks of the environment variables, else of the config file.
    pub fn from_config(config: &Config) -> Self {
        let pick = |variable: &str, value: &Option<String>| {
            std::env::var(variable)
                .ok()
                .or_else(|| value.clone())
                .filter(|url| !url.trim().is_empty())
        };
        let mut targets = Vec::new();
        if let Some(url) = pick("AUTOPILOT_TEAMS_WEBHOOK", &config.notify.teams_webhook) {
            targets.push((Channel::Teams, url));
        }
        if let Some(url) = pick("AUTOPILOT_SLACK_WEBHOOK", &config.notify.slack_webhook) {
            targets.push((Channel::Slack, url));
        }
        Self { targets }
    }

    pub fn is_configured(&self) -> bool {
        !self.targets.is_empty()
    }

    /// Sends to every channel. Returns each channel with its result.
    pub fn send(&self, note: &Note) -> Vec<(Channel, Result<(), String>)> {
        self.targets
            .iter()
            .map(|(channel, url)| (*channel, post(url, &channel.payload(note))))
            .collect()
    }
}

fn post(url: &str, payload: &Value) -> Result<(), String> {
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
        match agent
            .post(url)
            .header("Content-Type", "application/json")
            .send(body.as_str())
        {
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
        let teams = Channel::Teams.payload(&note());
        assert_eq!(teams["type"], "message");
        assert_eq!(teams["attachments"][0]["content"]["type"], "AdaptiveCard");
        assert!(teams.to_string().len() < 28 * 1024);
        let slack = Channel::Slack.payload(&note());
        assert!(!slack.to_string().contains("<!channel>"));
        assert!(slack["blocks"].as_array().unwrap().len() <= MAX_LINES + 1);
    }
}
