use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionKind {
    History,
    Directory,
    File,
    Command,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    /// Text displayed in the suggestions popup.
    pub display: String,
    /// Full command-line text when this completion is accepted.
    pub replacement: String,
    /// Short right-aligned metadata tag (e.g. `DIR`, `FILE`, `CMD`, `PS7 4x`).
    pub meta: String,
    pub kind: CompletionKind,
}

/// Lightweight cache of executable names found in `PATH` (~30-60 KB RAM).
pub struct PathCommandIndex {
    commands: Vec<String>,
}

impl PathCommandIndex {
    pub fn scan_system_path() -> Self {
        let mut set = BTreeSet::new();

        // Common cross-platform & PowerShell/CMD built-ins
        for builtin in [
            "cd", "ls", "dir", "pwd", "cls", "clear", "echo", "cat", "type", "mkdir", "rmdir",
            "rm", "del", "cp", "copy", "mv", "move", "exit", "history", "export", "set", "env",
        ] {
            set.insert(builtin.to_string());
        }

        if let Some(path_var) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let Ok(read_dir) = fs::read_dir(dir) else {
                    continue;
                };
                for entry in read_dir.flatten().take(300) {
                    let path = entry.path();
                    if !path.is_file() {
                        continue;
                    }
                    if let Some(name) = executable_command_name(&path) {
                        set.insert(name);
                    }
                }
            }
        }

        Self {
            commands: set.into_iter().collect(),
        }
    }

    pub fn from_list(list: Vec<String>) -> Self {
        Self { commands: list }
    }

    pub fn match_prefix(&self, prefix: &str, limit: usize) -> Vec<String> {
        if prefix.is_empty() || limit == 0 {
            return Vec::new();
        }
        let p_lower = prefix.to_lowercase();
        let mut out = Vec::new();
        for cmd in &self.commands {
            let c_lower = cmd.to_lowercase();
            if c_lower.starts_with(&p_lower) && c_lower != p_lower {
                out.push(cmd.clone());
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }
}

fn executable_command_name(path: &Path) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        if matches!(ext.as_str(), "exe" | "cmd" | "bat" | "ps1" | "com") {
            return Some(path.file_stem()?.to_string_lossy().to_string());
        }
        None
    }
    #[cfg(not(target_os = "windows"))]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = path.metadata().ok()?;
        if meta.permissions().mode() & 0o111 != 0 {
            return Some(path.file_name()?.to_string_lossy().to_string());
        }
        None
    }
}

/// A file or folder found in a listed directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryName {
    pub name: String,
    pub is_dir: bool,
}

/// Reads the names in `dir` from disk. An unreadable directory lists as empty.
pub fn list_dir(dir: &Path) -> Vec<DirEntryName> {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return Vec::new();
    };
    read_dir
        .flatten()
        .map(|entry| DirEntryName {
            name: entry.file_name().to_string_lossy().to_string(),
            is_dir: entry.file_type().map(|t| t.is_dir()).unwrap_or(false),
        })
        .collect()
}

/// Returns the directory whose listing [`complete_from_listing`] needs for `input`.
pub fn completion_dir(input: &str, cwd: &Path) -> PathBuf {
    let (_, token, _) = split_last_token(input);
    let (dir_prefix, _) = split_path_token(token.trim_start_matches(['"', '\'']));
    resolve_search_dir(dir_prefix, cwd)
}

/// Computes filesystem path and/or `PATH` command completions for the token before the cursor.
pub fn complete_input(
    input: &str,
    cwd: &Path,
    cmd_index: &PathCommandIndex,
    limit: usize,
) -> Vec<CompletionItem> {
    let listing = list_dir(&completion_dir(input, cwd));
    complete_from_listing(input, &listing, cmd_index, limit)
}

/// Same as [`complete_input`], from a listing of [`completion_dir`] read beforehand.
pub fn complete_from_listing(
    input: &str,
    listing: &[DirEntryName],
    cmd_index: &PathCommandIndex,
    limit: usize,
) -> Vec<CompletionItem> {
    if input.is_empty() || limit == 0 {
        return Vec::new();
    }

    let (token_start, token, is_first_word) = split_last_token(input);
    let prefix_before = &input[..token_start];

    let dirs_only = is_dir_only_command(input);
    let looks_like_path = !is_first_word
        || token.contains('/')
        || token.contains('\\')
        || token.starts_with('.')
        || token.starts_with('~');

    if looks_like_path {
        complete_path(prefix_before, token, listing, limit, dirs_only)
    } else {
        // First word without path separator: include matching folders/files in `cwd`
        // AND matching commands from `PATH`, so typing e.g. `Tak` + Tab finds `TakanaCore\`.
        let mut results = complete_path(prefix_before, token, listing, limit, false);
        if results.len() < limit {
            let remaining = limit - results.len();
            for cmd in cmd_index.match_prefix(token, remaining) {
                let replacement = format!("{prefix_before}{cmd}");
                if !results.iter().any(|r| r.replacement.eq_ignore_ascii_case(&replacement)) {
                    results.push(CompletionItem {
                        display: cmd,
                        replacement,
                        meta: "CMD".to_string(),
                        kind: CompletionKind::Command,
                    });
                }
            }
        }
        results.truncate(limit);
        results
    }
}

/// Returns true if the active token is an argument to a directory-only command (`cd`, `pushd`, `Set-Location`, etc.).
pub fn is_dir_only_command(input: &str) -> bool {
    if input.is_empty() {
        return false;
    }
    let (_, _, is_first_word) = split_last_token(input);
    if is_first_word {
        return false;
    }
    let Some(first) = input.split_whitespace().next() else {
        return false;
    };
    matches!(
        first.to_ascii_lowercase().as_str(),
        "cd" | "chdir" | "pushd" | "set-location" | "sl" | "rmdir"
    )
}

/// Returns true if the active token is a path/argument (so path completions should take priority).
pub fn is_completing_path(input: &str) -> bool {
    if input.is_empty() {
        return false;
    }
    let (_, token, is_first_word) = split_last_token(input);
    !is_first_word
        || token.contains('/')
        || token.contains('\\')
        || token.starts_with('.')
        || token.starts_with('~')
}

/// Computes the longest common prefix across candidate replacements (for classic Tab completion).
pub fn longest_common_prefix(items: &[CompletionItem]) -> Option<String> {
    let first = &items.first()?.replacement;
    let mut prefix: Vec<char> = first.chars().collect();
    for item in &items[1..] {
        let chars: Vec<char> = item.replacement.chars().collect();
        let mut shared = 0;
        for (a, b) in prefix.iter().zip(chars.iter()) {
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            let eq = a.eq_ignore_ascii_case(b);
            #[cfg(not(any(target_os = "windows", target_os = "macos")))]
            let eq = a == b;
            if eq {
                shared += 1;
            } else {
                break;
            }
        }
        prefix.truncate(shared);
        if prefix.is_empty() {
            return None;
        }
    }
    Some(prefix.into_iter().collect())
}

fn split_last_token(input: &str) -> (usize, &str, bool) {
    let bytes = input.as_bytes();
    let mut in_quote: Option<u8> = None;
    let mut last_token_start = 0;
    let mut word_count = 0;
    let mut in_word = false;

    for (i, &b) in bytes.iter().enumerate() {
        if let Some(q) = in_quote {
            if b == q {
                in_quote = None;
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            if !in_word {
                last_token_start = i;
                word_count += 1;
                in_word = true;
            }
            in_quote = Some(b);
        } else if b.is_ascii_whitespace() {
            in_word = false;
        } else if !in_word {
            last_token_start = i;
            word_count += 1;
            in_word = true;
        }
    }

    if !in_word {
        // Cursor is right after trailing space -> starting a new argument token
        (input.len(), "", word_count == 0)
    } else {
        (last_token_start, &input[last_token_start..], word_count <= 1)
    }
}

/// Splits a path token into its directory part (with the separator) and the name being typed.
fn split_path_token(unquoted: &str) -> (&str, &str) {
    match unquoted.rfind(['/', '\\']) {
        Some(pos) => (&unquoted[..=pos], &unquoted[pos + 1..]),
        None => ("", unquoted),
    }
}

fn complete_path(
    prefix_before: &str,
    raw_token: &str,
    listing: &[DirEntryName],
    limit: usize,
    dirs_only: bool,
) -> Vec<CompletionItem> {
    let quoted = raw_token.starts_with('"') || raw_token.starts_with('\'');
    let unquoted = raw_token.trim_start_matches(['"', '\'']);
    let (dir_prefix, name_prefix) = split_path_token(unquoted);

    let name_lower = name_prefix.to_lowercase();
    let sep_char = if dir_prefix.contains('/') {
        '/'
    } else if dir_prefix.contains('\\') {
        '\\'
    } else {
        std::path::MAIN_SEPARATOR
    };

    let mut dirs = Vec::new();
    let mut files = Vec::new();

    for entry in listing {
        let fname = entry.name.as_str();
        if !name_prefix.is_empty() && !fname.to_lowercase().starts_with(&name_lower) {
            continue;
        }
        // Skip hidden dotfiles unless explicitly prefixed with '.'
        if name_prefix.is_empty() && fname.starts_with('.') {
            continue;
        }

        let is_dir = entry.is_dir;
        if dirs_only && !is_dir {
            continue;
        }
        let mut completed = format!("{dir_prefix}{fname}");
        if is_dir {
            completed.push(sep_char);
        }

        let formatted_token = if quoted || completed.contains(' ') {
            format!("\"{completed}\"")
        } else {
            completed.clone()
        };

        let item = CompletionItem {
            display: if is_dir {
                format!("{fname}{sep_char}")
            } else {
                fname.to_string()
            },
            replacement: format!("{prefix_before}{formatted_token}"),
            meta: if is_dir { "DIR" } else { "FILE" }.to_string(),
            kind: if is_dir {
                CompletionKind::Directory
            } else {
                CompletionKind::File
            },
        };

        if is_dir {
            dirs.push(item);
        } else {
            files.push(item);
        }
    }

    dirs.sort_by_key(|a| a.display.to_lowercase());
    files.sort_by_key(|a| a.display.to_lowercase());
    dirs.extend(files);
    dirs.truncate(limit);
    dirs
}

fn resolve_search_dir(dir_prefix: &str, cwd: &Path) -> PathBuf {
    if dir_prefix.is_empty() {
        return cwd.to_path_buf();
    }
    if let Some(rest) = dir_prefix.strip_prefix("~/").or_else(|| dir_prefix.strip_prefix("~\\")) {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }
    let p = PathBuf::from(dir_prefix);
    if p.is_absolute() {
        p
    } else {
        cwd.join(p)
    }
}

/// Strips Windows verbatim path prefixes (`\\?\D:\...` -> `D:\...`, `\\?\UNC\...` -> `\\...`)
/// so PowerShell and CMD receive normal drive paths instead of `FileSystem::\\?\...`.
pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let s = path.to_string_lossy();
        if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{unc}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    path
}

/// Updates tracked session `cwd` when the user executes `cd <dir>`, `cd..`, `D:`, `Set-Location`, etc.
pub fn maybe_update_cwd(current_cwd: &Path, submitted_cmd: &str) -> Option<PathBuf> {
    let trimmed = submitted_cmd.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Handle bare Windows drive switch like `D:` or `c:`
    let bytes = trimmed.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let drive_root = format!("{trimmed}\\");
        return fs::canonicalize(&drive_root)
            .ok()
            .filter(|p| p.is_dir())
            .map(strip_verbatim_prefix);
    }

    // Handle `cd..`, `cd\`, `cd/` without space (common on Windows CMD/PowerShell)
    let lower = trimmed.to_ascii_lowercase();
    let target_raw = if lower == "cd.." {
        ".."
    } else if lower == "cd\\" || lower == "cd/" {
        "\\"
    } else if lower == "cd" {
        "~"
    } else {
        let mut parts = trimmed.splitn(2, char::is_whitespace);
        let cmd = parts.next()?.to_ascii_lowercase();
        let rest = parts.next()?.trim();
        if matches!(cmd.as_str(), "cd" | "chdir" | "set-location" | "sl" | "pushd") {
            rest.strip_prefix("/d ")
                .or_else(|| rest.strip_prefix("/D "))
                .map(str::trim)
                .unwrap_or(rest)
        } else {
            return None;
        }
    };

    let target = target_raw.trim().trim_matches(['"', '\'']);
    if target.is_empty() || target == "~" {
        return home_dir().filter(|p| p.is_dir());
    }
    let candidate = if let Some(rest) = target
        .strip_prefix("~/")
        .or_else(|| target.strip_prefix("~\\"))
    {
        home_dir()?.join(rest)
    } else {
        let p = PathBuf::from(target);
        if p.is_absolute() {
            p
        } else {
            current_cwd.join(p)
        }
    };
    fs::canonicalize(&candidate)
        .ok()
        .filter(|p| p.is_dir())
        .map(strip_verbatim_prefix)
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
}

/// Detects the current Git branch by reading `.git/HEAD` directly (zero subprocesses, 0ms).
pub fn detect_git_branch(cwd: &Path) -> Option<String> {
    let mut dir = Some(cwd);
    while let Some(cur) = dir {
        let dot_git = cur.join(".git");
        if dot_git.is_dir() {
            return read_git_head(&dot_git.join("HEAD"));
        }
        if dot_git.is_file() {
            // Worktree or submodule: `.git` contains `gitdir: <path>`
            let content = fs::read_to_string(&dot_git).ok()?;
            let raw = content.trim().strip_prefix("gitdir:")?.trim();
            let gitdir = if Path::new(raw).is_absolute() {
                PathBuf::from(raw)
            } else {
                cur.join(raw)
            };
            return read_git_head(&gitdir.join("HEAD"));
        }
        dir = cur.parent();
    }
    None
}

fn read_git_head(head_path: &Path) -> Option<String> {
    let head = fs::read_to_string(head_path).ok()?;
    let trimmed = head.trim();
    if let Some(branch) = trimmed.strip_prefix("ref: refs/heads/") {
        Some(branch.to_string())
    } else if let Some(rest) = trimmed.strip_prefix("ref: ") {
        Some(rest.to_string())
    } else if trimmed.chars().count() >= 7 {
        Some(trimmed.chars().take(7).collect())
    } else {
        None
    }
}

/// Formats `cwd` cleanly for the header as the current folder name only (`~` for home, root for drive/filesystem root).
pub fn abbreviate_path(cwd: &Path) -> String {
    let raw = cwd.to_string_lossy();
    let cleaned = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    if let Some(home) = home_dir() {
        let home_str = home.to_string_lossy();
        let home_clean = home_str.strip_prefix(r"\\?\").unwrap_or(&home_str);
        let trimmed_cwd = cleaned.trim_end_matches(['/', '\\']);
        let trimmed_home = home_clean.trim_end_matches(['/', '\\']);
        #[cfg(target_os = "windows")]
        let is_home = trimmed_cwd.eq_ignore_ascii_case(trimmed_home);
        #[cfg(not(target_os = "windows"))]
        let is_home = trimmed_cwd == trimmed_home;
        if is_home {
            return "~".to_string();
        }
    }
    let trimmed = cleaned.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        return cleaned.to_string();
    }
    let b = trimmed.as_bytes();
    if b.len() == 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return cleaned.to_string();
    }
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(cleaned)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completes_files_and_directories_from_cwd() {
        let dir = std::env::temp_dir().join("my_warp_complete_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("Cargo.toml"), "").unwrap();
        fs::write(dir.join("Cargo.lock"), "").unwrap();

        let idx = PathCommandIndex::from_list(vec!["cargo".into(), "cat".into()]);

        let dir_hits = complete_input("cd s", &dir, &idx, 5);
        assert_eq!(dir_hits.len(), 1);
        assert_eq!(dir_hits[0].kind, CompletionKind::Directory);
        assert!(dir_hits[0].replacement.starts_with("cd src"));

        let file_hits = complete_input("cat Car", &dir, &idx, 5);
        assert_eq!(file_hits.len(), 2);
        let lcp = longest_common_prefix(&file_hits).unwrap();
        assert_eq!(lcp, "cat Cargo.");

        let cmd_hits = complete_input("ca", &dir, &idx, 5);
        assert!(cmd_hits.iter().any(|h| h.kind == CompletionKind::Command));
        assert!(cmd_hits.iter().any(|h| h.kind == CompletionKind::File));

        // Typing a folder prefix as the first word (e.g. `Tak` -> `TakanaCore\`) must also match!
        fs::create_dir_all(dir.join("TakanaCore")).unwrap();
        let tak_hits = complete_input("Tak", &dir, &idx, 5);
        assert_eq!(tak_hits.len(), 1);
        assert_eq!(tak_hits[0].kind, CompletionKind::Directory);
        assert!(tak_hits[0].display.starts_with("TakanaCore"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn completion_dir_follows_the_folder_being_typed() {
        let cwd = Path::new("project");
        assert_eq!(completion_dir("cat ma", cwd), cwd);
        assert_eq!(completion_dir("gi", cwd), cwd);
        assert_eq!(completion_dir("cat src/ma", cwd), cwd.join("src/"));
        assert_eq!(completion_dir("cat \"my docs/a", cwd), cwd.join("my docs/"));
        #[cfg(windows)]
        assert_eq!(
            completion_dir(r"cat \\nas\share\re", cwd),
            Path::new(r"\\nas\share\")
        );
    }

    #[test]
    fn tracks_cd_for_session_cwd() {
        let dir = std::env::temp_dir().join("my_warp_cd_test");
        let sub = dir.join("nested");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&sub).unwrap();

        let updated = maybe_update_cwd(&dir, "cd nested").expect("should resolve nested dir");
        assert_eq!(updated, strip_verbatim_prefix(fs::canonicalize(&sub).unwrap()));
        assert!(!updated.to_string_lossy().starts_with(r"\\?\"));

        let back = maybe_update_cwd(&updated, "cd..").expect("should support cd.. without space");
        assert_eq!(back, strip_verbatim_prefix(fs::canonicalize(&dir).unwrap()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_git_branch_from_dot_git_head_without_spawning_git() {
        let dir = std::env::temp_dir().join("my_warp_git_head_test");
        let sub = dir.join("nested").join("deep");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".git")).unwrap();
        fs::create_dir_all(&sub).unwrap();
        fs::write(dir.join(".git").join("HEAD"), "ref: refs/heads/feat/awesome\n").unwrap();

        assert_eq!(detect_git_branch(&sub).as_deref(), Some("feat/awesome"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn abbreviates_path_to_current_folder_only() {
        assert_eq!(
            abbreviate_path(Path::new(r"D:\Fuentes\apibillingservices")),
            "apibillingservices"
        );
        assert_eq!(abbreviate_path(Path::new(r"D:\")), r"D:\");
        assert_eq!(abbreviate_path(Path::new("/Users/dev/my-warp")), "my-warp");
        assert_eq!(abbreviate_path(Path::new("/")), "/");
        if let Some(home) = home_dir() {
            assert_eq!(abbreviate_path(&home), "~");
            assert_eq!(abbreviate_path(&home.join("Downloads")), "Downloads");
        }
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn tracks_windows_drive_switch_for_session_cwd() {
        let dir = std::env::temp_dir();
        let drive_root = maybe_update_cwd(&dir, "C:").expect("should support bare drive switch C:");
        assert_eq!(drive_root.to_string_lossy().to_ascii_uppercase(), r"C:\");
    }

    #[test]
    fn read_git_head_handles_multibyte_utf8_without_panic() {
        let dir = std::env::temp_dir().join("my_warp_git_head_utf8_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".git")).unwrap();
        // 8 bytes, byte index 7 falls inside a multi-byte char
        fs::write(dir.join(".git").join("HEAD"), "abcdeéé\n").unwrap();
        assert_eq!(detect_git_branch(&dir).as_deref(), Some("abcdeéé"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cd_completes_only_directories_from_cwd() {
        let dir = std::env::temp_dir().join("my_warp_cd_dirs_only_test");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("alpha_dir")).unwrap();
        fs::create_dir_all(dir.join("beta_dir")).unwrap();
        fs::write(dir.join("a_file.txt"), "hi").unwrap();

        let idx = PathCommandIndex::from_list(vec!["cd".into()]);
        assert!(is_dir_only_command("cd "));
        assert!(is_dir_only_command("Set-Location a"));
        assert!(!is_dir_only_command("cat "));

        let items = complete_input("cd ", &dir, &idx, 8);
        assert_eq!(items.len(), 2);
        assert!(items.iter().all(|i| i.kind == CompletionKind::Directory));

        let _ = fs::remove_dir_all(&dir);
    }
}
