//! Who sends a note, so that a note can be traced back: the name and the email of the developer, and the
//! computer. They come from the environment, else from git (the settings of the project), else from the
//! sign-in of the Azure CLI.

use crate::bot::from_command;
use serde_json::{Value, json};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Who {
    pub name: String,
    pub email: String,
    pub host: String,
}

impl Who {
    /// For a line of text: `Ada Lovelace (ada@example.com)`.
    pub fn line(&self) -> String {
        match (self.name.is_empty(), self.email.is_empty()) {
            (false, false) => format!("{} ({})", self.name, self.email),
            (false, true) => self.name.clone(),
            _ => self.email.clone(),
        }
    }

    /// For a program that reads the note.
    pub fn json(&self) -> Value {
        json!({ "name": self.name, "email": self.email, "host": self.host })
    }
}

/// One line of plain text, not long.
fn plain(text: &str, longest: usize) -> Option<String> {
    let text = text.trim();
    (!text.is_empty() && text.chars().count() <= longest && !text.chars().any(char::is_control))
        .then(|| text.to_string())
}

/// Makes the developer of what was found. It needs a name or an email.
pub fn from_parts(name: Option<&str>, email: Option<&str>, host: Option<&str>) -> Option<Who> {
    let name = name.and_then(|name| plain(name, 80));
    let email = email
        .and_then(|email| plain(email, 120))
        .filter(|email| email.contains('@') && !email.contains(char::is_whitespace));
    if name.is_none() && email.is_none() {
        return None;
    }
    Some(Who {
        name: name.unwrap_or_default(),
        email: email.unwrap_or_default(),
        host: host.and_then(|host| plain(host, 80)).unwrap_or_default(),
    })
}

/// The developer who runs autopilot in this project folder. The environment goes first (for a computer
/// that runs jobs for a team), then git, then the Azure CLI, which is slow and so asked last.
pub fn find(folder: &Path) -> Option<Who> {
    let environment = |name: &str| std::env::var(name).ok();
    let mut name = environment("AUTOPILOT_DEVELOPER_NAME");
    let mut email = environment("AUTOPILOT_DEVELOPER_EMAIL");
    let here = folder.display().to_string();
    let git = |key: &str| {
        (!here.contains('"'))
            .then(|| from_command(&format!("git -C \"{here}\" config {key}"), "developer").ok())
            .flatten()
    };
    if name.is_none() {
        name = git("user.name");
    }
    if email.is_none() {
        email = git("user.email");
    }
    if !email.as_deref().is_some_and(|email| email.contains('@')) {
        email = from_command("az account show --query user.name -o tsv", "developer").ok();
        if name.is_none() && email.is_some() {
            name = from_command(
                "az ad signed-in-user show --query displayName -o tsv",
                "developer",
            )
            .ok();
        }
    }
    let host = environment("COMPUTERNAME")
        .or_else(|| environment("HOSTNAME"))
        .or_else(|| environment("HOST"));
    from_parts(name.as_deref(), email.as_deref(), host.as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_developer_needs_a_name_or_an_email_and_plain_text() {
        let who = from_parts(
            Some(" Ada Lovelace "),
            Some("ada@example.com"),
            Some("PC-1"),
        )
        .unwrap();
        assert_eq!(who.line(), "Ada Lovelace (ada@example.com)");
        assert_eq!(who.json()["email"], "ada@example.com");
        assert_eq!(from_parts(Some("Ada"), None, None).unwrap().line(), "Ada");
        assert_eq!(
            from_parts(None, Some("ada@example.com"), None)
                .unwrap()
                .line(),
            "ada@example.com"
        );
        assert_eq!(from_parts(None, None, Some("PC-1")), None);
        // Not an email, a line break, or too long: left out.
        assert_eq!(
            from_parts(Some("Ada"), Some("not an email"), None)
                .unwrap()
                .email,
            ""
        );
        assert_eq!(from_parts(Some("Ada\nLovelace"), Some("a b@c"), None), None);
        assert!(from_parts(Some(&"x".repeat(81)), None, None).is_none());
    }
}
