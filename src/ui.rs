//! Colors and layout of the command line output. Text is always written through `anstream`, which removes
//! the colors when the output is not a terminal or `NO_COLOR` is set.

use crate::store::{JobStatus, Status};
use crate::worker::transcript::mark;
use anstyle::{AnsiColor, Color, Style};

const fn color(color: AnsiColor) -> Style {
    Style::new().fg_color(Some(Color::Ansi(color)))
}

pub const BOLD: Style = Style::new().bold();
pub const DIM: Style = Style::new().dimmed();
pub const GREEN: Style = color(AnsiColor::Green);
pub const RED: Style = color(AnsiColor::Red);
pub const YELLOW: Style = color(AnsiColor::Yellow);
pub const BLUE: Style = color(AnsiColor::Blue);
pub const CYAN: Style = color(AnsiColor::Cyan);
pub const MAGENTA: Style = color(AnsiColor::Magenta);
pub const HEADING: Style = color(AnsiColor::Cyan).bold();

const DEFAULT_WIDTH: usize = 100;
const MIN_WIDTH: usize = 60;
const MAX_WIDTH: usize = 160;

/// `println!` with colors that disappear in pipes.
#[macro_export]
macro_rules! say {
    ($($argument:tt)*) => {
        anstream::println!($($argument)*)
    };
}

pub fn paint(style: Style, text: impl std::fmt::Display) -> String {
    format!("{style}{text}{style:#}")
}

pub fn ok(text: impl std::fmt::Display) -> String {
    format!("{} {text}", paint(GREEN, "✓"))
}

pub fn warn(text: impl std::fmt::Display) -> String {
    format!("{} {text}", paint(YELLOW, "!"))
}

pub fn fail(text: impl std::fmt::Display) -> String {
    format!("{} {text}", paint(RED, "✗"))
}

pub fn width() -> usize {
    terminal_size::terminal_size()
        .map(|(width, _)| width.0 as usize)
        .unwrap_or(DEFAULT_WIDTH)
        .clamp(MIN_WIDTH, MAX_WIDTH)
}

/// One line of at most `limit` characters.
pub fn clip(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= limit {
        return line;
    }
    line.chars()
        .take(limit.saturating_sub(1))
        .chain(['…'])
        .collect()
}

/// `clip`, filled with spaces to exactly `width` characters, so that columns line up.
pub fn column(text: &str, width: usize) -> String {
    let text = clip(text, width);
    let fill = width.saturating_sub(text.chars().count());
    format!("{text}{}", " ".repeat(fill))
}

pub fn duration(seconds: u64) -> String {
    match seconds {
        0..=59 => format!("{seconds} s"),
        60..=3599 => format!("{} min {:02} s", seconds / 60, seconds % 60),
        _ => format!("{} h {:02} min", seconds / 3600, seconds % 3600 / 60),
    }
}

pub fn job_style(status: JobStatus) -> (&'static str, Style) {
    match status {
        JobStatus::Created => ("○", DIM),
        JobStatus::Running => ("●", BLUE),
        JobStatus::Waiting => ("◔", YELLOW),
        JobStatus::Paused => ("‖", YELLOW),
        JobStatus::Stopped => ("■", DIM),
        JobStatus::Completed => ("✓", GREEN),
        JobStatus::NeedsInput => ("?", MAGENTA),
        JobStatus::Failed => ("✗", RED),
    }
}

pub fn task_style(status: Status) -> (&'static str, Style) {
    match status {
        Status::Open => ("○", DIM),
        Status::Active => ("▶", BLUE),
        Status::Reported => ("◐", BLUE),
        Status::Delivering => ("⇡", YELLOW),
        Status::Done => ("✓", GREEN),
        Status::Blocked => ("✗", RED),
        Status::Cancelled => ("⊘", DIM),
    }
}

/// A bar of done (green), blocked (red) and remaining parts.
pub fn progress_bar(done: usize, blocked: usize, total: usize, width: usize) -> String {
    let part = |count: usize| (count * width).checked_div(total).unwrap_or(0);
    let green = part(done);
    let red = part(blocked).min(width - green);
    format!(
        "{}{}{}",
        paint(GREEN, "█".repeat(green)),
        paint(RED, "█".repeat(red)),
        paint(DIM, "░".repeat(width - green - red))
    )
}

/// A line of the worker log: the time is dimmed, and what happened sets the color.
pub fn log_line(line: &str) -> String {
    // "2026-01-31 12:00:00 message"
    let (time, message) = match line.get(..19).zip(line.get(20..)) {
        Some((time, message)) if time.starts_with("20") => (time, message),
        _ => ("", line),
    };
    let lower = message.to_lowercase();
    let style = if ["failed", "error", "conflict", "crashed", "blocked"]
        .iter()
        .any(|word| lower.contains(word))
    {
        RED
    } else if lower.contains("limit") || lower.contains("pause") || lower.contains("stay") {
        YELLOW
    } else if lower.ends_with(" done")
        || lower.starts_with("completed")
        || lower.contains("merged")
        || lower.ends_with("exit code 0")
    {
        GREEN
    } else if lower.starts_with("session ") {
        CYAN
    } else {
        Style::new()
    };
    if time.is_empty() {
        paint(style, message)
    } else {
        format!("{} {}", paint(DIM, time), paint(style, message))
    }
}

/// A line of a session transcript, colored by its mark.
pub fn transcript_line(line: &str) -> String {
    // "12:00:00 ▸ text"
    let Some((time, rest)) = line.split_once(' ') else {
        return line.to_string();
    };
    let style = match rest.chars().next() {
        Some(mark::TOOL) => CYAN,
        Some(mark::RESULT) => DIM,
        Some(mark::INFO) => MAGENTA,
        Some(mark::ERROR) => RED,
        _ => Style::new(),
    };
    format!("{} {}", paint(DIM, time), paint(style, rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_and_bars_keep_their_width() {
        assert_eq!(column("héllo wörld", 8).chars().count(), 8);
        assert_eq!(column("a\nb", 5), "a b  ");
        let bar = anstream::adapter::strip_str(&progress_bar(2, 1, 4, 20)).to_string();
        assert_eq!(bar.chars().count(), 20);
        let empty = anstream::adapter::strip_str(&progress_bar(0, 0, 0, 10)).to_string();
        assert_eq!(empty.chars().count(), 10);
    }
}
