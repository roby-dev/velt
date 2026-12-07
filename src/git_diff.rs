use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

const MAX_DIFF_LINES: usize = 4000;
const MAX_UNTRACKED_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileChangeStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Copied,
    Unmerged,
}

impl FileChangeStatus {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Untracked => "?",
            Self::Copied => "C",
            Self::Unmerged => "U",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub status: FileChangeStatus,
    pub staged: bool,
    pub unstaged: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffLineKind {
    Header,
    Hunk,
    Added,
    Removed,
    Context,
    Meta,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: DiffLineKind,
    pub old_lineno: Option<u32>,
    pub new_lineno: Option<u32>,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitStatusResult {
    pub repo_root: Option<PathBuf>,
    pub branch: Option<String>,
    pub files: Vec<ChangedFile>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitDiffResult {
    pub path: String,
    pub lines: Vec<DiffLine>,
    pub additions: usize,
    pub deletions: usize,
    pub truncated: bool,
    pub error: Option<String>,
}

fn unquote_git_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('t') => out.push('\t'),
                    Some('n') => out.push('\n'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        trimmed.to_string()
    }
}

/// Parses `git status --porcelain=v1 -uall` output into a list of changed files.
pub fn parse_git_status_porcelain(output: &str) -> Vec<ChangedFile> {
    let mut files = Vec::new();
    for line in output.lines() {
        let line = line.trim_end_matches('\r');
        if line.len() < 4 {
            continue;
        }
        let bytes = line.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        if bytes[2] != b' ' {
            continue;
        }
        // Skip ignored files if present.
        if x == '!' && y == '!' {
            continue;
        }

        let raw_path = &line[3..];
        let is_unmerged = matches!(
            (x, y),
            ('D', 'D')
                | ('A', 'U')
                | ('U', 'D')
                | ('U', 'A')
                | ('D', 'U')
                | ('A', 'A')
                | ('U', 'U')
        );

        let status = if x == '?' && y == '?' {
            FileChangeStatus::Untracked
        } else if is_unmerged {
            FileChangeStatus::Unmerged
        } else if x == 'R' || y == 'R' {
            FileChangeStatus::Renamed
        } else if x == 'C' || y == 'C' {
            FileChangeStatus::Copied
        } else if x == 'D' || y == 'D' {
            FileChangeStatus::Deleted
        } else if x == 'A' || y == 'A' {
            FileChangeStatus::Added
        } else {
            FileChangeStatus::Modified
        };

        let path = if matches!(status, FileChangeStatus::Renamed | FileChangeStatus::Copied) {
            if let Some((_, new_part)) = raw_path.split_once(" -> ") {
                unquote_git_path(new_part)
            } else {
                unquote_git_path(raw_path)
            }
        } else {
            unquote_git_path(raw_path)
        };

        let staged = x != ' ' && x != '?';
        let unstaged = y != ' ' && y != '?';

        files.push(ChangedFile {
            path,
            status,
            staged,
            unstaged,
        });
    }
    files
}

fn parse_hunk_header(line: &str) -> Option<(u32, u32)> {
    // Format: @@ -old_start[,old_count] +new_start[,new_count] @@ ...
    let rest = line.strip_prefix("@@ ")?;
    let end = rest.find(" @@")?;
    let range_part = &rest[..end];
    let mut parts = range_part.split_whitespace();
    let old_part = parts.next()?.strip_prefix('-')?;
    let new_part = parts.next()?.strip_prefix('+')?;

    let old_start = old_part.split(',').next()?.parse::<u32>().ok()?;
    let new_start = new_part.split(',').next()?.parse::<u32>().ok()?;
    Some((old_start, new_start))
}

/// Parses unified diff output into structured lines with old/new line numbers.
/// Returns `(lines, additions, deletions, truncated)`.
pub fn parse_unified_diff(output: &str, max_lines: usize) -> (Vec<DiffLine>, usize, usize, bool) {
    let mut lines = Vec::new();
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut truncated = false;

    let mut in_hunk = false;
    let mut old_cur = 0u32;
    let mut new_cur = 0u32;

    for raw in output.lines() {
        let line = raw.trim_end_matches('\r');
        if lines.len() >= max_lines {
            truncated = true;
            break;
        }

        if line.starts_with("diff --git ") {
            in_hunk = false;
            lines.push(DiffLine {
                kind: DiffLineKind::Header,
                old_lineno: None,
                new_lineno: None,
                text: line.to_string(),
            });
            continue;
        }

        if line.starts_with("@@ ") {
            if let Some((old_start, new_start)) = parse_hunk_header(line) {
                in_hunk = true;
                old_cur = old_start;
                new_cur = new_start;
                lines.push(DiffLine {
                    kind: DiffLineKind::Hunk,
                    old_lineno: None,
                    new_lineno: None,
                    text: line.to_string(),
                });
                continue;
            }
        }

        if !in_hunk {
            if line.starts_with("Binary files ") || line.starts_with("GIT binary patch") {
                lines.push(DiffLine {
                    kind: DiffLineKind::Meta,
                    old_lineno: None,
                    new_lineno: None,
                    text: line.to_string(),
                });
            } else if line.starts_with("--- ")
                || line.starts_with("+++ ")
                || line.starts_with("index ")
                || line.starts_with("new file mode")
                || line.starts_with("deleted file mode")
                || line.starts_with("old mode")
                || line.starts_with("new mode")
                || line.starts_with("similarity index")
                || line.starts_with("rename from")
                || line.starts_with("rename to")
                || line.starts_with("copy from")
                || line.starts_with("copy to")
            {
                lines.push(DiffLine {
                    kind: DiffLineKind::Header,
                    old_lineno: None,
                    new_lineno: None,
                    text: line.to_string(),
                });
            } else {
                lines.push(DiffLine {
                    kind: DiffLineKind::Meta,
                    old_lineno: None,
                    new_lineno: None,
                    text: line.to_string(),
                });
            }
            continue;
        }

        if line.starts_with('\\') {
            lines.push(DiffLine {
                kind: DiffLineKind::Meta,
                old_lineno: None,
                new_lineno: None,
                text: line.to_string(),
            });
        } else if line.starts_with('+') {
            let lineno = new_cur;
            new_cur = new_cur.saturating_add(1);
            additions += 1;
            lines.push(DiffLine {
                kind: DiffLineKind::Added,
                old_lineno: None,
                new_lineno: Some(lineno),
                text: line.to_string(),
            });
        } else if line.starts_with('-') {
            let lineno = old_cur;
            old_cur = old_cur.saturating_add(1);
            deletions += 1;
            lines.push(DiffLine {
                kind: DiffLineKind::Removed,
                old_lineno: Some(lineno),
                new_lineno: None,
                text: line.to_string(),
            });
        } else {
            let o = old_cur;
            let n = new_cur;
            old_cur = old_cur.saturating_add(1);
            new_cur = new_cur.saturating_add(1);
            lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_lineno: Some(o),
                new_lineno: Some(n),
                text: line.to_string(),
            });
        }
    }

    (lines, additions, deletions, truncated)
}

/// Formats an untracked file's bytes into added diff lines, detecting binary files.
/// Returns `(lines, additions, truncated)`.
pub fn format_untracked_file(bytes: &[u8], max_lines: usize) -> (Vec<DiffLine>, usize, bool) {
    let check_len = bytes.len().min(8192);
    if bytes[..check_len].contains(&0) {
        return (
            vec![DiffLine {
                kind: DiffLineKind::Meta,
                old_lineno: None,
                new_lineno: None,
                text: "Binary file (untracked)".to_string(),
            }],
            0,
            false,
        );
    }

    let text = String::from_utf8_lossy(bytes);
    let mut lines = Vec::new();
    let mut additions = 0usize;
    let mut truncated = false;

    for (idx, raw) in text.lines().enumerate() {
        if lines.len() >= max_lines {
            truncated = true;
            break;
        }
        let line = raw.trim_end_matches('\r');
        additions += 1;
        lines.push(DiffLine {
            kind: DiffLineKind::Added,
            old_lineno: None,
            new_lineno: Some((idx + 1) as u32),
            text: format!("+{line}"),
        });
    }

    (lines, additions, truncated)
}

fn git_command(cwd: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd);
    // Runs in the background: never take `index.lock` from the user's own git commands
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Loads git repository root, active branch, and changed files for `cwd`.
pub fn load_git_status(cwd: &Path) -> GitStatusResult {
    let top = match git_command(cwd)
        .args(["rev-parse", "--show-toplevel"])
        .output()
    {
        Ok(out) => out,
        Err(err) => {
            return GitStatusResult {
                repo_root: None,
                branch: None,
                files: Vec::new(),
                error: Some(format!("Failed to run git: {err}")),
            };
        }
    };

    if !top.status.success() {
        return GitStatusResult {
            repo_root: None,
            branch: None,
            files: Vec::new(),
            error: None,
        };
    }

    let root_str = String::from_utf8_lossy(&top.stdout).trim().to_string();
    if root_str.is_empty() {
        return GitStatusResult {
            repo_root: None,
            branch: None,
            files: Vec::new(),
            error: None,
        };
    }
    let repo_root = PathBuf::from(root_str);
    let branch = crate::complete::detect_git_branch(&repo_root);

    let status_out = match git_command(&repo_root)
        .args(["status", "--porcelain=v1", "-uall"])
        .output()
    {
        Ok(out) => out,
        Err(err) => {
            return GitStatusResult {
                repo_root: Some(repo_root),
                branch,
                files: Vec::new(),
                error: Some(format!("git status failed: {err}")),
            };
        }
    };

    if !status_out.status.success() {
        let stderr = String::from_utf8_lossy(&status_out.stderr).trim().to_string();
        return GitStatusResult {
            repo_root: Some(repo_root),
            branch,
            files: Vec::new(),
            error: Some(if stderr.is_empty() {
                "git status returned an error".to_string()
            } else {
                stderr
            }),
        };
    }

    let stdout = String::from_utf8_lossy(&status_out.stdout);
    let files = parse_git_status_porcelain(&stdout);

    GitStatusResult {
        repo_root: Some(repo_root),
        branch,
        files,
        error: None,
    }
}

/// Loads the unified diff (or untracked file contents) for a single changed file.
pub fn load_file_diff(repo_root: &Path, file: &ChangedFile) -> GitDiffResult {
    if file.status == FileChangeStatus::Untracked {
        let full_path = repo_root.join(&file.path);
        let mut f = match File::open(&full_path) {
            Ok(f) => f,
            Err(err) => {
                return GitDiffResult {
                    path: file.path.clone(),
                    lines: Vec::new(),
                    additions: 0,
                    deletions: 0,
                    truncated: false,
                    error: Some(format!("Cannot read file: {err}")),
                };
            }
        };
        let mut buf = Vec::new();
        if let Err(err) = f
            .by_ref()
            .take((MAX_UNTRACKED_BYTES + 1) as u64)
            .read_to_end(&mut buf)
        {
            return GitDiffResult {
                path: file.path.clone(),
                lines: Vec::new(),
                additions: 0,
                deletions: 0,
                truncated: false,
                error: Some(format!("Cannot read file: {err}")),
            };
        }
        let byte_truncated = buf.len() > MAX_UNTRACKED_BYTES;
        if byte_truncated {
            buf.truncate(MAX_UNTRACKED_BYTES);
        }
        let (lines, additions, line_truncated) = format_untracked_file(&buf, MAX_DIFF_LINES);
        return GitDiffResult {
            path: file.path.clone(),
            lines,
            additions,
            deletions: 0,
            truncated: byte_truncated || line_truncated,
            error: None,
        };
    }

    let out = git_command(repo_root)
        .args(["diff", "--no-color", "HEAD", "--", &file.path])
        .output();

    let output = match out {
        Ok(o) if o.status.success() => o,
        Ok(_) => {
            // Fallback for unborn branch (no HEAD yet): try --cached first if staged, else working tree.
            let cached = git_command(repo_root)
                .args(["diff", "--no-color", "--cached", "--", &file.path])
                .output();
            match cached {
                Ok(o) if o.status.success() && !o.stdout.is_empty() => o,
                _ => match git_command(repo_root)
                    .args(["diff", "--no-color", "--", &file.path])
                    .output()
                {
                    Ok(o) => o,
                    Err(err) => {
                        return GitDiffResult {
                            path: file.path.clone(),
                            lines: Vec::new(),
                            additions: 0,
                            deletions: 0,
                            truncated: false,
                            error: Some(format!("git diff failed: {err}")),
                        };
                    }
                },
            }
        }
        Err(err) => {
            return GitDiffResult {
                path: file.path.clone(),
                lines: Vec::new(),
                additions: 0,
                deletions: 0,
                truncated: false,
                error: Some(format!("git diff failed: {err}")),
            };
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return GitDiffResult {
            path: file.path.clone(),
            lines: Vec::new(),
            additions: 0,
            deletions: 0,
            truncated: false,
            error: Some(if stderr.is_empty() {
                "git diff returned an error".to_string()
            } else {
                stderr
            }),
        };
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let (lines, additions, deletions, truncated) = parse_unified_diff(&text, MAX_DIFF_LINES);
    GitDiffResult {
        path: file.path.clone(),
        lines,
        additions,
        deletions,
        truncated,
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_parses_modified_staged_unstaged_untracked_renamed_deleted() {
        let sample = concat!(
            " M src/main.rs\n",
            "M  src/ui.rs\n",
            "MM src/lib.rs\n",
            "A  src/git_diff.rs\n",
            " D old_file.txt\n",
            "R  old/name.rs -> new/name.rs\n",
            "?? untracked/file.rs\n",
            "C  a.rs -> \"quoted path/b.rs\"\n",
            "UU conflict.rs\n",
            "!! ignored.log\n",
        );
        let files = parse_git_status_porcelain(sample);
        assert_eq!(files.len(), 9);

        assert_eq!(files[0].path, "src/main.rs");
        assert_eq!(files[0].status, FileChangeStatus::Modified);
        assert!(!files[0].staged);
        assert!(files[0].unstaged);
        assert_eq!(files[0].status.badge(), "M");

        assert_eq!(files[1].path, "src/ui.rs");
        assert_eq!(files[1].status, FileChangeStatus::Modified);
        assert!(files[1].staged);
        assert!(!files[1].unstaged);

        assert_eq!(files[2].path, "src/lib.rs");
        assert_eq!(files[2].status, FileChangeStatus::Modified);
        assert!(files[2].staged);
        assert!(files[2].unstaged);

        assert_eq!(files[3].path, "src/git_diff.rs");
        assert_eq!(files[3].status, FileChangeStatus::Added);
        assert!(files[3].staged);
        assert_eq!(files[3].status.badge(), "A");

        assert_eq!(files[4].path, "old_file.txt");
        assert_eq!(files[4].status, FileChangeStatus::Deleted);
        assert!(files[4].unstaged);
        assert_eq!(files[4].status.badge(), "D");

        assert_eq!(files[5].path, "new/name.rs");
        assert_eq!(files[5].status, FileChangeStatus::Renamed);
        assert!(files[5].staged);
        assert_eq!(files[5].status.badge(), "R");

        assert_eq!(files[6].path, "untracked/file.rs");
        assert_eq!(files[6].status, FileChangeStatus::Untracked);
        assert!(!files[6].staged);
        assert!(!files[6].unstaged);
        assert_eq!(files[6].status.badge(), "?");

        assert_eq!(files[7].path, "quoted path/b.rs");
        assert_eq!(files[7].status, FileChangeStatus::Copied);
        assert_eq!(files[7].status.badge(), "C");

        assert_eq!(files[8].path, "conflict.rs");
        assert_eq!(files[8].status, FileChangeStatus::Unmerged);
        assert_eq!(files[8].status.badge(), "U");
    }

    #[test]
    fn unified_diff_tracks_hunk_line_numbers_and_counts() {
        let diff = "\
diff --git a/src/foo.rs b/src/foo.rs
index 1111111..2222222 100644
--- a/src/foo.rs
+++ b/src/foo.rs
@@ -10,4 +10,5 @@ fn demo() {
 let a = 1;
-let b = 2;
+let b = 20;
+let c = 30;
 let d = 4;
\\ No newline at end of file
";
        let (lines, adds, dels, trunc) = parse_unified_diff(diff, 100);
        assert!(!trunc);
        assert_eq!(adds, 2);
        assert_eq!(dels, 1);

        assert_eq!(lines[0].kind, DiffLineKind::Header);
        assert_eq!(lines[4].kind, DiffLineKind::Hunk);

        // Context line at 10 / 10
        assert_eq!(lines[5].kind, DiffLineKind::Context);
        assert_eq!(lines[5].old_lineno, Some(10));
        assert_eq!(lines[5].new_lineno, Some(10));

        // Removed line at 11 / None
        assert_eq!(lines[6].kind, DiffLineKind::Removed);
        assert_eq!(lines[6].old_lineno, Some(11));
        assert_eq!(lines[6].new_lineno, None);

        // Added lines at None / 11 and None / 12
        assert_eq!(lines[7].kind, DiffLineKind::Added);
        assert_eq!(lines[7].old_lineno, None);
        assert_eq!(lines[7].new_lineno, Some(11));

        assert_eq!(lines[8].kind, DiffLineKind::Added);
        assert_eq!(lines[8].old_lineno, None);
        assert_eq!(lines[8].new_lineno, Some(12));

        // Context line at 12 / 13
        assert_eq!(lines[9].kind, DiffLineKind::Context);
        assert_eq!(lines[9].old_lineno, Some(12));
        assert_eq!(lines[9].new_lineno, Some(13));

        // Meta line
        assert_eq!(lines[10].kind, DiffLineKind::Meta);
        assert_eq!(lines[10].old_lineno, None);
        assert_eq!(lines[10].new_lineno, None);
    }

    #[test]
    fn unified_diff_truncates_at_max_lines() {
        let diff = "\
@@ -1,3 +1,3 @@
+a
+b
+c
+d
";
        let (lines, adds, dels, trunc) = parse_unified_diff(diff, 3);
        assert!(trunc);
        assert_eq!(lines.len(), 3);
        assert_eq!(adds, 2);
        assert_eq!(dels, 0);
    }

    #[test]
    fn format_untracked_file_handles_text_truncation_and_binary() {
        let (bin_lines, bin_adds, bin_trunc) =
            format_untracked_file(&[0x89, b'P', b'N', b'G', 0x00, 0x01], 100);
        assert_eq!(bin_lines.len(), 1);
        assert_eq!(bin_lines[0].kind, DiffLineKind::Meta);
        assert_eq!(bin_lines[0].text, "Binary file (untracked)");
        assert_eq!(bin_adds, 0);
        assert!(!bin_trunc);

        let (txt_lines, txt_adds, txt_trunc) =
            format_untracked_file(b"line1\nline2\nline3\n", 2);
        assert!(txt_trunc);
        assert_eq!(txt_adds, 2);
        assert_eq!(txt_lines.len(), 2);
        assert_eq!(txt_lines[0].kind, DiffLineKind::Added);
        assert_eq!(txt_lines[0].new_lineno, Some(1));
        assert_eq!(txt_lines[0].text, "+line1");
        assert_eq!(txt_lines[1].new_lineno, Some(2));
        assert_eq!(txt_lines[1].text, "+line2");
    }
}
