//! Retry for file operations that fail for a moment on Windows because another process (antivirus,
//! indexer, backup) holds the file: raw os error 5 (access denied) or 32 (sharing violation).

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};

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

/// Creates a new, empty file `<path>.cu-<process>-<n>.tmp` for writing. It never opens a file that
/// is already there, so the caller owns it and may remove it.
pub(crate) fn create_unique_tmp(path: &Path) -> io::Result<(PathBuf, fs::File)> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let mut tries = 0;
    loop {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".cu-{}-{}.tmp", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let name = PathBuf::from(name);
        match fs::OpenOptions::new().write(true).create_new(true).open(&name) {
            Ok(file) => return Ok((name, file)),
            // Left over from an earlier process with the same id.
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && tries < 100 => tries += 1,
            Err(e) => return Err(e),
        }
    }
}

/// `path` as NUL-terminated UTF-16 in the `\\?\` form, which a raw Windows call needs beyond 260
/// characters (std converts on its own).
fn verbatim(path: &Path) -> io::Result<Vec<u16>> {
    use std::os::windows::ffi::OsStrExt;
    // Makes it absolute with backslashes only; a verbatim path stays as it is.
    let full: Vec<u16> = std::path::absolute(path)?.as_os_str().encode_wide().collect();
    let starts = |prefix: &str| full.iter().copied().take(prefix.len()).eq(prefix.encode_utf16());
    let (prefix, skip) = if starts(r"\\?\") || starts(r"\\.\") {
        ("", 0)
    } else if starts(r"\\") {
        (r"\\?\UNC\", 2)
    } else {
        (r"\\?\", 0)
    };
    Ok(prefix.encode_utf16().chain(full.into_iter().skip(skip)).chain(Some(0)).collect())
}

/// Renames `from` to `to` in one step, but only if there is nothing at `to`: a file that is there
/// is never replaced, the error is then `AlreadyExists`.
pub(crate) fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let (from, to) = (verbatim(from)?, verbatim(to)?);
    // SAFETY: both strings are valid NUL-terminated UTF-16 and live across the call.
    let moved = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_WRITE_THROUGH) };
    if moved == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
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

    #[test]
    fn a_unique_tmp_never_reuses_a_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("file.json");
        let (first, mut file) = create_unique_tmp(&path).unwrap();
        file.write_all(b"one").unwrap();
        let (second, _other) = create_unique_tmp(&path).unwrap();
        assert_ne!(first, second);
        assert_eq!(first.parent(), path.parent());
        assert_ne!(first, dir.path().join("file.json.tmp"));
        drop(file);
        assert_eq!(fs::read(&first).unwrap(), b"one");
    }

    #[test]
    fn rename_new_never_replaces() {
        let dir = tempdir().unwrap();
        let (from, to) = (dir.path().join("a"), dir.path().join("b"));
        fs::write(&from, b"new").unwrap();
        fs::write(&to, b"theirs").unwrap();
        assert_eq!(rename_new(&from, &to).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&to).unwrap(), b"theirs");
        fs::remove_file(&to).unwrap();
        rename_new(&from, &to).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"new");
        assert!(!from.exists());
    }

    #[test]
    fn rename_new_works_beyond_max_path() {
        let dir = tempdir().unwrap();
        let mut deep = dir.path().to_path_buf();
        for _ in 0..6 {
            deep.push("d".repeat(50));
        }
        fs::create_dir_all(&deep).unwrap();
        let (from, to) = (deep.join("a"), deep.join("b"));
        assert!(to.as_os_str().len() > 260);
        fs::write(&from, b"new").unwrap();
        rename_new(&from, &to).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"new");
    }

    #[test]
    fn verbatim_prefixes_drive_and_share_paths_once() {
        let got = |p: &str| String::from_utf16(&verbatim(Path::new(p)).unwrap()).unwrap();
        for (path, want) in [
            (r"C:\a\b", r"\\?\C:\a\b"),
            ("C:/a/b", r"\\?\C:\a\b"),
            (r"\\server\share\f", r"\\?\UNC\server\share\f"),
            (r"\\?\C:\a", r"\\?\C:\a"),
            (r"\\?\UNC\server\share\f", r"\\?\UNC\server\share\f"),
        ] {
            assert_eq!(got(path), format!("{want}\0"), "{path}");
        }
        assert!(got("relative").starts_with(r"\\?\"));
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
