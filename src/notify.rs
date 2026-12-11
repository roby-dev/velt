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

/// URI scheme a clicked Windows toast opens to bring Velt's window to the front.
pub const ACTIVATION_SCHEME: &str = "velt-activate";
/// Flag the activation protocol handler passes to `velt.exe`, followed by the opened URI.
pub const ACTIVATE_FLAG: &str = "--activate";

/// The URI a toast opens when clicked, naming the Velt process to bring forward.
pub fn activation_uri(pid: u32) -> String {
    format!("{ACTIVATION_SCHEME}:{pid}")
}

/// Reads the process id from an activation URI; the shell may upper-case the scheme or append `/`.
pub fn parse_activation_pid(uri: &str) -> Option<u32> {
    let (scheme, rest) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case(ACTIVATION_SCHEME) {
        return None;
    }
    let digits = rest.trim_end_matches('/');
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok().filter(|&pid| pid != 0)
}

/// Brings the window of Velt process `pid` to the front. It runs in the short-lived process the
/// toast's protocol handler starts, which Windows lets take the foreground. Windows of any other
/// program are left alone, because any web page can open a `velt-activate:` link.
#[cfg(target_os = "windows")]
pub fn activate_window(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, HWND, LPARAM};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
        PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetWindow, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        SetForegroundWindow, ShowWindow, GW_OWNER, SW_RESTORE,
    };

    struct Search {
        pid: u32,
        found: HWND,
    }

    unsafe extern "system" fn visit(hwnd: HWND, lparam: LPARAM) -> i32 {
        let search = unsafe { &mut *(lparam as *mut Search) };
        let mut owner_pid = 0u32;
        unsafe { GetWindowThreadProcessId(hwnd, &mut owner_pid) };
        let top_level = unsafe { GetWindow(hwnd, GW_OWNER) }.is_null();
        if owner_pid == search.pid && top_level && unsafe { IsWindowVisible(hwnd) } != 0 {
            search.found = hwnd;
            return 0;
        }
        1
    }

    let Ok(own_exe) = std::env::current_exe() else {
        return false;
    };
    let target_exe = unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return false;
        }
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len);
        CloseHandle(process);
        if ok == 0 {
            return false;
        }
        String::from_utf16_lossy(&buf[..len as usize])
    };
    if !target_exe.eq_ignore_ascii_case(&own_exe.to_string_lossy()) {
        return false;
    }

    let mut search = Search { pid, found: std::ptr::null_mut() };
    unsafe { EnumWindows(Some(visit), &mut search as *mut Search as LPARAM) };
    if search.found.is_null() {
        return false;
    }
    unsafe {
        if IsIconic(search.found) != 0 {
            ShowWindow(search.found, SW_RESTORE);
        }
        SetForegroundWindow(search.found) != 0
    }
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
$launch = ''
if ($env:VELT_EXE) {
    $proto = 'HKCU:\Software\Classes\velt-activate'
    if (-not (Test-Path "$proto\shell\open\command")) { New-Item -Path "$proto\shell\open\command" -Force | Out-Null }
    Set-ItemProperty -Path $proto -Name '(default)' -Value 'URL:Velt activation'
    Set-ItemProperty -Path $proto -Name 'URL Protocol' -Value ''
    Set-ItemProperty -Path "$proto\shell\open\command" -Name '(default)' -Value ('"' + $env:VELT_EXE + '" --activate "%1"')
    $launch = " activationType='protocol' launch='$($env:VELT_ACTIVATE_URI)'"
}
[Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
[Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime] | Out-Null
$xml = New-Object Windows.Data.Xml.Dom.XmlDocument
$xml.LoadXml("<toast$launch><visual><binding template='ToastGeneric'><text>$($env:VELT_NOTIFY_TITLE)</text><text>$($env:VELT_NOTIFY_BODY)</text></binding></visual></toast>")
$toast = New-Object Windows.UI.Notifications.ToastNotification $xml
[Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('Velt').Show($toast)
"#;
    let _ = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", script])
        .env("VELT_NOTIFY_TITLE", xml_title)
        .env("VELT_NOTIFY_BODY", xml_body)
        .env("VELT_EXE", std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_default())
        .env("VELT_ACTIVATE_URI", activation_uri(std::process::id()))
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
    fn activation_uri_round_trips_the_pid() {
        assert_eq!(activation_uri(4321), "velt-activate:4321");
        assert_eq!(parse_activation_pid(&activation_uri(4321)), Some(4321));
    }

    #[test]
    fn parse_activation_pid_accepts_shell_variants() {
        assert_eq!(parse_activation_pid("velt-activate:1234/"), Some(1234));
        assert_eq!(parse_activation_pid("VELT-ACTIVATE:1234"), Some(1234));
    }

    #[test]
    fn parse_activation_pid_rejects_anything_else() {
        assert_eq!(parse_activation_pid("velt-activate:"), None);
        assert_eq!(parse_activation_pid("velt-activate:0"), None);
        assert_eq!(parse_activation_pid("velt-activate:12a"), None);
        assert_eq!(parse_activation_pid("velt-activate:-5"), None);
        assert_eq!(parse_activation_pid("other:1234"), None);
        assert_eq!(parse_activation_pid("1234"), None);
    }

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
