//! Retry for file operations that fail for a moment on Windows because another process (antivirus,
//! indexer, backup) holds the file: raw os error 5 (access denied) or 32 (sharing violation).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Total attempts, including the first one.
const TRIES: u32 = 5;
/// Pause between attempts.
const PAUSE: Duration = Duration::from_millis(75);

/// True for the two errors that a short wait usually cures.
fn is_transient(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(5 | 32))
}

/// Runs `op` up to [`TRIES`] times, pausing [`PAUSE`] between attempts, while it fails with a
/// transient sharing error. Any other error, and the last transient one, is returned as is.
pub fn retry_transient<T>(op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    retry_with(TRIES, std::thread::sleep, op)
}

fn retry_with<T>(
    tries: u32,
    mut sleep: impl FnMut(Duration),
    mut op: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    let mut attempt = 1;
    loop {
        match op() {
            Err(e) if is_transient(&e) && attempt < tries => {
                attempt += 1;
                sleep(PAUSE);
            }
            other => return other,
        }
    }
}

/// Writes `bytes` to `path` atomically: creates parent dirs, writes `<path>.tmp`,
/// `sync_all`, retries the rename. The tmp is held exclusively while it is written, so a second writer
/// of the same path waits or fails instead of truncating it. On an error the tmp is removed, but only
/// if this call opened it.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    // Outside the cleanup below: a tmp we could not open belongs to another writer.
    let mut file = retry_transient(|| open_tmp(&tmp))?;
    let result = (|| {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        retry_transient(|| fs::rename(&tmp, path))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Creates (or truncates) the tmp file for writing and shares it with nobody: while it is open, any
/// other open of it fails with raw os error 32.
fn open_tmp(tmp: &Path) -> io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0);
    options.open(tmp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::tempdir;

    #[test]
    fn write_atomic_replaces_content_and_leaves_no_tmp() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("test.txt");
        write_atomic(&path, b"hello").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"hello");
        assert!(!path.with_extension("txt.tmp").exists());
        write_atomic(&path, b"world").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"world");
        assert!(!path.with_extension("txt.tmp").exists());
    }

    #[test]
    fn write_atomic_creates_parent_dirs() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("sub").join("dir").join("file.txt");
        write_atomic(&path, b"ok").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"ok");
        assert!(!path.with_extension("txt.tmp").exists());
    }

    #[test]
    fn write_atomic_failure_removes_tmp() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("file.txt");
        write_atomic(&path, b"x").unwrap();
        assert!(!path.with_extension("txt.tmp").exists());
    }

    /// Opens `path` for writing and shares only what `share` allows (0 = nothing).
    fn hold(path: &Path, share: u32) -> fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new().write(true).create(true).share_mode(share).open(path).unwrap()
    }

    #[test]
    fn a_held_tmp_cannot_be_opened_or_truncated_by_a_second_writer() {
        let dir = tempdir().unwrap();
        let tmp = dir.path().join("file.txt.tmp");
        let mut first = open_tmp(&tmp).unwrap();
        first.write_all(b"first writer").unwrap();
        let second = open_tmp(&tmp);
        assert_eq!(second.err().and_then(|e| e.raw_os_error()), Some(32));
        drop(first);
        assert_eq!(fs::read(&tmp).unwrap(), b"first writer");
    }

    #[test]
    fn write_atomic_against_a_held_tmp_keeps_the_target_and_errors() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("file.txt");
        write_atomic(&path, b"old").unwrap();
        let held = hold(&dir.path().join("file.txt.tmp"), 0);
        assert_eq!(write_atomic(&path, b"new").unwrap_err().raw_os_error(), Some(32));
        assert_eq!(fs::read(&path).unwrap(), b"old");
        drop(held);
    }

    #[test]
    fn write_atomic_does_not_delete_a_tmp_it_could_not_open() {
        const FILE_SHARE_DELETE: u32 = 4;
        let dir = tempdir().unwrap();
        let path = dir.path().join("file.txt");
        let tmp = dir.path().join("file.txt.tmp");
        // A holder that would let us delete its file: only our own restraint keeps it.
        let held = hold(&tmp, FILE_SHARE_DELETE);
        assert!(write_atomic(&path, b"new").is_err());
        drop(held);
        assert!(tmp.exists(), "the other writer's tmp was deleted");
    }

    fn err(code: i32) -> io::Error {
        io::Error::from_raw_os_error(code)
    }

    #[test]
    fn transient_error_is_retried_until_it_succeeds() {
        let mut calls = 0;
        let mut pauses = Vec::new();
        let r = retry_with(5, |d| pauses.push(d), || {
            calls += 1;
            if calls < 3 { Err(err(32)) } else { Ok(calls) }
        });
        assert_eq!(r.unwrap(), 3);
        assert_eq!(pauses, vec![PAUSE, PAUSE]);
        assert!(PAUSE >= Duration::from_millis(50) && PAUSE <= Duration::from_millis(100));
    }

    #[test]
    fn access_denied_is_retried_too_and_gives_up_after_the_last_try() {
        let mut calls = 0;
        let r: io::Result<()> = retry_with(5, |_| {}, || {
            calls += 1;
            Err(err(5))
        });
        assert_eq!(calls, 5);
        assert_eq!(r.unwrap_err().raw_os_error(), Some(5));
    }

    #[test]
    fn other_errors_are_not_retried() {
        let mut calls = 0;
        let mut slept = false;
        let r: io::Result<()> = retry_with(5, |_| slept = true, || {
            calls += 1;
            Err(err(2)) // file not found
        });
        assert_eq!(calls, 1);
        assert!(!slept);
        assert_eq!(r.unwrap_err().raw_os_error(), Some(2));
        let mut calls = 0;
        let r: io::Result<()> = retry_with(5, |_| {}, || {
            calls += 1;
            Err(io::Error::other("boom"))
        });
        assert_eq!(calls, 1);
        assert!(r.is_err());
    }

    #[test]
    fn success_on_the_first_try_does_not_sleep() {
        let mut slept = false;
        assert_eq!(retry_with(5, |_| slept = true, || Ok(7)).unwrap(), 7);
        assert!(!slept);
    }
}
