//! Turns an agent's streaming output into a readable text file that grows while the session runs.
//! The formats were captured from claude 2.1, agy 1.5 and cursor-agent in November 2026.

use serde::Deserialize;
use serde_json::Value;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

const DIAGNOSTIC_LINES: usize = 40;
const MAX_INPUT_LINE: u64 = 4 * 1024 * 1024;
const MAX_ENTRY_CHARS: usize = 2000;
const RESULT_LINES: usize = 4;
const USAGE_WARNING: f64 = 0.9;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Format {
    #[default]
    Text,
    Claude,
    Agy,
    Cursor,
}

/// The mark in front of each transcript line. `watch` colors by it.
pub mod mark {
    pub const SAY: char = '│';
    pub const TOOL: char = '▸';
    pub const RESULT: char = '↳';
    pub const INFO: char = '·';
    pub const ERROR: char = '!';
}

pub struct Transcript {
    format: Format,
    path: PathBuf,
    file: File,
    written: u64,
    max_bytes: u64,
    /// Text that arrives in pieces, until a line is complete.
    pieces: String,
    warned: bool,
    /// Error output of the agent itself, used to find usage limits. Tool output is left out.
    diagnostics: VecDeque<String>,
    /// The stream said that the session failed.
    pub failed: bool,
    /// The agent reported that its usage limit refuses requests, with the reset time in Unix seconds.
    pub rejected: Option<Option<i64>>,
}

impl Transcript {
    pub fn create(path: &Path, format: Format, max_bytes: u64) -> std::io::Result<Self> {
        Ok(Self {
            format,
            path: path.to_path_buf(),
            file: File::create(path)?,
            written: 0,
            max_bytes,
            pieces: String::new(),
            warned: false,
            diagnostics: VecDeque::new(),
            failed: false,
            rejected: None,
        })
    }

    pub fn diagnostics(&self) -> String {
        self.diagnostics
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Reads the agent's output to its end.
    pub fn consume(transcript: &std::sync::Mutex<Self>, source: impl Read) {
        let mut reader = BufReader::new(source);
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            match (&mut reader)
                .take(MAX_INPUT_LINE)
                .read_until(b'\n', &mut bytes)
            {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&bytes);
                    if let Ok(mut transcript) = transcript.lock() {
                        transcript.line(line.trim_end_matches(['\r', '\n']));
                    }
                }
            }
        }
        if let Ok(mut transcript) = transcript.lock() {
            transcript.flush_pieces();
        }
    }

    pub fn line(&mut self, line: &str) {
        let event = match self.format {
            Format::Text => None,
            _ => serde_json::from_str::<Value>(line)
                .ok()
                .filter(Value::is_object),
        };
        match event {
            Some(event) => match self.format {
                Format::Claude => self.claude(&event),
                Format::Agy => self.agy(&event),
                Format::Cursor => self.cursor(&event),
                Format::Text => {}
            },
            None => {
                if !line.trim().is_empty() {
                    self.diagnose(line);
                    self.entry(mark::SAY, line);
                }
            }
        }
    }

    fn claude(&mut self, event: &Value) {
        let blocks = event["message"]["content"].as_array();
        match text(&event["type"]) {
            "system" if text(&event["subtype"]) == "init" => {
                let model = text(&event["model"]).to_string();
                self.entry(mark::INFO, &format!("model {model}"));
            }
            "assistant" => {
                for block in blocks.into_iter().flatten() {
                    match text(&block["type"]) {
                        "text" => self.entry(mark::SAY, text(&block["text"])),
                        "tool_use" => {
                            let line =
                                format!("{} {}", text(&block["name"]), summary(&block["input"]));
                            self.entry(mark::TOOL, &line);
                        }
                        _ => {}
                    }
                }
            }
            "user" => {
                for block in blocks.into_iter().flatten() {
                    if text(&block["type"]) != "tool_result" {
                        continue;
                    }
                    let content = match &block["content"] {
                        Value::String(content) => content.clone(),
                        Value::Array(parts) => parts
                            .iter()
                            .map(|part| text(&part["text"]))
                            .collect::<Vec<_>>()
                            .join("\n"),
                        _ => String::new(),
                    };
                    let failed = block["is_error"].as_bool() == Some(true);
                    self.result(&content, failed);
                }
            }
            "rate_limit_event" => self.claude_limit(&event["rate_limit_info"]),
            "result" => {
                if event["is_error"].as_bool() == Some(true) {
                    let message = text(&event["result"]).to_string();
                    self.fail(if message.is_empty() {
                        text(&event["subtype"])
                    } else {
                        &message
                    });
                } else {
                    self.entry(mark::INFO, "session finished");
                }
            }
            _ => {}
        }
    }

    fn claude_limit(&mut self, info: &Value) {
        let window = text(&info["rateLimitType"]).replace('_', " ");
        match text(&info["status"]) {
            "rejected" => {
                self.rejected = Some(info["resetsAt"].as_i64());
                self.entry(mark::ERROR, &format!("usage limit reached ({window})"));
            }
            "allowed_warning" => {
                let used = info["utilization"].as_f64().unwrap_or_default();
                if used >= USAGE_WARNING && !self.warned {
                    self.warned = true;
                    let line = format!("{:.0}% of the {window} limit is used", used * 100.0);
                    self.entry(mark::INFO, &line);
                }
            }
            _ => {}
        }
    }

    fn agy(&mut self, event: &Value) {
        match text(&event["event"]) {
            "step_update" => {
                let step = &event["step_update"];
                let done = text(&step["state"]) == "DONE";
                match text(&step["step_type"]) {
                    "tool" => {
                        self.flush_pieces();
                        let info = &step["tool_info"];
                        if done {
                            self.result(text(&info["output"]), false);
                        } else {
                            let line = format!(
                                "{} {}",
                                text(&step["tool_name"]),
                                summary(&info["parameters"])
                            );
                            self.entry(mark::TOOL, &line);
                        }
                    }
                    "agent_response" => {
                        self.pieces.push_str(text(&step["text_delta"]));
                        while let Some(end) = self.pieces.find('\n') {
                            let line: String = self.pieces.drain(..=end).collect();
                            self.entry(mark::SAY, line.trim_end());
                        }
                        if done {
                            self.flush_pieces();
                        }
                    }
                    _ => {}
                }
            }
            "result" => {
                self.flush_pieces();
                let result = &event["result"];
                if text(&result["status"]) == "SUCCESS" {
                    self.entry(mark::INFO, "session finished");
                } else {
                    let message = format!(
                        "{} {} {}",
                        text(&result["status"]),
                        text(&result["error"]),
                        text(&result["response"])
                    );
                    self.fail(&message);
                }
            }
            "error" => self.fail(&event.to_string()),
            _ => {}
        }
    }

    fn cursor(&mut self, event: &Value) {
        match text(&event["type"]) {
            "system" if text(&event["subtype"]) == "init" => {
                let model = text(&event["model"]).to_string();
                self.entry(mark::INFO, &format!("model {model}"));
            }
            "assistant" => {
                let blocks = event["message"]["content"].as_array();
                for block in blocks.into_iter().flatten() {
                    self.entry(mark::SAY, text(&block["text"]));
                }
            }
            "tool_call" => {
                // The call is an object with one key, such as "shellToolCall".
                let Some((name, call)) = event["tool_call"]
                    .as_object()
                    .and_then(|calls| calls.iter().find(|(key, _)| key.ends_with("ToolCall")))
                else {
                    return;
                };
                if text(&event["subtype"]) == "started" {
                    let name = name.trim_end_matches("ToolCall");
                    let line = format!("{name} {}", summary(&call["args"]));
                    self.entry(mark::TOOL, &line);
                } else if let Some(success) = call["result"].get("success") {
                    let output = ["stdout", "content", "message"]
                        .iter()
                        .map(|key| text(&success[*key]))
                        .find(|value| !value.is_empty())
                        .unwrap_or_default()
                        .to_string();
                    self.result(&output, false);
                } else {
                    self.result(&call["result"].to_string(), true);
                }
            }
            "result" => {
                if event["is_error"].as_bool() == Some(true) {
                    let message = text(&event["result"]).to_string();
                    self.fail(&message);
                } else {
                    self.entry(mark::INFO, "session finished");
                }
            }
            _ => {}
        }
    }

    fn flush_pieces(&mut self) {
        let rest = std::mem::take(&mut self.pieces);
        if !rest.trim().is_empty() {
            self.entry(mark::SAY, rest.trim_end());
        }
    }

    fn fail(&mut self, message: &str) {
        self.failed = true;
        for line in message.lines() {
            self.diagnose(line);
        }
        self.entry(mark::ERROR, message);
    }

    fn diagnose(&mut self, line: &str) {
        if self.diagnostics.len() == DIAGNOSTIC_LINES {
            self.diagnostics.pop_front();
        }
        self.diagnostics.push_back(clean(line));
    }

    fn result(&mut self, output: &str, failed: bool) {
        let lines: Vec<&str> = output.lines().filter(|l| !l.trim().is_empty()).collect();
        let shown = lines.len().min(RESULT_LINES);
        let kind = if failed { mark::ERROR } else { mark::RESULT };
        for line in &lines[..shown] {
            self.entry(kind, line);
        }
        if lines.len() > shown {
            self.entry(kind, &format!("… {} more lines", lines.len() - shown));
        }
    }

    fn entry(&mut self, kind: char, content: &str) {
        let time = chrono::Local::now().format("%H:%M:%S");
        for line in content.lines().filter(|l| !l.trim().is_empty()) {
            let mut line = clean(line);
            if line.chars().count() > MAX_ENTRY_CHARS {
                line = line.chars().take(MAX_ENTRY_CHARS).chain(['…']).collect();
            }
            let text = format!("{time} {kind} {line}\n");
            if self.max_bytes > 0 && self.written + text.len() as u64 > self.max_bytes {
                self.start_over();
            }
            if self.file.write_all(text.as_bytes()).is_ok() {
                self.written += text.len() as u64;
            }
        }
    }

    // Keeps one older part, so that a session that prints without end cannot fill the disk.
    fn start_over(&mut self) {
        let older = self.path.with_extension("log.1");
        let _ = fs::remove_file(&older);
        let _ = fs::copy(&self.path, older);
        if let Ok(file) = File::create(&self.path) {
            self.file = file;
            self.written = 0;
        }
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default()
}

/// The most telling argument of a tool call.
fn summary(arguments: &Value) -> String {
    const KEYS: [&str; 10] = [
        "command",
        "CommandLine",
        "file_path",
        "path",
        "Path",
        "pattern",
        "query",
        "url",
        "description",
        "prompt",
    ];
    let found = KEYS
        .iter()
        .map(|key| text(&arguments[*key]))
        .find(|value| !value.is_empty());
    let value = match found {
        Some(value) => value.to_string(),
        None if arguments.is_null() => String::new(),
        None => arguments.to_string(),
    };
    let one_line = value.split_whitespace().collect::<Vec<_>>().join(" ");
    one_line.chars().take(300).collect()
}

/// Removes terminal control sequences: agent output must not steer the terminal that shows it.
pub fn clean(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut characters = line.chars().peekable();
    while let Some(c) = characters.next() {
        if c == '\u{1b}' {
            if characters.peek() == Some(&'[') {
                characters.next();
                for next in characters.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
        } else if c == '\t' {
            out.push_str("    ");
        } else if !c.is_control() {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(format: Format, lines: &[&str]) -> (String, Transcript) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.log");
        let mut transcript = Transcript::create(&path, format, 0).unwrap();
        for line in lines {
            transcript.line(line);
        }
        transcript.flush_pieces();
        (fs::read_to_string(path).unwrap(), transcript)
    }

    #[test]
    fn renders_claude_events_and_reads_its_limit() {
        let (log, transcript) = render(
            Format::Claude,
            &[
                r#"{"type":"system","subtype":"init","model":"m1"}"#,
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"Bash","input":{"command":"echo hi"}}]}}"#,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"rate limit exceeded in a test"}]}}"#,
                r#"{"type":"rate_limit_event","rate_limit_info":{"status":"rejected","resetsAt":1796194800,"rateLimitType":"five_hour"}}"#,
                r#"{"type":"result","is_error":true,"result":"You've hit your limit"}"#,
            ],
        );
        assert!(log.contains("▸ Bash echo hi"), "{log}");
        assert!(log.contains("↳ rate limit exceeded in a test"));
        assert_eq!(transcript.rejected, Some(Some(1_796_194_800)));
        assert!(transcript.failed);
        // Tool output is not a diagnostic: a test may well print "rate limit".
        assert_eq!(transcript.diagnostics(), "You've hit your limit");
    }

    #[test]
    fn joins_agy_text_pieces_and_shows_cursor_tools() {
        let (log, _) = render(
            Format::Agy,
            &[
                r#"{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"parameters":{"CommandLine":"npm test"}}}}"#,
                r#"{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"agent_response","text_delta":"All tests "}}"#,
                r#"{"event":"step_update","step_update":{"state":"DONE","step_type":"agent_response","text_delta":"pass."}}"#,
            ],
        );
        assert!(log.contains("▸ run_command npm test") && log.contains("│ All tests pass."));
        let (log, _) = render(
            Format::Cursor,
            &[
                r#"{"type":"tool_call","subtype":"started","tool_call":{"shellToolCall":{"args":{"command":"ls"}}}}"#,
            ],
        );
        assert!(log.contains("▸ shell ls"), "{log}");
    }

    #[test]
    fn strips_control_sequences_and_limits_the_size() {
        assert_eq!(clean("\u{1b}[31mred\u{1b}[0m\u{7}"), "red");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session.log");
        let mut transcript = Transcript::create(&path, Format::Text, 1000).unwrap();
        for n in 0..500 {
            transcript.line(&format!("line {n}"));
        }
        assert!(fs::metadata(&path).unwrap().len() <= 1000);
        assert!(fs::metadata(path.with_extension("log.1")).unwrap().len() <= 1000);
    }
}
