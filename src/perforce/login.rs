//! How long the Perforce login still holds, so that the user can renew it before it stops the work.

use super::{field, run};
use crate::store::{self, Home};
use anyhow::Result;
use chrono::{Local, TimeDelta};
use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

/// `status` must answer soon, also when the server does not.
const TIMEOUT: Duration = Duration::from_secs(5);
const HOUR: u64 = 3600;
/// From this time on, `status` says in red that the login ends.
const SHOWN_SECONDS: u64 = 3 * 24 * HOUR;
/// From this time on, a note is sent.
const NOTE_SECONDS: u64 = 24 * HOUR;

#[derive(Debug, PartialEq, Eq)]
pub enum Login {
    /// The ticket holds for this many seconds more.
    Left(u64),
    /// A person must log in now.
    Expired,
}

impl Login {
    /// What the user must hear, when it is time for that.
    pub fn warning(&self) -> Option<String> {
        match *self {
            Login::Expired => Some("Perforce login has expired: run `p4 login`".to_string()),
            Login::Left(seconds) if seconds <= SHOWN_SECONDS => Some(format!(
                "Perforce login expires in {} ({}): run `p4 login`",
                span(seconds),
                until(seconds)
            )),
            Login::Left(_) => None,
        }
    }
}

/// A length of time, rounded down: never more than there is.
pub fn span(seconds: u64) -> String {
    let (count, unit) = match seconds {
        s if s >= 48 * HOUR => (s / (24 * HOUR), "day"),
        s if s >= HOUR => (s / HOUR, "hour"),
        s => (s / 60, "minute"),
    };
    format!("{count} {unit}{}", if count == 1 { "" } else { "s" })
}

fn until(seconds: u64) -> String {
    let then = Local::now() + TimeDelta::seconds(seconds.min(i64::MAX as u64 / 1000) as i64);
    then.format("%d %b %H:%M").to_string()
}

/// `None` when there is nothing to say: no `p4`, a server that does not answer, or no ticket that ends.
pub fn check(folder: &Path, scratch: &Path) -> Option<Login> {
    let answer = run(folder, scratch, &["-ztag", "login", "-s"], None, TIMEOUT).ok()?;
    if answer.succeeded {
        return left(&answer.output).map(Login::Left);
    }
    let said = format!("{} {}", answer.output, answer.errors);
    super::submit::needs_login(&said).then_some(Login::Expired)
}

fn left(output: &str) -> Option<u64> {
    field(output, "TicketExpiration")?.parse().ok()
}

/// The warning to send as a note now: once for each ticket, whatever the number of workers.
pub fn due_note(home: &Home, folder: &Path, scratch: &Path) -> Result<Option<String>> {
    let Some(login @ Login::Left(seconds)) = check(folder, scratch) else {
        return Ok(None);
    };
    if seconds > NOTE_SECONDS {
        return Ok(None);
    }
    let answer = run(folder, scratch, &["-ztag", "info"], None, TIMEOUT)?;
    let value = |name| field(&answer.output, name).unwrap_or_default();
    let who = format!("{} {}", value("serverAddress"), value("userName"));
    let ends = Local::now().timestamp() + seconds as i64;
    let _guard = store::lock(&home.root().join("p4-login.lock"))?;
    let noted = home.root().join("p4-login-noted.json");
    let mut all: BTreeMap<String, i64> = store::read_json(&noted)?.unwrap_or_default();
    // The same ticket gives nearly the same end each time it is asked for.
    if all
        .get(&who)
        .is_some_and(|before| (before - ends).abs() < HOUR as i64)
    {
        return Ok(None);
    }
    all.insert(who, ends);
    store::write_json(&noted, &all)?;
    Ok(login.warning())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ticket_time_is_read_and_warned_of_when_it_is_near() {
        let output =
            "... User someone\n... TicketExpiration 2433691\n... AuthedBy UnlockedTicket\n";
        assert_eq!(left(output), Some(2_433_691));
        assert_eq!(left("... User someone\n"), None);
        assert_eq!(Login::Left(2_433_691).warning(), None);
        let near = Login::Left(2 * 24 * HOUR + 5).warning().unwrap();
        assert!(near.contains("expires in 2 days"), "{near}");
        assert!(Login::Expired.warning().unwrap().contains("has expired"));
        assert_eq!(span(47 * HOUR), "47 hours");
        assert_eq!(span(HOUR), "1 hour");
        assert_eq!(span(59), "0 minutes");
    }
}
