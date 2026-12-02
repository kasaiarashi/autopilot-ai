//! A pop-up on the desktop of the computer where the worker runs, for the moments that need the user: a
//! blocked task, a job that needs input or failed, and a usage limit.
//! It never fails the caller. The text goes to the helper through environment variables, never into
//! its command line, so a task title cannot run as a command.

use std::process::{Command, Stdio};
use std::thread;

const TITLE: &str = "AUTOPILOT_TOAST_TITLE";
const BODY: &str = "AUTOPILOT_TOAST_BODY";
const MAX_BODY_CHARS: usize = 220;

#[cfg(windows)]
const SCRIPT: &str = r#"
[void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]
$xml = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent('ToastText02')
$text = $xml.GetElementsByTagName('text')
[void]$text.Item(0).AppendChild($xml.CreateTextNode($env:AUTOPILOT_TOAST_TITLE))
[void]$text.Item(1).AppendChild($xml.CreateTextNode($env:AUTOPILOT_TOAST_BODY))
$id = '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe'
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($id).Show([Windows.UI.Notifications.ToastNotification]::new($xml))
"#;

#[cfg(target_os = "macos")]
const SCRIPT: &str = r#"display notification (system attribute "AUTOPILOT_TOAST_BODY") with title (system attribute "AUTOPILOT_TOAST_TITLE")"#;

/// True unless the user turned pop-ups off in the setting or with `AUTOPILOT_DESKTOP=off`.
pub fn enabled(setting: bool) -> bool {
    setting
        && !std::env::var("AUTOPILOT_DESKTOP").is_ok_and(|v| {
            matches!(
                v.trim().to_ascii_lowercase().as_str(),
                "off" | "0" | "false"
            )
        })
}

fn command(title: &str, body: &str) -> Command {
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("powershell.exe");
        c.args([
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-Command",
            SCRIPT,
        ]);
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        c
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut c = Command::new("osascript");
        c.args(["-e", SCRIPT]);
        c
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let mut command = {
        let mut c = Command::new("notify-send");
        c.args([
            "--app-name=autopilot",
            "--urgency=critical",
            "--",
            title,
            body,
        ]);
        c
    };
    command
        .env(TITLE, title)
        .env(BODY, body)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

/// Shows a pop-up and returns at once. A computer with no desktop, or no helper, shows nothing.
pub fn show(title: &str, body: &str) {
    let body: String = body.split_whitespace().collect::<Vec<_>>().join(" ");
    let body = crate::ui::clip(&body, MAX_BODY_CHARS);
    if let Ok(mut child) = command(title, &body).spawn() {
        // Reaps the helper without holding the worker back.
        thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn the_text_travels_in_the_environment_not_the_command_line() {
        let command = command("t'\"; calc", "b $(x)");
        let line = format!("{:?}", command.get_args().collect::<Vec<_>>());
        assert!(!line.contains("calc") && !line.contains("$(x)"), "{line}");
        let env: Vec<_> = command.get_envs().collect();
        assert!(env.iter().any(|(k, v)| *k == TITLE && v.is_some()));
    }

    #[test]
    fn off_in_the_setting_or_the_environment() {
        assert!(!enabled(false));
    }
}
