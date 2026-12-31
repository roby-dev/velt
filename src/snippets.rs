use crate::safe_file::{read_if_exists, write_atomic};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snippet {
    pub name: String,
    pub command: String,
}

/// 100% local, zero-dependency snippet / workflow store (`snippets.tsv`).
///
/// Other Velt windows share the file, so every change starts from what is on disk, and nothing is
/// written if that cannot be read.
pub struct SnippetStore {
    path: Option<PathBuf>,
    items: Vec<Snippet>,
}

impl SnippetStore {
    pub fn load_default() -> Self {
        match default_snippets_path() {
            Some(path) => Self::load_from_path(path),
            None => Self::with_defaults(None),
        }
    }

    pub fn in_memory() -> Self {
        Self::with_defaults(None)
    }

    /// Loads `path`, creating it with the default snippets if it does not exist. If it cannot be
    /// read the store starts empty, and [`Self::refresh`] tells why.
    pub fn load_from_path(path: PathBuf) -> Self {
        let items = match read_if_exists(&path) {
            Ok(Some(bytes)) => parse_snippets(&bytes),
            Ok(None) => {
                let store = Self::with_defaults(Some(path.clone()));
                let _ = save_snippets(&path, &store.items);
                return store;
            }
            Err(_) => Vec::new(),
        };
        Self {
            path: Some(path),
            items,
        }
    }

    /// Picks up what other windows saved.
    pub fn refresh(&mut self) -> io::Result<()> {
        if let Some(bytes) = self.path.as_deref().map(read_if_exists).transpose()?.flatten() {
            self.items = parse_snippets(&bytes);
        }
        Ok(())
    }

    fn with_defaults(path: Option<PathBuf>) -> Self {
        let mut items = vec![
            Snippet {
                name: "git-status".to_string(),
                command: "git status -sb".to_string(),
            },
            Snippet {
                name: "git-log".to_string(),
                command: "git log --oneline -n 15".to_string(),
            },
            Snippet {
                name: "cargo-test".to_string(),
                command: "cargo test".to_string(),
            },
            Snippet {
                name: "cargo-release".to_string(),
                command: "cargo build --release".to_string(),
            },
        ];
        #[cfg(target_os = "windows")]
        items.push(Snippet {
            name: "list-ports".to_string(),
            command: "netstat -ano | findstr LISTENING".to_string(),
        });
        #[cfg(not(target_os = "windows"))]
        items.push(Snippet {
            name: "list-ports".to_string(),
            command: "lsof -i -P -n | grep LISTEN".to_string(),
        });

        Self { path, items }
    }

    pub fn items(&self) -> &[Snippet] {
        &self.items
    }

    /// Filters snippets by case-insensitive substring match against name or command.
    pub fn filter(&self, query: &str) -> Vec<(usize, &Snippet)> {
        let q = query.trim().to_lowercase();
        if q.is_empty() {
            return self.items.iter().enumerate().collect();
        }
        self.items
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                s.name.to_lowercase().contains(&q) || s.command.to_lowercase().contains(&q)
            })
            .collect()
    }

    /// Adds or updates a snippet by name and persists to disk. Returns `Ok(false)` if the name or
    /// the command is empty. After an error nothing was saved.
    pub fn upsert(&mut self, name: &str, command: &str) -> io::Result<bool> {
        let name = sanitize(name.trim());
        let command = sanitize(command.trim());
        if name.is_empty() || command.is_empty() {
            return Ok(false);
        }
        if name.starts_with('#') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the name cannot start with #",
            ));
        }
        self.update(|items| {
            if let Some(existing) = items
                .iter_mut()
                .find(|s| s.name.eq_ignore_ascii_case(&name))
            {
                existing.command = command;
            } else {
                items.push(Snippet { name, command });
            }
            Ok(())
        })?;
        Ok(true)
    }

    /// Deletes the snippet at `index` in [`Self::items`], wherever it is on disk by now. It is an
    /// error if another window gave it a different command.
    pub fn remove(&mut self, index: usize) -> io::Result<bool> {
        let Some(shown) = self.items.get(index).cloned() else {
            return Ok(false);
        };
        self.update(|items| {
            if let Some(found) = items.iter().position(|s| *s == shown) {
                items.remove(found);
            } else if items.iter().any(|s| s.name.eq_ignore_ascii_case(&shown.name)) {
                return Err(io::Error::other("another window changed it"));
            }
            Ok(())
        })?;
        Ok(true)
    }

    /// Applies `change` to what is on disk and saves it. The list follows the disk even if the
    /// change fails.
    fn update(
        &mut self,
        change: impl FnOnce(&mut Vec<Snippet>) -> io::Result<()>,
    ) -> io::Result<()> {
        let on_disk = self.path.as_deref().map(read_if_exists).transpose()?.flatten();
        if let Some(bytes) = &on_disk {
            self.items = parse_snippets(bytes);
        }
        let mut items = self.items.clone();
        change(&mut items)?;
        if let Some(path) = &self.path {
            if let Some(bytes) = on_disk.filter(|b| std::str::from_utf8(b).is_err()) {
                keep_damaged_copy(path, &bytes)?;
            }
            save_snippets(path, &items)?;
        }
        self.items = items;
        Ok(())
    }
}

/// Saving drops the characters that are not valid UTF-8, so the original stays next to it.
fn keep_damaged_copy(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut copy = path.with_extension("tsv.damaged");
    let mut next = 2;
    while let Some(kept) = read_if_exists(&copy)? {
        if kept == bytes {
            return Ok(());
        }
        copy = path.with_extension(format!("tsv.damaged-{next}"));
        next += 1;
    }
    fs::write(copy, bytes)
}

fn parse_snippets(bytes: &[u8]) -> Vec<Snippet> {
    String::from_utf8_lossy(bytes)
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| line.split_once('\t'))
        .map(|(name, command)| (name.trim(), command.trim()))
        .filter(|(name, command)| !name.is_empty() && !command.is_empty())
        .map(|(name, command)| Snippet {
            name: name.to_string(),
            command: command.to_string(),
        })
        .collect()
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\t' || c == '\r' || c == '\n' { ' ' } else { c })
        .collect()
}

fn save_snippets(path: &Path, items: &[Snippet]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Replacing a file only needs access to its folder, so the file's own flag is checked here
    if path.metadata().is_ok_and(|m| m.permissions().readonly()) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "the file is read-only",
        ));
    }
    let mut out = String::from("# my-warp local snippets (name<TAB>command)\n");
    for s in items {
        out.push_str(&s.name);
        out.push('\t');
        out.push_str(&s.command);
        out.push('\n');
    }
    write_atomic(path, out.as_bytes())
}

pub fn default_snippets_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(|p| PathBuf::from(p).join("my-warp").join("snippets.tsv"))
            .or_else(|| {
                std::env::var_os("USERPROFILE")
                    .map(|p| PathBuf::from(p).join(".my-warp").join("snippets.tsv"))
            })
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME").map(|p| {
            PathBuf::from(p)
                .join("Library")
                .join("Application Support")
                .join("my-warp")
                .join("snippets.tsv")
        })
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        std::env::var_os("HOME").map(|p| {
            PathBuf::from(p)
                .join(".local")
                .join("share")
                .join("my-warp")
                .join("snippets.tsv")
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upserts_filters_persists_and_removes_snippets() {
        let dir = std::env::temp_dir().join("my_warp_snippets_test");
        let path = dir.join("snippets.tsv");
        let _ = fs::remove_dir_all(&dir);

        {
            let mut store = SnippetStore::load_from_path(path.clone());
            assert!(!store.items().is_empty());
            assert!(store.upsert("deploy-dev", "cargo build --release && echo done").unwrap());
            let hits = store.filter("deploy");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0].1.name, "deploy-dev");
        }

        let mut reloaded = SnippetStore::load_from_path(path.clone());
        let hits = reloaded.filter("deploy-dev");
        assert_eq!(hits.len(), 1);
        let idx = hits[0].0;
        assert!(reloaded.remove(idx).unwrap());
        assert!(reloaded.filter("deploy-dev").is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    fn temp_file(name: &str, content: &[u8]) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("velt-snippets-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("snippets.tsv");
        fs::write(&path, content).unwrap();
        path
    }

    fn names(store: &SnippetStore) -> Vec<&str> {
        store.items().iter().map(|s| s.name.as_str()).collect()
    }

    fn names_on_disk(path: &Path) -> Vec<String> {
        SnippetStore::load_from_path(path.to_path_buf())
            .items()
            .iter()
            .map(|s| s.name.clone())
            .collect()
    }

    #[test]
    fn saving_keeps_the_snippets_of_a_damaged_file() {
        let path = temp_file("damaged", b"up\tdocker compose up\nmenu\techo caf\xe9\nlogs\tdocker logs\n");
        let mut store = SnippetStore::load_from_path(path.clone());
        assert_eq!(names(&store), ["up", "menu", "logs"]);
        store.upsert("new", "echo hi").unwrap();
        assert_eq!(names_on_disk(&path), ["up", "menu", "logs", "new"]);
        let original = fs::read(path.with_extension("tsv.damaged")).unwrap();
        assert!(original.ends_with(b"menu\techo caf\xe9\nlogs\tdocker logs\n"));
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn windows_do_not_erase_each_others_snippets() {
        let path = temp_file("windows", b"up\tdocker compose up\nlogs\tdocker logs\n");
        let mut first = SnippetStore::load_from_path(path.clone());
        let mut second = SnippetStore::load_from_path(path.clone());
        first.upsert("from-first", "echo 1").unwrap();
        second.upsert("from-second", "echo 2").unwrap();
        assert_eq!(names_on_disk(&path), ["up", "logs", "from-first", "from-second"]);

        // Each window deletes what it shows, even if the file changed since
        first.remove(0).unwrap();
        second.remove(1).unwrap();
        assert_eq!(names_on_disk(&path), ["from-first", "from-second"]);
        first.refresh().unwrap();
        assert_eq!(names(&first), ["from-first", "from-second"]);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn file_locked_at_startup_is_not_overwritten_later() {
        let path = temp_file("locked", b"up\tdocker compose up\n");
        let held = fs::File::options().read(true).write(true).open(&path).unwrap();
        held.lock().unwrap();
        let mut store = SnippetStore::load_from_path(path.clone());
        assert!(store.refresh().is_err());
        assert!(store.upsert("new", "echo hi").is_err());
        assert!(store.items().is_empty(), "a failed save must not look saved");
        drop(held);
        store.upsert("new", "echo hi").unwrap();
        assert_eq!(names_on_disk(&path), ["up", "new"]);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn failed_save_is_reported_and_changes_nothing() {
        let path = temp_file("failed", b"up\tdocker compose up\n");
        let mut store = SnippetStore::load_from_path(path.clone());
        fs::create_dir(path.with_extension("tsv.tmp")).unwrap();
        assert!(store.upsert("new", "echo hi").is_err());
        assert!(store.remove(0).is_err());
        assert_eq!(names(&store), ["up"]);
        assert_eq!(names_on_disk(&path), ["up"]);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn name_that_would_read_back_as_a_comment_is_rejected() {
        let path = temp_file("comment", b"up\tdocker compose up\n");
        let mut store = SnippetStore::load_from_path(path.clone());
        assert!(store.upsert(" #new", "echo hi").is_err());
        assert_eq!(names(&store), ["up"]);
        assert_eq!(names_on_disk(&path), ["up"]);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn every_damaged_version_is_kept() {
        let (first, second) = (b"up\techo \xe9\n", b"logs\techo \xff\n");
        let path = temp_file("damaged-twice", first);
        let mut store = SnippetStore::load_from_path(path.clone());
        store.upsert("new", "echo hi").unwrap();
        for _ in 0..2 {
            fs::write(&path, second).unwrap();
            store.upsert("new", "echo hi").unwrap();
        }
        let kept = |ext: &str| fs::read(path.with_extension(ext)).ok();
        assert_eq!(kept("tsv.damaged").as_deref(), Some(&first[..]));
        assert_eq!(kept("tsv.damaged-2").as_deref(), Some(&second[..]));
        assert_eq!(kept("tsv.damaged-3"), None, "the same content is kept once");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn deleting_a_snippet_another_window_changed_is_reported() {
        let path = temp_file("conflict", b"up\told\nlogs\tdocker logs\n");
        let mut first = SnippetStore::load_from_path(path.clone());
        let mut second = SnippetStore::load_from_path(path.clone());
        second.upsert("up", "new").unwrap();
        assert!(first.remove(0).is_err());
        assert_eq!(names_on_disk(&path), ["up", "logs"]);
        assert_eq!(first.items()[0].command, "new", "the list shows the new version");
        first.remove(0).unwrap();
        assert_eq!(names_on_disk(&path), ["logs"]);
        // Already gone on disk: nothing left to do
        second.remove(0).unwrap();
        assert_eq!(names(&second), ["logs"]);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn read_only_file_is_not_replaced() {
        let path = temp_file("read-only", b"up\tdocker compose up\n");
        let writable = path.metadata().unwrap().permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        fs::set_permissions(&path, read_only).unwrap();
        let mut store = SnippetStore::load_from_path(path.clone());
        assert!(store.upsert("new", "echo hi").is_err());
        assert_eq!(names_on_disk(&path), ["up"]);
        fs::set_permissions(&path, writable).unwrap();
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
