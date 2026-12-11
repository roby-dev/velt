use std::path::{Path, PathBuf};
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

/// A parsed `velt-activate:` link: the Velt process to bring forward and, optionally, the session
/// whose notification was clicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Activation {
    pub pid: u32,
    pub session_id: Option<usize>,
}

/// How long a clicked toast's session hand-off stays valid, so a leftover one cannot switch
/// sessions on some later, unrelated focus change.
const ACTIVATION_HANDOFF_MAX_AGE: Duration = Duration::from_secs(10);

/// The URI a toast opens when clicked, naming the Velt process and the session to show.
pub fn activation_uri(pid: u32, session_id: Option<usize>) -> String {
    match session_id {
        Some(id) => format!("{ACTIVATION_SCHEME}:{pid}/{id}"),
        None => format!("{ACTIVATION_SCHEME}:{pid}"),
    }
}

/// Reads an activation URI; the shell may upper-case the scheme or append `/`.
pub fn parse_activation(uri: &str) -> Option<Activation> {
    fn number(part: &str) -> Option<u64> {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        part.parse().ok()
    }
    let (scheme, rest) = uri.split_once(':')?;
    if !scheme.eq_ignore_ascii_case(ACTIVATION_SCHEME) {
        return None;
    }
    let mut parts = rest.trim_end_matches('/').split('/');
    let pid = number(parts.next()?).and_then(|n| u32::try_from(n).ok()).filter(|&p| p != 0)?;
    let session_id = match parts.next() {
        Some(part) => Some(usize::try_from(number(part)?).ok()?),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(Activation { pid, session_id })
}

/// Where a clicked toast leaves the session id for Velt process `pid` to pick up once focused.
pub fn activation_handoff_path(dir: &Path, pid: u32) -> PathBuf {
    dir.join(format!("velt-activate-{pid}"))
}

/// Leaves `session_id` for Velt process `pid`, before its window is brought to the front.
pub fn write_activation_handoff(dir: &Path, pid: u32, session_id: usize) -> std::io::Result<()> {
    std::fs::write(activation_handoff_path(dir, pid), session_id.to_string())
}

/// Takes the session id a clicked toast left for process `pid`, if it is recent. The file is
/// removed either way, so it is used at most once.
pub fn take_activation_handoff(dir: &Path, pid: u32) -> Option<usize> {
    let path = activation_handoff_path(dir, pid);
    let modified = std::fs::metadata(&path).ok()?.modified().ok();
    let content = std::fs::read_to_string(&path).ok();
    let _ = std::fs::remove_file(&path);
    let fresh = modified.is_some_and(|m| match m.elapsed() {
        Ok(age) => age <= ACTIVATION_HANDOFF_MAX_AGE,
        Err(_) => true,
    });
    if !fresh {
        return None;
    }
    content?.trim().parse().ok()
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
/// `session_id` names the session to show when the notification is clicked (Windows only).
pub fn send_desktop_notification(title: &str, body: &str, session_id: Option<usize>) {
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
            send_os_notification(&title, &body, session_id);
        });
}

#[cfg(target_os = "macos")]
fn send_os_notification(title: &str, body: &str, _session_id: Option<usize>) {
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
fn send_os_notification(title: &str, body: &str, session_id: Option<usize>) {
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
        .env("VELT_ACTIVATE_URI", activation_uri(std::process::id(), session_id))
        .creation_flags(CREATE_NO_WINDOW)
        .output();
}

#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
fn send_os_notification(title: &str, body: &str, _session_id: Option<usize>) {
    let _ = Command::new("notify-send").args(["--", title, body]).output();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activation_uri_round_trips_pid_and_session() {
        assert_eq!(activation_uri(4321, Some(7)), "velt-activate:4321/7");
        assert_eq!(
            parse_activation(&activation_uri(4321, Some(7))),
            Some(Activation { pid: 4321, session_id: Some(7) })
        );
        assert_eq!(activation_uri(4321, None), "velt-activate:4321");
        assert_eq!(
            parse_activation(&activation_uri(4321, None)),
            Some(Activation { pid: 4321, session_id: None })
        );
    }

    #[test]
    fn parse_activation_accepts_shell_variants() {
        assert_eq!(
            parse_activation("velt-activate:1234/"),
            Some(Activation { pid: 1234, session_id: None })
        );
        assert_eq!(
            parse_activation("VELT-ACTIVATE:1234/5/"),
            Some(Activation { pid: 1234, session_id: Some(5) })
        );
    }

    #[test]
    fn parse_activation_rejects_anything_else() {
        for uri in [
            "velt-activate:",
            "velt-activate:0",
            "velt-activate:12a",
            "velt-activate:-5",
            "velt-activate:12/x",
            "velt-activate:12/3/4",
            "other:1234",
            "1234",
        ] {
            assert_eq!(parse_activation(uri), None, "{uri}");
        }
    }

    fn scratch_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("velt-test-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn activation_handoff_is_taken_once_by_its_process() {
        let dir = scratch_dir("handoff-once");
        write_activation_handoff(&dir, 99, 5).unwrap();
        assert_eq!(take_activation_handoff(&dir, 100), None, "another process");
        assert_eq!(take_activation_handoff(&dir, 99), Some(5));
        assert_eq!(take_activation_handoff(&dir, 99), None, "taken only once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stale_activation_handoff_is_dropped() {
        let dir = scratch_dir("handoff-stale");
        write_activation_handoff(&dir, 99, 5).unwrap();
        let path = activation_handoff_path(&dir, 99);
        let old = std::time::SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
        assert_eq!(take_activation_handoff(&dir, 99), None);
        assert!(!path.exists(), "a stale handoff is removed");
        let _ = std::fs::remove_dir_all(&dir);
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
