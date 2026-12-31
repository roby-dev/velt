use crate::complete::strip_verbatim_prefix;
use crate::config::{format_hex_color, parse_hex_color};
use crate::theme::Rgb;
use std::collections::HashSet;
use std::fs::{self, File, TryLockError};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Command-line flag naming the workspace slot a relaunched Velt must reopen.
pub const SLOT_FLAG: &str = "--workspace-slot";

const STATE_FILE: &str = "state.tsv";
/// Newer state saved while another program kept `state.tsv` from being replaced.
const PENDING_STATE_FILE: &str = "state.pending.tsv";

/// How often a file briefly held by an antivirus or backup tool is tried again.
const BUSY_RETRIES: u32 = 5;
const BUSY_RETRY_DELAY: Duration = Duration::from_millis(20);

/// How long session changes may stay unsaved before they are written in the background.
pub const AUTOSAVE_INTERVAL: Duration = Duration::from_secs(30);

/// Saved metadata + transcript for a single terminal session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedSession {
    pub id: usize,
    pub title: String,
    pub shell_program: String,
    pub cwd: PathBuf,
    pub transcript: String,
    pub custom_accent: Option<Rgb>,
}

/// Complete persisted workspace snapshot (open sessions, active index, split panes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSnapshot {
    pub active: usize,
    pub split_pair: Option<(usize, usize)>,
    pub sessions: Vec<SavedSession>,
}

/// Returns the default local directory where workspace state and transcripts are stored.
pub fn default_workspace_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(|p| PathBuf::from(p).join("my-warp").join("workspace"))
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|p| PathBuf::from(p).join(".my-warp").join("workspace"))
            })
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|p| {
            PathBuf::from(p)
                .join("Library")
                .join("Application Support")
                .join("my-warp")
                .join("workspace")
        })
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        std::env::var_os("HOME").map(|p| {
            PathBuf::from(p)
                .join(".local")
                .join("share")
                .join("my-warp")
                .join("workspace")
        })
    }
}

/// Saves the workspace snapshot (session list, active index, split state, and transcripts) locally.
///
/// Replacing `state.tsv` is the commit point: until then the previous state and its transcripts
/// stay untouched, so a save that fails or is cut short leaves the last good workspace.
pub fn save_workspace(dir: &Path, snapshot: &WorkspaceSnapshot) -> io::Result<()> {
    fs::create_dir_all(dir)?;

    let split_str = match snapshot.split_pair {
        Some((l, r)) => format!("{l},{r}"),
        None => "none".to_string(),
    };
    let mut state = format!(
        "# my-warp workspace state\nactive={}\nsplit={}\n",
        snapshot.active, split_str
    );

    let mut referenced = HashSet::new();
    for sess in &snapshot.sessions {
        let transcript_file = transcript_file_name(&sess.transcript);
        let path = dir.join(&transcript_file);
        // Files are named after their content, so an unchanged session is not written again
        let already_saved = path
            .metadata()
            .is_ok_and(|m| m.is_file() && m.len() == sess.transcript.len() as u64);
        if !already_saved {
            write_atomic(&path, sess.transcript.as_bytes())?;
        }
        let accent_str = sess
            .custom_accent
            .map(format_hex_color)
            .unwrap_or_default();
        state.push_str(&format!(
            "session\t{}\t{}\t{}\t{}\t{}\t{}\n",
            sess.id,
            sanitize(&sess.title),
            sanitize(&sess.shell_program),
            sanitize(&sess.cwd.to_string_lossy()),
            transcript_file,
            accent_str,
        ));
        referenced.insert(transcript_file);
    }

    if write_atomic(&dir.join(STATE_FILE), state.as_bytes()).is_ok() {
        let _ = fs::remove_file(dir.join(PENDING_STATE_FILE));
    } else {
        write_atomic(&dir.join(PENDING_STATE_FILE), state.as_bytes())?;
        // The old state stays valid, so its transcripts must stay too
        let Ok(old_state) = fs::read(dir.join(STATE_FILE)) else {
            return Ok(());
        };
        let old_state = String::from_utf8_lossy(&old_state);
        referenced.extend(parse_sessions(&old_state).map(|row| row[4].to_string()));
    }
    remove_unreferenced_transcripts(dir, &referenced);
    Ok(())
}

/// Splits the session rows of a state file into their fields. Every row has at least five.
fn parse_sessions(state: &str) -> impl Iterator<Item = Vec<&str>> {
    state
        .lines()
        .filter_map(|line| line.trim_start().strip_prefix("session\t"))
        .map(|row| row.splitn(6, '\t').collect::<Vec<_>>())
        .filter(|row| row.len() >= 5)
}

fn transcript_file_name(transcript: &str) -> String {
    let mut hasher = DefaultHasher::new();
    transcript.hash(&mut hasher);
    format!("session_{:016x}.txt", hasher.finish())
}

/// Writes `bytes` to a temporary sibling and renames it over `path` once it is on disk.
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let written = File::create(&tmp)
        .and_then(|mut file| {
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| replace_file(&tmp, path));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Renames `tmp` over `path`, trying again while another program briefly holds `path`.
fn replace_file(tmp: &Path, path: &Path) -> io::Result<()> {
    retry_while_busy(|| fs::rename(tmp, path), |_| path.is_file())
}

fn retry_while_busy<T>(
    mut attempt: impl FnMut() -> io::Result<T>,
    is_busy: impl Fn(&io::Error) -> bool,
) -> io::Result<T> {
    for _ in 0..BUSY_RETRIES {
        match attempt() {
            Err(e) if is_busy(&e) => thread::sleep(BUSY_RETRY_DELAY),
            result => return result,
        }
    }
    attempt()
}

/// Closed sessions must not accumulate on disk. Only call once the new state is saved.
fn remove_unreferenced_transcripts(dir: &Path, referenced: &HashSet<String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let is_transcript =
            name.starts_with("session_") && (name.ends_with(".txt") || name.ends_with(".txt.tmp"));
        if is_transcript && !referenced.contains(&name) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// A workspace directory owned by one Velt window, so open windows never overwrite each other.
///
/// Slot 1 is the original directory; more windows use `workspace-2`, `workspace-3` and so on.
/// Ownership is an OS file lock, which the system drops even if Velt crashes.
#[derive(Debug)]
pub struct WorkspaceSlot {
    number: usize,
    dir: PathBuf,
    /// `None` when the filesystem cannot lock files: the slot still works, without exclusivity.
    _lock: Option<File>,
}

impl WorkspaceSlot {
    /// Claims `preferred` if it is free, otherwise the first slot no other window owns.
    pub fn claim(base: &Path, preferred: Option<usize>) -> Self {
        let mut number = preferred.filter(|n| *n > 0).unwrap_or(1);
        let mut next = 1;
        loop {
            let dir = slot_dir(base, number);
            let _lock = match lock_dir(&dir) {
                Ok(lock) => Some(lock),
                Err(TryLockError::WouldBlock) => {
                    number = next;
                    next += 1;
                    continue;
                }
                Err(TryLockError::Error(_)) => None,
            };
            return Self { number, dir, _lock };
        }
    }

    pub fn number(&self) -> usize {
        self.number
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
}

fn slot_dir(base: &Path, number: usize) -> PathBuf {
    if number == 1 {
        return base.to_path_buf();
    }
    let mut name = base.file_name().unwrap_or_default().to_owned();
    name.push(format!("-{number}"));
    base.with_file_name(name)
}

fn lock_dir(dir: &Path) -> Result<File, TryLockError> {
    let open = || {
        fs::create_dir_all(dir)?;
        File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("window.lock"))
    };
    let file = open().map_err(TryLockError::Error)?;
    file.try_lock()?;
    Ok(file)
}

/// Reads the slot requested with [`SLOT_FLAG`] from the command line.
pub fn requested_slot(args: &[String]) -> Option<usize> {
    let flag = args.iter().position(|a| a == SLOT_FLAG)?;
    args.get(flag + 1)?.parse().ok()
}

/// Decides when this window's workspace is written, and writes it off the UI thread.
pub struct WorkspaceStore {
    base: PathBuf,
    slot: WorkspaceSlot,
    restored: Option<WorkspaceSnapshot>,
    unreadable: Option<io::Error>,
    wake: Arc<dyn Fn() + Send + Sync>,
    due: Option<Instant>,
    in_flight: Option<Receiver<io::Result<()>>>,
    /// The user already knows that closing now loses the latest changes.
    close_warned: bool,
}

impl WorkspaceStore {
    /// Claims a slot and reads what it holds. A slot whose state cannot be read right now is left
    /// untouched, and the window uses the next one.
    pub fn open(
        base: PathBuf,
        preferred_slot: Option<usize>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let mut slot = WorkspaceSlot::claim(&base, preferred_slot);
        let mut unreadable = None;
        // Kept locked meanwhile, so that claiming again cannot return them
        let mut skipped = Vec::new();
        let restored = loop {
            match read_state(slot.dir()) {
                Ok(state) => break state.and_then(|s| parse_workspace(slot.dir(), &s)),
                Err(e) => unreadable = Some(e),
            }
            let next = WorkspaceSlot::claim(&base, None);
            if next.number() == slot.number() {
                break None;
            }
            skipped.push(std::mem::replace(&mut slot, next));
        };
        Self {
            base,
            slot,
            restored,
            unreadable,
            wake,
            due: None,
            in_flight: None,
            close_warned: false,
        }
    }

    /// Hands over the sessions saved by the last window that used this slot.
    pub fn take_restored(&mut self) -> Option<WorkspaceSnapshot> {
        self.restored.take()
    }

    /// Why an earlier workspace was skipped, if it was.
    pub fn take_unreadable(&mut self) -> Option<io::Error> {
        self.unreadable.take()
    }

    /// Notes a change that may wait up to [`AUTOSAVE_INTERVAL`] to be written.
    pub fn changed(&mut self, now: Instant) {
        self.due.get_or_insert(now + AUTOSAVE_INTERVAL);
    }

    /// Asks for a background save as soon as possible.
    pub fn save_soon(&mut self, now: Instant) {
        self.due = Some(now);
    }

    /// When the event loop must call [`Self::tick`] again. `None` while a save runs, because its
    /// end wakes the loop by itself.
    pub fn next_due(&self) -> Option<Instant> {
        self.due.filter(|_| self.in_flight.is_none())
    }

    /// Starts a background save when one is due.
    pub fn tick(&mut self, now: Instant, snapshot: impl FnOnce() -> WorkspaceSnapshot) {
        if self.next_due().is_none_or(|due| due > now) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let dir = self.slot.dir().to_path_buf();
        let wake = self.wake.clone();
        let snapshot = snapshot();
        let started = thread::Builder::new()
            .name("workspace-save".into())
            .spawn(move || {
                let _ = tx.send(save_workspace(&dir, &snapshot));
                wake();
            })
            .is_ok();
        if started {
            self.in_flight = Some(rx);
            self.due = None;
        } else {
            self.due = Some(now + AUTOSAVE_INTERVAL);
        }
    }

    /// Returns the outcome of a background save that just ended. A failed one is retried later.
    pub fn poll(&mut self, now: Instant) -> Option<io::Result<()>> {
        let result = match self.in_flight.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(io::Error::other("the save stopped unexpectedly"))
            }
        };
        self.in_flight = None;
        self.after_save(&result, now);
        Some(result)
    }

    /// Saves before returning. Waits for a running save first, so older data never lands last.
    pub fn save_now(&mut self, snapshot: &WorkspaceSnapshot) -> io::Result<()> {
        if let Some(running) = self.in_flight.take() {
            let _ = running.recv();
        }
        self.due = None;
        let result = save_workspace(self.slot.dir(), snapshot);
        self.after_save(&result, Instant::now());
        result
    }

    /// Saves before the window closes. `Err` means the window must stay open and show the
    /// problem; asking again closes it even if saving still fails.
    pub fn save_before_close(&mut self, snapshot: &WorkspaceSnapshot) -> io::Result<()> {
        let result = self.save_now(snapshot);
        if result.is_err() && std::mem::replace(&mut self.close_warned, true) {
            return Ok(());
        }
        result
    }

    fn after_save(&mut self, result: &io::Result<()>, now: Instant) {
        if result.is_ok() {
            self.close_warned = false;
        } else {
            self.changed(now);
        }
    }

    /// Frees this window's slot while `relaunch` starts the Velt that takes it over, and claims it
    /// back if that fails.
    pub fn hand_over<E>(
        &mut self,
        relaunch: impl FnOnce(&[String]) -> Result<(), E>,
    ) -> Result<(), E> {
        let number = self.slot.number();
        self.slot._lock = None;
        let result = relaunch(&[SLOT_FLAG.to_string(), number.to_string()]);
        if result.is_err() {
            self.slot = WorkspaceSlot::claim(&self.base, Some(number));
        }
        result
    }
}

/// Loads a previously saved workspace snapshot, if present and non-empty.
pub fn load_workspace(dir: &Path) -> Option<WorkspaceSnapshot> {
    parse_workspace(dir, &read_state(dir).ok()??)
}

/// Reads the newest saved state. `Ok(None)` means nothing was ever saved in `dir`; an error means
/// something is there that cannot be read right now.
fn read_state(dir: &Path) -> io::Result<Option<String>> {
    let modified = |name: &str| dir.join(name).metadata().and_then(|m| m.modified()).ok();
    let pending = modified(PENDING_STATE_FILE);
    let name = if pending.is_some() && pending >= modified(STATE_FILE) {
        PENDING_STATE_FILE
    } else {
        STATE_FILE
    };
    let not_found = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    match retry_while_busy(|| fs::read(dir.join(name)), |e| !not_found(e)) {
        Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
        Err(e) if not_found(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

fn parse_workspace(dir: &Path, content: &str) -> Option<WorkspaceSnapshot> {

    let mut active = 0usize;
    let mut split_pair = None;
    let mut sessions = Vec::new();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(val) = line.strip_prefix("active=") {
            if let Ok(a) = val.trim().parse::<usize>() {
                active = a;
            }
            continue;
        }
        if let Some(val) = line.strip_prefix("split=") {
            if let Some((l, r)) = val.trim().split_once(',') {
                if let (Ok(li), Ok(ri)) = (l.parse::<usize>(), r.parse::<usize>()) {
                    split_pair = Some((li, ri));
                }
            }
        }
    }

    for parts in parse_sessions(content) {
        let id = parts[0].parse::<usize>().unwrap_or(sessions.len() + 1);
        let title = parts[1].to_string();
        let shell_program = parts[2].to_string();
        let cwd = strip_verbatim_prefix(PathBuf::from(parts[3]));
        let transcript = fs::read_to_string(dir.join(parts[4])).unwrap_or_default();
        let custom_accent = parts.get(5).and_then(|s| parse_hex_color(s.trim()));
        sessions.push(SavedSession {
            id,
            title,
            shell_program,
            cwd,
            transcript,
            custom_accent,
        });
    }

    if sessions.is_empty() {
        return None;
    }

    if active >= sessions.len() {
        active = sessions.len() - 1;
    }
    if let Some((l, r)) = split_pair {
        if l >= sessions.len() || r >= sessions.len() || l == r {
            split_pair = None;
        }
    }

    Some(WorkspaceSnapshot {
        active,
        split_pair,
        sessions,
    })
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\t' || c == '\r' || c == '\n' { ' ' } else { c })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_reloads_multiple_sessions_with_transcripts_and_split() {
        let dir = std::env::temp_dir().join("my_warp_workspace_test");
        let _ = fs::remove_dir_all(&dir);

        let snap = WorkspaceSnapshot {
            active: 2,
            split_pair: Some((1, 2)),
            sessions: vec![
                SavedSession {
                    id: 1,
                    title: "API".into(),
                    shell_program: "pwsh.exe".into(),
                    cwd: PathBuf::from(r"D:\FUENTES\api"),
                    transcript: "cargo run\nListening on :8080".into(),
                    custom_accent: Some(Rgb::new(0xA8, 0x8B, 0xD6)),
                },
                SavedSession {
                    id: 2,
                    title: "Frontend".into(),
                    shell_program: "powershell.exe".into(),
                    cwd: PathBuf::from(r"D:\FUENTES\web"),
                    transcript: "npm run dev\nhttp://localhost:3000".into(),
                    custom_accent: None,
                },
                SavedSession {
                    id: 3,
                    title: "Git".into(),
                    shell_program: "cmd.exe".into(),
                    cwd: PathBuf::from(r"D:\FUENTES\my-warp"),
                    transcript: "git status -sb\n## feat/my-warp-terminal".into(),
                    custom_accent: None,
                },
                SavedSession {
                    id: 4,
                    title: "DB".into(),
                    shell_program: "pwsh.exe".into(),
                    cwd: PathBuf::from(r"D:\FUENTES\db"),
                    transcript: "docker ps".into(),
                    custom_accent: None,
                },
            ],
        };

        save_workspace(&dir, &snap).expect("save workspace");
        let loaded = load_workspace(&dir).expect("load workspace");
        assert_eq!(loaded, snap);

        let _ = fs::remove_dir_all(&dir);
    }

    fn session(title: &str) -> SavedSession {
        SavedSession {
            id: 1,
            title: title.into(),
            shell_program: "pwsh.exe".into(),
            cwd: PathBuf::from("project"),
            transcript: format!("output of {title}"),
            custom_accent: None,
        }
    }

    fn snapshot(titles: &[&str]) -> WorkspaceSnapshot {
        WorkspaceSnapshot {
            active: 0,
            split_pair: None,
            sessions: titles.iter().map(|t| session(t)).collect(),
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("velt-ws-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn failed_save_keeps_the_previous_workspace_loadable() {
        let dir = temp_dir("failed");
        let before = snapshot(&["api", "web"]);
        save_workspace(&dir, &before).unwrap();

        // A directory where the save needs a file makes it fail partway
        for blocked in ["session_2.txt", "state.tsv.tmp", "state.pending.tsv.tmp"] {
            fs::create_dir_all(dir.join(blocked)).unwrap();
        }
        assert!(save_workspace(&dir, &snapshot(&["new-a", "new-b", "new-c"])).is_err());

        assert_eq!(load_workspace(&dir), Some(before));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn save_works_while_another_program_holds_the_state_file() {
        use std::os::windows::fs::OpenOptionsExt;
        const SHARE_READ_WRITE: u32 = 0x1 | 0x2;
        let dir = temp_dir("held");
        save_workspace(&dir, &snapshot(&["api"])).unwrap();
        let held = File::options()
            .read(true)
            .share_mode(SHARE_READ_WRITE)
            .open(dir.join("state.tsv"))
            .unwrap();

        let after = snapshot(&["api", "web"]);
        save_workspace(&dir, &after).unwrap();

        assert_eq!(load_workspace(&dir), Some(after));
        assert!(!dir.join("state.tsv.tmp").exists());
        drop(held);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Opens `state.tsv` the way a scanner or backup tool may: nobody else can replace, write or
    /// read it until the returned handle is dropped.
    #[cfg(windows)]
    fn lock_state_file(dir: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt;
        const SHARE_READ_WRITE: u32 = 0x1 | 0x2;
        let held = File::options()
            .read(true)
            .write(true)
            .share_mode(SHARE_READ_WRITE)
            .open(dir.join("state.tsv"))
            .unwrap();
        held.lock().unwrap();
        held
    }

    #[cfg(windows)]
    #[test]
    fn save_survives_a_locked_state_file() {
        let dir = temp_dir("locked");
        let (before, after) = (snapshot(&["api"]), snapshot(&["api", "web"]));
        save_workspace(&dir, &before).unwrap();

        let held = lock_state_file(&dir);
        save_workspace(&dir, &after).unwrap();
        assert_eq!(load_workspace(&dir), Some(after.clone()));
        drop(held);
        assert_eq!(load_workspace(&dir), Some(after));

        // The next save goes back to the normal file and leaves nothing behind
        let last = snapshot(&["db"]);
        save_workspace(&dir, &last).unwrap();
        assert_eq!(load_workspace(&dir), Some(last));
        let mut left: Vec<_> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).collect();
        left.sort();
        assert_eq!(
            left,
            vec![transcript_file_name("output of db").into(), "state.tsv".into()] as Vec<std::ffi::OsString>
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn unreadable_workspace_is_left_alone_for_the_next_launch() {
        let root = temp_dir("unreadable");
        let base = root.join("workspace");
        save_workspace(&base, &snapshot(&["api", "web"])).unwrap();

        let held = lock_state_file(&base);
        let mut window = store(&base, None);
        assert_eq!(window.take_restored(), None);
        assert!(window.take_unreadable().is_some(), "the user must be told");
        window.save_now(&snapshot(&["fresh"])).unwrap();
        drop((held, window));

        let mut next_launch = store(&base, None);
        assert_eq!(next_launch.take_restored(), Some(snapshot(&["api", "web"])));
        assert!(next_launch.take_unreadable().is_none());
        drop(next_launch);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn pending_state_is_used_only_while_it_is_the_newest() {
        let dir = temp_dir("pending");
        save_workspace(&dir, &snapshot(&["old"])).unwrap();
        fs::create_dir(dir.join("state.tsv.tmp")).unwrap();
        thread::sleep(Duration::from_millis(20));
        save_workspace(&dir, &snapshot(&["newer"])).unwrap();
        assert_eq!(load_workspace(&dir), Some(snapshot(&["newer"])));
        let old = transcript_file_name("output of old");
        assert!(dir.join(old).is_file(), "state.tsv still points at it");

        // A leftover pending file must not bring back sessions older than state.tsv
        let leftover = fs::read(dir.join("state.pending.tsv")).unwrap();
        fs::remove_dir(dir.join("state.tsv.tmp")).unwrap();
        fs::write(dir.join("state.pending.tsv"), leftover).unwrap();
        thread::sleep(Duration::from_millis(20));
        let state = fs::read(dir.join("state.tsv")).unwrap();
        fs::write(dir.join("state.tsv"), state).unwrap();
        assert_eq!(load_workspace(&dir), Some(snapshot(&["old"])));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_text_does_not_discard_the_other_sessions() {
        let dir = temp_dir("damaged");
        save_workspace(&dir, &snapshot(&["api", "web"])).unwrap();
        let mut state = fs::read(dir.join("state.tsv")).unwrap();
        let at = state.windows(3).position(|w| w == b"api").unwrap();
        state[at] = 0xff;
        fs::write(dir.join("state.tsv"), state).unwrap();
        let titles: Vec<_> = load_workspace(&dir).unwrap().sessions.into_iter().map(|s| s.title).collect();
        assert_eq!(titles, ["\u{fffd}pi", "web"]);
        let _ = fs::remove_dir_all(&dir);
    }

    fn transcript_files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("session_"))
            .collect();
        names.sort();
        names
    }

    #[test]
    fn saving_drops_closed_sessions_and_leaves_unchanged_transcripts_alone() {
        let dir = temp_dir("cleanup");
        save_workspace(&dir, &snapshot(&["api", "web"])).unwrap();
        let kept = dir.join(transcript_file_name("output of api"));
        let written_at = kept.metadata().unwrap().modified().unwrap();

        thread::sleep(Duration::from_millis(30));
        save_workspace(&dir, &snapshot(&["api"])).unwrap();

        assert_eq!(
            transcript_files(&dir),
            vec![transcript_file_name("output of api")]
        );
        assert_eq!(kept.metadata().unwrap().modified().unwrap(), written_at);
        assert!(!dir.join("state.tsv.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_saved_by_an_older_velt_still_loads_and_is_migrated() {
        let dir = temp_dir("legacy");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("session_0.txt"), "output of api").unwrap();
        fs::write(
            dir.join("state.tsv"),
            "# my-warp workspace state\nactive=0\nsplit=none\nsession\t1\tapi\tpwsh.exe\tproject\tsession_0.txt\t\n",
        )
        .unwrap();

        let loaded = load_workspace(&dir).unwrap();
        assert_eq!(loaded, snapshot(&["api"]));

        save_workspace(&dir, &loaded).unwrap();
        assert_eq!(load_workspace(&dir), Some(loaded));
        assert!(!dir.join("session_0.txt").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    fn saved(store: &WorkspaceStore) -> Option<WorkspaceSnapshot> {
        load_workspace(store.slot.dir())
    }

    fn store(base: &Path, slot: Option<usize>) -> WorkspaceStore {
        WorkspaceStore::open(base.to_path_buf(), slot, Arc::new(|| {}))
    }

    #[test]
    fn open_windows_keep_separate_workspaces() {
        let root = temp_dir("slots");
        let base = root.join("workspace");
        let mut first = store(&base, None);
        let mut second = store(&base, None);
        assert_eq!(first.slot.dir(), base);
        assert_eq!(second.slot.dir(), root.join("workspace-2"));

        first.save_now(&snapshot(&["api", "web", "db"])).unwrap();
        second.save_now(&snapshot(&["scratch"])).unwrap();
        drop((first, second));

        // Both come back, in the same order, once the windows are opened again
        let first = store(&base, None);
        let second = store(&base, None);
        assert_eq!(saved(&first), Some(snapshot(&["api", "web", "db"])));
        assert_eq!(saved(&second), Some(snapshot(&["scratch"])));
        drop((first, second));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn relaunch_hands_the_same_slot_over_even_when_a_lower_one_is_free() {
        let root = temp_dir("handover");
        let base = root.join("workspace");
        let first = store(&base, None);
        let mut second = store(&base, None);
        second.save_now(&snapshot(&["scratch"])).unwrap();
        drop(first);

        let mut relaunched = None;
        second
            .hand_over(|args| {
                relaunched = Some(store(&base, requested_slot(args)));
                Ok::<(), String>(())
            })
            .unwrap();
        let relaunched = relaunched.unwrap();
        assert_eq!(relaunched.slot.number(), 2);
        assert_eq!(saved(&relaunched), Some(snapshot(&["scratch"])));
        drop((second, relaunched));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_relaunch_keeps_the_slot_owned() {
        let root = temp_dir("handover-failed");
        let base = root.join("workspace");
        let mut window = store(&base, None);
        assert!(window.hand_over(|_| Err("no executable")).is_err());
        assert_eq!(window.slot.number(), 1);
        assert_eq!(store(&base, None).slot.number(), 2);
        drop(window);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn requested_slot_ignores_missing_or_invalid_values() {
        let args = |list: &[&str]| list.iter().map(|a| a.to_string()).collect::<Vec<_>>();
        assert_eq!(requested_slot(&args(&["velt", SLOT_FLAG, "3"])), Some(3));
        assert_eq!(requested_slot(&args(&["velt", SLOT_FLAG])), None);
        assert_eq!(requested_slot(&args(&["velt", SLOT_FLAG, "x"])), None);
        assert_eq!(requested_slot(&args(&["velt"])), None);
    }

    /// Makes every save fail until [`unblock_saves`], by putting folders where files must go.
    fn block_saves(store: &WorkspaceStore) {
        for name in ["state.tsv.tmp", "state.pending.tsv.tmp"] {
            fs::create_dir_all(store.slot.dir().join(name)).unwrap();
        }
    }

    fn unblock_saves(store: &WorkspaceStore) {
        for name in ["state.tsv.tmp", "state.pending.tsv.tmp"] {
            fs::remove_dir(store.slot.dir().join(name)).unwrap();
        }
    }

    fn wait_for_save(store: &mut WorkspaceStore, now: Instant) -> io::Result<()> {
        let started = Instant::now();
        loop {
            if let Some(result) = store.poll(now) {
                return result;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "save never ended");
            thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn autosave_waits_for_its_interval_and_then_sleeps_until_the_next_change() {
        let root = temp_dir("autosave");
        let mut store = store(&root.join("workspace"), None);
        let start = Instant::now();
        assert_eq!(store.next_due(), None, "nothing to save, nothing to wake for");

        store.changed(start);
        store.changed(start + Duration::from_secs(20));
        let due = start + AUTOSAVE_INTERVAL;
        assert_eq!(store.next_due(), Some(due), "later changes must not postpone the save");
        store.tick(due - Duration::from_secs(1), || panic!("saved too early"));

        store.tick(due, || snapshot(&["api"]));
        assert_eq!(store.next_due(), None, "a running save must not spin the event loop");
        wait_for_save(&mut store, due).unwrap();
        assert_eq!(store.next_due(), None);
        assert_eq!(saved(&store), Some(snapshot(&["api"])));
        drop(store);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn failed_autosave_is_reported_and_retried() {
        let root = temp_dir("autosave-failed");
        let mut store = store(&root.join("workspace"), None);
        block_saves(&store);
        let now = Instant::now();

        store.save_soon(now);
        store.tick(now, || snapshot(&["api"]));
        assert!(wait_for_save(&mut store, now).is_err());
        assert_eq!(store.next_due(), Some(now + AUTOSAVE_INTERVAL));

        unblock_saves(&store);
        store.tick(now + AUTOSAVE_INTERVAL, || snapshot(&["api"]));
        wait_for_save(&mut store, now).unwrap();
        assert_eq!(saved(&store), Some(snapshot(&["api"])));
        drop(store);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn closing_warns_once_when_the_sessions_cannot_be_saved() {
        let root = temp_dir("close");
        let mut store = store(&root.join("workspace"), None);
        let snap = snapshot(&["api"]);

        block_saves(&store);
        assert!(store.save_before_close(&snap).is_err());
        assert!(store.next_due().is_some(), "a window left open keeps trying");
        assert!(store.save_before_close(&snap).is_ok(), "the second close must work");

        // Once a save works, a later failure is a new problem to warn about
        unblock_saves(&store);
        store.save_now(&snap).unwrap();
        block_saves(&store);
        assert!(store.save_before_close(&snap).is_err());

        unblock_saves(&store);
        assert!(store.save_before_close(&snap).is_ok());
        assert_eq!(saved(&store), Some(snap));
        drop(store);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn final_save_wins_over_a_background_save_still_running() {
        let root = temp_dir("final");
        let mut store = store(&root.join("workspace"), None);
        let now = Instant::now();
        for round in 0..20 {
            store.save_soon(now);
            store.tick(now, || snapshot(&["old-a", "old-b", "old-c"]));
            let last = format!("final-{round}");
            store.save_now(&snapshot(&[&last])).unwrap();
            assert_eq!(saved(&store), Some(snapshot(&[&last])));
            assert_eq!(store.next_due(), None);
        }
        drop(store);
        let _ = fs::remove_dir_all(&root);
    }
}
