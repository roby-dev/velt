use std::process::Command;
use std::thread;
use std::time::Duration;

/// Minimum elapsed command duration before Velt sends a completion notification when unfocused.
pub const LONG_COMMAND_NOTIFY_THRESHOLD: Duration = Duration::from_secs(10);

/// A pending desktop notification emitted by a terminal session (OSC 9/777/99, BEL, or long command).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopNotification {
    pub title: String,
    pub body: String,
}

/// Strips control characters, collapses newlines/tabs into single spaces, and caps length.
pub fn sanitize_notification_text(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    let mut count = 0usize;
    for ch in raw.chars() {
        let mapped = if ch == '\r' || ch == '\n' || ch == '\t' {
            ' '
        } else if ch.is_control() {
            continue;
        } else {
            ch
        };
        if mapped == ' ' {
            if prev_space || out.is_empty() {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= max_chars {
            out.push('…');
            break;
        }
        out.push(mapped);
        count += 1;
    }
    out.trim_end().to_string()
}

/// Escapes XML special characters for Windows ToastNotification payloads.
pub fn escape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Dispatches a native OS desktop notification on a background thread (zero extra crates).
pub fn send_desktop_notification(title: &str, body: &str) {
    let clean_title = sanitize_notification_text(title, 80);
    let clean_body = sanitize_notification_text(body, 180);
    if clean_title.is_empty() && clean_body.is_empty() {
        return;
    }
    let title = if clean_title.is_empty() {
        "Velt".to_string()
    } else {
        clean_title
    };
    let body = if clean_body.is_empty() {
        title.clone()
    } else {
        clean_body
    };

    let _ = thread::Builder::new()
        .name("velt-notify".into())
        .spawn(move || {
            send_os_notification(&title, &body);
        });
}

#[cfg(target_os = "macos")]
fn send_os_notification(title: &str, body: &str) {
    let _ = Command::new("osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e",
            "end run",
            "--",
            title,
            body,
        ])
        .output();
}

#[cfg(target_os = "windows")]
fn send_os_notification(title: &str, body: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let xml_title = escape_xml(title);
    let xml_body = escape_xml(body);
    let script = r#"
$ErrorActionPreference = 'SilentlyContinue'
$key = 'HKCU:\Software\Classes\AppUserModelId\Velt'
if (-not (Test-Path $key)) { New-Item -Path $key -Force | Out-Null }
Set-ItemProperty -Path $key -Name DisplayName -Value 'Velt'
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument
$xml.LoadXml("<toast><visual><binding template='ToastGeneric'><text>$($env:VELT_NOTIFY_TITLE)</text><text>$($env:VELT_NOTIFY_BODY)</text></binding></visual></toast>")
$toast = New-Object Windows.UI.Notifications.ToastNotification $xml
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Velt').Show($toast)
"#;
    let _ = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script])
        .env("VELT_NOTIFY_TITLE", xml_title)
        .env("VELT_NOTIFY_BODY", xml_body)
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
fn send_os_notification(title: &str, body: &str) {
    let _ = Command::new("notify-send").args(["--", title, body]).output();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_notification_text_strips_controls_and_truncates() {
        assert_eq!(
            sanitize_notification_text("  hello\x07\n\tworld  ", 40),
            "hello world"
        );
        assert_eq!(sanitize_notification_text("abcdefghij", 5), "abcde…");
    }

    #[test]
    fn escape_xml_handles_special_chars() {
        assert_eq!(
            escape_xml(r#"<build & "test"> 'ok'"#),
            "&lt;build &amp; &quot;test&quot;&gt; &apos;ok&apos;"
        );
    }
}
