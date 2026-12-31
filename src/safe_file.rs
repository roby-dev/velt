//! Reads and writes of user data that never leave a half-written file, and that tolerate an
//! antivirus or backup tool holding the file for a moment.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

const BUSY_RETRIES: u32 = 5;
const BUSY_RETRY_DELAY: Duration = Duration::from_millis(20);

/// Reads `path`. `Ok(None)` means it does not exist; an error means something is there that
/// cannot be read right now, so it must not be overwritten.
pub(crate) fn read_if_exists(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let not_found = |e: &io::Error| e.kind() == ErrorKind::NotFound;
    match retry_while_busy(|| fs::read(path), |e| !not_found(e)) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if not_found(&e) => Ok(None),
        Err(e) => Err(e),
    }
}

/// Replaces the content of `path` in one step. If it fails, `path` keeps what it had.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    // Renaming over a symbolic link would replace the link and leave its target outdated
    let target = if path.is_symlink() {
        fs::canonicalize(path)?
    } else {
        path.to_path_buf()
    };
    let mut tmp = target.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let written = File::create(&tmp)
        .and_then(|mut file| {
            #[cfg(unix)]
            if let Ok(existing) = target.metadata() {
                file.set_permissions(existing.permissions())?;
            }
            file.write_all(bytes)?;
            file.sync_all()
        })
        .and_then(|()| retry_while_busy(|| fs::rename(&tmp, &target), |_| target.is_file()));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written
}

/// Saves a text file the user may also edit. `on_disk` is what it holds now, if it exists: when
/// that is not valid UTF-8, `text` lost some of it, so the original stays in a `.damaged` copy.
pub(crate) fn replace_user_text(path: &Path, on_disk: Option<&[u8]>, text: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    // Replacing a file only needs access to its folder, so the file's own flag is checked here
    if path.metadata().is_ok_and(|m| m.permissions().readonly()) {
        return Err(io::Error::new(
            ErrorKind::PermissionDenied,
            "the file is read-only",
        ));
    }
    if let Some(bytes) = on_disk.filter(|b| std::str::from_utf8(b).is_err()) {
        keep_damaged_copy(path, bytes)?;
    }
    write_atomic(path, text.as_bytes())
}

fn keep_damaged_copy(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let numbered = |suffix: String| {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    };
    let mut copy = numbered(".damaged".to_string());
    let mut next = 2;
    while let Some(kept) = read_if_exists(&copy)? {
        if kept == bytes {
            return Ok(());
        }
        copy = numbered(format!(".damaged-{next}"));
        next += 1;
    }
    fs::write(copy, bytes)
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

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("velt-safe-file-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn missing_file_differs_from_an_unreadable_one() {
        let dir = temp_dir("read");
        assert!(read_if_exists(&dir.join("missing")).unwrap().is_none());
        fs::write(dir.join("file"), "text").unwrap();
        assert_eq!(read_if_exists(&dir.join("file")).unwrap().unwrap(), b"text");
        // A directory exists but cannot be read as a file
        assert!(read_if_exists(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_write_keeps_the_previous_content() {
        let dir = temp_dir("write");
        let path = dir.join("file");
        write_atomic(&path, b"first").unwrap();
        fs::create_dir(dir.join("file.tmp")).unwrap();
        assert!(write_atomic(&path, b"second").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"first");
        fs::remove_dir(dir.join("file.tmp")).unwrap();
        write_atomic(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        assert!(!dir.join("file.tmp").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_keeps_symbolic_links_and_permissions() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let dir = temp_dir("link");
        let (real, link) = (dir.join("real"), dir.join("link"));
        fs::write(&real, "first").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&real, &link).unwrap();
        write_atomic(&link, b"second").unwrap();
        assert!(link.is_symlink());
        assert_eq!(fs::read(&real).unwrap(), b"second");
        assert_eq!(real.metadata().unwrap().permissions().mode() & 0o777, 0o600);
        let _ = fs::remove_dir_all(&dir);
    }
}
