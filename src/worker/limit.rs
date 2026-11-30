//! Finds a usage limit or an empty account in the end of a session's output.

use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, TimeZone, Utc};
use regex::Regex;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::LazyLock;

const TAIL_BYTES: u64 = 4096;
const MAX_LINE_CHARS: usize = 300;

#[derive(Debug, Clone, PartialEq)]
pub enum Limit {
    /// The agent can be used again later. `reset` is the time that the message names.
    Rate {
        line: String,
        reset: Option<DateTime<Local>>,
    },
    /// The account has no credit left. Waiting does not help.
    Credit { line: String },
}

fn regex(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a fixed pattern is valid")
}

static RATE: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)usage limit reached|(?:hit|reached) your (?:[\w-]+ )?(?:usage |rate )?limit|limit reached|rate[_ -]?limit(?:ed| exceeded| reached| error|_error)|out of (?:extra )?usage|too many requests|resource[_ ]exhausted|quota exceeded",
    )
});
static CREDIT: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)credit balance is too low|insufficient[_ ]?(?:credits?|balance|quota)|out of credits?|billing[_ ]?(?:error|hard[_ ]?limit)|spend limit (?:reached|exceeded)|monthly (?:usage|spend) limit|exceeded your current quota",
    )
});
// "usage limit reached|1760000000": Unix seconds or milliseconds after a pipe.
static EPOCH: LazyLock<Regex> = LazyLock::new(|| regex(r"\|\s*(\d{10,13})\b"));
// "resets 3pm", "resets at 10:30pm (Europe/Paris)", "resets Nov 17, 3pm".
static CLOCK: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)resets?\s+(?:at\s+)?(?:(?P<month>[a-z]{3})[a-z]*\.?\s+(?P<day>\d{1,2}),?\s+(?:at\s+)?)?(?P<hour>\d{1,2})(?::(?P<minute>\d{2}))?\s*(?P<half>am|pm)(?:\s*\((?P<zone>[^)]+)\))?",
    )
});
// "resets in 3h 20m", "try again in 45 minutes".
static AFTER: LazyLock<Regex> = LazyLock::new(|| {
    regex(
        r"(?i)(?:resets?|try again|retry)\s+(?:in|after)\s+(?:(?P<hours>\d+)\s*h(?:ours?|rs?)?\b)?[\s,]*(?:(?P<minutes>\d+)\s*m(?:in(?:ute)?s?)?\b)?[\s,]*(?:(?P<seconds>\d+)\s*s(?:ec(?:ond)?s?)?\b)?",
    )
});

/// The end of a file. Empty when the file is missing.
pub fn tail(path: &Path) -> String {
    let read = || -> std::io::Result<Vec<u8>> {
        let mut file = File::open(path)?;
        let length = file.metadata()?.len();
        file.seek(SeekFrom::Start(length.saturating_sub(TAIL_BYTES)))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    };
    read()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

/// The last limit message in the text. Call it only for a session that failed: a successful session may
/// write about rate limits as part of its work.
pub fn detect(text: &str, now: DateTime<Local>, patterns: &[String]) -> Option<Limit> {
    // A pattern that does not compile is refused when the worker starts.
    let extra: Vec<Regex> = patterns.iter().filter_map(|p| Regex::new(p).ok()).collect();
    text.lines().rev().find_map(|line| {
        let line = line.trim();
        let short = || line.chars().take(MAX_LINE_CHARS).collect::<String>();
        if CREDIT.is_match(line) {
            Some(Limit::Credit { line: short() })
        } else if RATE.is_match(line) || extra.iter().any(|pattern| pattern.is_match(line)) {
            Some(Limit::Rate {
                line: short(),
                reset: reset_time(line, now),
            })
        } else {
            None
        }
    })
}

fn reset_time(line: &str, now: DateTime<Local>) -> Option<DateTime<Local>> {
    if let Some(found) = EPOCH.captures(line) {
        let value: i64 = found[1].parse().ok()?;
        let seconds = if value > 99_999_999_999 {
            value / 1000
        } else {
            value
        };
        return DateTime::<Utc>::from_timestamp(seconds, 0).map(|t| t.with_timezone(&Local));
    }
    if let Some(found) = CLOCK.captures(line) {
        // An unknown or missing zone means the local zone.
        return match found
            .name("zone")
            .and_then(|zone| zone.as_str().trim().parse::<chrono_tz::Tz>().ok())
        {
            Some(zone) => clock_time(&found, now.with_timezone(&zone)),
            None => clock_time(&found, now),
        };
    }
    let found = AFTER.captures(line)?;
    let number = |name: &str| {
        found
            .name(name)
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .filter(|n| *n < 1_000_000)
    };
    let parts = [number("hours"), number("minutes"), number("seconds")];
    if parts.iter().all(Option::is_none) {
        return None;
    }
    let [hours, minutes, seconds] = parts.map(Option::unwrap_or_default);
    Some(now + Duration::seconds(hours * 3600 + minutes * 60 + seconds))
}

fn clock_time<Z: TimeZone>(found: &regex::Captures, now: DateTime<Z>) -> Option<DateTime<Local>> {
    let mut hour: u32 = found["hour"].parse::<u32>().ok()? % 12;
    if found["half"].eq_ignore_ascii_case("pm") {
        hour += 12;
    }
    let minute: u32 = match found.name("minute") {
        Some(minute) => minute.as_str().parse().ok()?,
        None => 0,
    };
    let zone = now.timezone();
    let at = |date: NaiveDate| {
        let local = date.and_hms_opt(hour, minute, 0)?;
        zone.from_local_datetime(&local).earliest()
    };
    let reset = match found.name("month") {
        Some(month) => {
            let day = &found["day"];
            let in_year = |year: i32| {
                NaiveDate::parse_from_str(&format!("{} {day} {year}", month.as_str()), "%b %d %Y")
                    .ok()
            };
            let this_year = at(in_year(now.year())?)?;
            if this_year < now.clone() - Duration::days(1) {
                at(in_year(now.year() + 1)?)?
            } else {
                this_year
            }
        }
        None => {
            let today = at(now.date_naive())?;
            if today <= now {
                at(now.date_naive().succ_opt()?)?
            } else {
                today
            }
        }
    };
    Some(reset.with_timezone(&Local))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 3, 10, 12, 0, 0).unwrap()
    }

    fn reset(line: &str) -> Option<DateTime<Local>> {
        match detect(line, now(), &[]) {
            Some(Limit::Rate { reset, .. }) => reset,
            other => panic!("not a rate limit: {line} -> {other:?}"),
        }
    }

    #[test]
    fn reads_reset_times() {
        let at = |d, h, m| Some(Local.with_ymd_and_hms(2026, 3, d, h, m, 0).unwrap());
        assert_eq!(reset("You've hit your limit · resets 3pm"), at(10, 15, 0));
        assert_eq!(reset("usage limit reached, resets 9:30am"), at(11, 9, 30));
        assert_eq!(
            reset("Usage limit reached, resets Mar 12, 3pm"),
            at(12, 15, 0)
        );
        assert_eq!(
            reset("rate limit exceeded, try again in 1h 30m"),
            at(10, 13, 30)
        );
        assert_eq!(
            reset("Claude AI usage limit reached|1760000000").map(|t| t.timestamp()),
            Some(1_760_000_000)
        );
        assert_eq!(
            reset("You've hit your limit · resets 3pm (UTC)").map(|t| t.with_timezone(&Utc)),
            Some(Utc.with_ymd_and_hms(2026, 3, 10, 15, 0, 0).unwrap()).map(|t| if t <= now() {
                t + Duration::days(1)
            } else {
                t
            })
        );
        assert_eq!(reset("429 Too Many Requests"), None);
    }

    #[test]
    fn separates_credit_errors_and_ordinary_output() {
        assert!(matches!(
            detect("Credit balance is too low", now(), &[]),
            Some(Limit::Credit { .. })
        ));
        assert_eq!(detect("added a rate limiter to the API", now(), &[]), None);
        let own = ["come back tomorrow".to_string()];
        assert!(detect("please come back tomorrow", now(), &own).is_some());
        assert_eq!(detect("", now(), &[]), None);
    }
}
