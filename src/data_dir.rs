//! The one data folder of the app: `<exe folder>\config`, or `%LOCALAPPDATA%\CerberusUsage` when the
//! app folder is not writable. Everything the app keeps (`settings.json` with the keys, the scan
//! state, the price file, `crash.log`, the installer log, `updates\`) lives there.
//!
//! Version 1.1.0 and older kept the data in `%LOCALAPPDATA%\CerberusUsage`. On the first start after
//! the update [`prepare`] moves it. The keys are in `settings.json` and are no longer in the credential
//! store, so the move must never lose that file: every file is copied, hashed against its source and
//! renamed into place, `settings.json` last (its presence means "done"), and the old files are deleted
//! only when everything arrived.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use sha2::{Digest, Sha256};

/// Name of the data folder beside the executable.
pub const CONFIG_DIR_NAME: &str = "config";
/// Name of the old data folder below `%LOCALAPPDATA%`.
pub const LEGACY_DIR_NAME: &str = "CerberusUsage";

const SETTINGS: &str = "settings.json";
/// Moved before `settings.json`, in this order. `updates\` is a download cache and is not moved.
const OTHER_FILES: [&str; 5] =
    ["scan_state.json", "scan_state.json.bad", "prices.json", "crash.log", "update-install.log"];
/// Suffix of a file that is still being copied.
const TEMP_SUFFIX: &str = ".moving";

/// Where the data lives for this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirChoice {
    /// `<exe folder>\config`.
    Beside(PathBuf),
    /// `%LOCALAPPDATA%\CerberusUsage`.
    Legacy(PathBuf),
}

impl DirChoice {
    pub fn path(&self) -> &Path {
        match self {
            DirChoice::Beside(p) | DirChoice::Legacy(p) => p,
        }
    }
}

/// `<exe_dir>\config` when `writable` says so, otherwise the legacy folder. `None` when neither exists.
pub fn choose_dir(
    exe_dir: Option<&Path>,
    legacy: Option<&Path>,
    writable: &dyn Fn(&Path) -> bool,
) -> Option<DirChoice> {
    if let Some(exe_dir) = exe_dir {
        let beside = exe_dir.join(CONFIG_DIR_NAME);
        if writable(&beside) {
            return Some(DirChoice::Beside(beside));
        }
    }
    legacy.map(|p| DirChoice::Legacy(p.to_path_buf()))
}

/// Creates the folder, then creates and deletes a temporary file in it.
pub fn probe_writable(dir: &Path) -> bool {
    if std::fs::create_dir_all(dir).is_err() {
        return false;
    }
    let probe = dir.join(format!(".write-test-{}", std::process::id()));
    let ok = std::fs::write(&probe, b"x").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

/// `%LOCALAPPDATA%\CerberusUsage`, `None` without `LOCALAPPDATA`.
pub fn legacy_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|v| !v.is_empty())
        .map(|p| PathBuf::from(p).join(LEGACY_DIR_NAME))
}

/// `<exe folder>\config`, whether or not it exists or is writable.
pub fn config_dir_beside_exe() -> Option<PathBuf> {
    exe_dir().map(|d| d.join(CONFIG_DIR_NAME))
}

/// Where the data is right now, before [`prepare`] has run: the folder that holds a `settings.json`
/// (the new one first), else the one the move would pick. Looks only, never creates or writes.
fn early_dir() -> Option<PathBuf> {
    let beside = config_dir_beside_exe();
    let legacy = legacy_dir();
    let holding = [&beside, &legacy].into_iter().flatten().find(|d| d.join(SETTINGS).is_file()).cloned();
    holding.or(beside).or(legacy)
}

/// The settings file as it is at this moment, for the language read before the move has run.
pub fn early_settings_path() -> Option<PathBuf> {
    early_dir().map(|d| d.join(SETTINGS))
}

static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
static STARTUP_MOVE: Mutex<Option<StartupMove>> = Mutex::new(None);

/// The data folder of this process. Fixed by [`prepare`] (including the fallback to the old folder
/// after a failed move); before that, and in tools that never call it, the folder that holds the data now.
/// Unit tests get a throwaway folder below the system temp directory that is never created here, so
/// no test can reach the real folders.
#[cfg(not(test))]
pub fn data_dir() -> Option<PathBuf> {
    DIR.get().cloned().unwrap_or_else(early_dir)
}

#[cfg(test)]
pub fn data_dir() -> Option<PathBuf> {
    Some(std::env::temp_dir().join(format!("cerberus-usage-unit-tests-{}", std::process::id())).join(CONFIG_DIR_NAME))
}

/// [`data_dir`], or a folder below the system temp directory when there is none at all.
pub fn data_dir_or_temp() -> PathBuf {
    data_dir().unwrap_or_else(|| std::env::temp_dir().join(LEGACY_DIR_NAME))
}

/// What the start-up move did, for the notice in the window.
#[derive(Debug, Clone)]
pub struct StartupMove {
    pub result: MoveResult,
    pub from: PathBuf,
    pub to: PathBuf,
}

/// Run once at start, after the single-instance lock: moves the old data folder and fixes the answer of
/// [`data_dir`] for the rest of the run. Returns what happened (also kept for [`take_startup_move`]).
pub fn prepare() -> MoveResult {
    let exe = exe_dir();
    let legacy = legacy_dir();
    let choice = choose_dir(exe.as_deref(), legacy.as_deref(), &probe_writable);
    let mut result = MoveResult::default();
    let dir = match (&choice, &legacy) {
        (Some(DirChoice::Beside(new)), Some(old)) => {
            result = move_data(old, new);
            // A failed move leaves the old folder untouched: keep running from it.
            if result.failed.is_some() { Some(old.clone()) } else { Some(new.clone()) }
        }
        (Some(c), _) => Some(c.path().to_path_buf()),
        (None, _) => None,
    };
    if let (Some(DirChoice::Beside(new)), Some(old)) = (&choice, &legacy) {
        let mut slot = STARTUP_MOVE.lock().unwrap_or_else(PoisonError::into_inner);
        *slot = Some(StartupMove { result: result.clone(), from: old.clone(), to: new.clone() });
    }
    let _ = DIR.set(dir);
    result
}

/// The report of [`prepare`], handed over once.
pub fn take_startup_move() -> Option<StartupMove> {
    STARTUP_MOVE.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// Outcome of [`move_data`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoveResult {
    /// Everything arrived in the new folder (the old files are deleted unless `old_left` says otherwise).
    pub moved: bool,
    /// The move did not happen; the old folder is untouched and stays in use. Never holds file contents.
    pub failed: Option<String>,
    /// The old folder still holds something after the move (or after finding a config that wins).
    pub old_left: Option<PathBuf>,
}

fn sha256_of(path: &Path) -> io::Result<Vec<u8>> {
    let bytes = crate::io_retry::retry_transient(|| std::fs::read(path))?;
    Ok(Sha256::digest(&bytes).to_vec())
}

fn temp_name(name: &str) -> String {
    format!("{name}{TEMP_SUFFIX}")
}

/// Copies `old\name` to `new\name` through a temporary name: write, `sync_all`, compare hashes, rename.
fn copy_verified(old: &Path, new: &Path, name: &str, before_rename: &dyn Fn(&str) -> io::Result<()>) -> io::Result<()> {
    let src = old.join(name);
    let tmp = new.join(temp_name(name));
    let dst = new.join(name);
    let bytes = crate::io_retry::retry_transient(|| std::fs::read(&src))?;
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    if sha256_of(&tmp)?[..] != Sha256::digest(&bytes)[..] {
        return Err(io::Error::other("copy does not match the source"));
    }
    before_rename(name)?;
    crate::io_retry::retry_transient(|| std::fs::rename(&tmp, &dst))
}

/// Moves the data of the old folder into the new one (rules in the module comment). Never panics and
/// never deletes anything in the old folder before everything has arrived.
pub fn move_data(old: &Path, new: &Path) -> MoveResult {
    move_with(old, new, &|_| Ok(()))
}

/// [`move_data`] with a hook that runs right before each file is renamed into place (tests make it fail).
fn move_with(old: &Path, new: &Path, before_rename: &dyn Fn(&str) -> io::Result<()>) -> MoveResult {
    let mut result = MoveResult::default();
    if old == new || (!old.join(SETTINGS).is_file() && !old.join("scan_state.json").is_file()) {
        return result;
    }
    let names: Vec<&str> = OTHER_FILES.iter().copied().chain(std::iter::once(SETTINGS)).collect();

    // The new settings win: nothing is overwritten, identical old files are redundant.
    if new.join(SETTINGS).is_file() {
        for name in &names {
            let (o, n) = (old.join(name), new.join(name));
            if o.is_file() && n.is_file() {
                if let (Ok(a), Ok(b)) = (sha256_of(&o), sha256_of(&n)) {
                    if a == b {
                        let _ = crate::io_retry::retry_transient(|| std::fs::remove_file(&o));
                    }
                }
            }
        }
        result.old_left = remove_old_dir(old);
        return result;
    }

    if let Err(e) = std::fs::create_dir_all(new) {
        result.failed = Some(e.to_string());
        return result;
    }
    // Leftovers of an interrupted run (partial files stay: the next copy replaces them).
    for name in &names {
        let _ = std::fs::remove_file(new.join(temp_name(name)));
    }
    let mut copied: Vec<&str> = Vec::new();
    for name in &names {
        if !old.join(name).is_file() {
            continue;
        }
        match copy_verified(old, new, name, before_rename) {
            Ok(()) => copied.push(name),
            Err(e) => {
                for n in &names {
                    let _ = std::fs::remove_file(new.join(temp_name(n)));
                }
                for n in &copied {
                    let _ = std::fs::remove_file(new.join(n));
                }
                result.failed = Some(format!("{name}: {e}"));
                return result;
            }
        }
    }

    // Everything arrived: the old files go, settings first.
    for name in names.iter().rev() {
        let o = old.join(name);
        if o.is_file() {
            let _ = crate::io_retry::retry_transient(|| std::fs::remove_file(&o));
        }
    }
    result.moved = true;
    result.old_left = remove_old_dir(old);
    result
}

/// Removes the old folder when only a download cache is left; `Some(old)` when it still holds
/// something. `remove_dir` only: a folder with content stays.
fn remove_old_dir(old: &Path) -> Option<PathBuf> {
    // `updates\` holds installer downloads of the old version, a cache the app deletes at every start.
    let _ = std::fs::remove_dir_all(old.join("updates"));
    match std::fs::remove_dir(old) {
        Ok(()) => None,
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(_) => Some(old.to_path_buf()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn put(dir: &Path, name: &str, content: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(name), content).unwrap();
    }

    fn read(dir: &Path, name: &str) -> String {
        std::fs::read_to_string(dir.join(name)).unwrap()
    }

    /// An old folder with every movable file; the settings hold a plain text key.
    fn full_old(dir: &Path) {
        put(dir, "settings.json", r#"{"api_key":{"form":"plain","value":"sk-ant-test"}}"#);
        put(dir, "scan_state.json", "state");
        put(dir, "scan_state.json.bad", "bad");
        put(dir, "prices.json", "prices");
        put(dir, "crash.log", "log");
        put(dir, "update-install.log", "ilog");
    }

    #[test]
    fn beside_the_exe_when_writable() {
        let c = choose_dir(Some(Path::new(r"C:\App")), Some(Path::new(r"C:\Old")), &|_| true);
        assert_eq!(c, Some(DirChoice::Beside(p(r"C:\App\config"))));
    }

    #[test]
    fn legacy_when_not_writable() {
        let c = choose_dir(Some(Path::new(r"C:\App")), Some(Path::new(r"C:\Old")), &|_| false);
        assert_eq!(c, Some(DirChoice::Legacy(p(r"C:\Old"))));
    }

    #[test]
    fn legacy_without_exe_path() {
        let c = choose_dir(None, Some(Path::new(r"C:\Old")), &|_| true);
        assert_eq!(c, Some(DirChoice::Legacy(p(r"C:\Old"))));
    }

    #[test]
    fn none_without_anything() {
        assert_eq!(choose_dir(None, None, &|_| true), None);
        assert_eq!(choose_dir(Some(Path::new(r"C:\App")), None, &|_| false), None);
    }

    #[test]
    fn probe_creates_the_folder_and_leaves_nothing_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("config");
        assert!(probe_writable(&dir));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        // A file in the way is not a folder: not writable.
        let file = tmp.path().join("file");
        std::fs::write(&file, b"x").unwrap();
        assert!(!probe_writable(&file.join("config")));
    }

    #[test]
    fn unit_tests_never_get_a_real_folder() {
        let d = data_dir().unwrap();
        assert!(d.starts_with(std::env::temp_dir()) && d.ends_with("config"), "{d:?}");
        assert!(!d.exists(), "asking for the folder must not create it");
    }

    #[test]
    fn moves_everything_and_deletes_old() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("app").join("config"));
        full_old(&old);
        let before = read(&old, "settings.json");

        let r = move_data(&old, &new);

        assert_eq!(r, MoveResult { moved: true, failed: None, old_left: None });
        assert_eq!(read(&new, "settings.json"), before);
        assert_eq!(read(&new, "scan_state.json"), "state");
        assert_eq!(read(&new, "scan_state.json.bad"), "bad");
        assert_eq!(read(&new, "prices.json"), "prices");
        assert_eq!(read(&new, "crash.log"), "log");
        assert_eq!(read(&new, "update-install.log"), "ilog");
        assert!(!old.exists(), "old folder is gone");
        let temps = std::fs::read_dir(&new).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(TEMP_SUFFIX)).count();
        assert_eq!(temps, 0);
    }

    #[test]
    fn missing_optional_files_are_fine() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        put(&old, "settings.json", "{}");
        let r = move_data(&old, &new);
        assert!(r.moved && r.failed.is_none() && r.old_left.is_none(), "{r:?}");
        assert_eq!(read(&new, "settings.json"), "{}");
        assert!(!old.exists());
    }

    #[test]
    fn scan_state_alone_is_moved_too() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        put(&old, "scan_state.json", "state");
        let r = move_data(&old, &new);
        assert!(r.moved, "{r:?}");
        assert_eq!(read(&new, "scan_state.json"), "state");
        assert!(!new.join("settings.json").exists());
    }

    #[test]
    fn nothing_to_do_without_the_two_trigger_files_or_for_the_same_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        put(&old, "prices.json", "prices");
        assert_eq!(move_data(&old, &new), MoveResult::default());
        assert!(old.join("prices.json").exists() && !new.exists());
        full_old(&old);
        assert_eq!(move_data(&old, &old), MoveResult::default());
        assert!(old.join("settings.json").exists());
        assert_eq!(move_data(&tmp.path().join("missing"), &new), MoveResult::default());
    }

    #[test]
    fn settings_move_last() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        let order = std::cell::RefCell::new(Vec::new());

        // The hook fails on settings.json, the last file.
        let r = move_with(&old, &new, &|name| {
            order.borrow_mut().push(name.to_string());
            if name == "settings.json" { Err(io::Error::other("boom")) } else { Ok(()) }
        });

        assert_eq!(order.borrow().last().map(String::as_str), Some("settings.json"));
        assert_eq!(order.borrow().len(), 6);
        assert!(r.failed.is_some() && !r.moved, "{r:?}");
        let left: Vec<_> = std::fs::read_dir(&new).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(left.is_empty(), "no moved file may remain in new: {left:?}");
        for n in ["settings.json", "scan_state.json", "scan_state.json.bad", "prices.json", "crash.log", "update-install.log"] {
            assert!(old.join(n).is_file(), "{n} must still be in old");
        }
    }

    #[test]
    fn failure_keeps_old_and_reports() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        // A folder where prices.json has to go.
        std::fs::create_dir_all(new.join("prices.json")).unwrap();

        let r = move_data(&old, &new);

        assert!(!r.moved && r.old_left.is_none(), "{r:?}");
        let msg = r.failed.expect("must report the failure");
        assert!(msg.contains("prices.json") && !msg.contains("sk-ant"), "{msg}");
        for n in ["settings.json", "scan_state.json", "scan_state.json.bad", "prices.json", "crash.log", "update-install.log"] {
            assert!(old.join(n).is_file(), "{n} must still be in old");
        }
        assert!(!new.join("settings.json").exists() && !new.join("scan_state.json").exists());
        assert!(new.join("prices.json").is_dir(), "the folder in the way is not ours to remove");
    }

    #[test]
    fn existing_config_wins_and_nothing_is_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        put(&new, "settings.json", "new settings");
        put(&new, "prices.json", "new prices");

        let r = move_data(&old, &new);

        assert!(!r.moved && r.failed.is_none(), "{r:?}");
        assert_eq!(r.old_left.as_deref(), Some(old.as_path()));
        assert_eq!(read(&new, "settings.json"), "new settings");
        assert_eq!(read(&new, "prices.json"), "new prices");
        assert!(!new.join("scan_state.json").exists(), "nothing is copied over");
        assert!(old.join("settings.json").exists() && old.join("prices.json").exists() && old.join("scan_state.json").exists());
    }

    #[test]
    fn identical_old_file_is_removed_when_config_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        put(&old, "settings.json", "same");
        put(&old, "scan_state.json", "old state");
        put(&new, "settings.json", "same");
        put(&new, "scan_state.json", "different");

        let r = move_data(&old, &new);

        assert!(!old.join("settings.json").exists(), "identical file is redundant");
        assert!(old.join("scan_state.json").exists(), "a different file stays");
        assert_eq!(read(&new, "scan_state.json"), "different");
        assert_eq!(r.old_left.as_deref(), Some(old.as_path()));
    }

    #[test]
    fn config_that_wins_over_a_fully_identical_old_folder_removes_it() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        put(&old, "settings.json", "same");
        put(&new, "settings.json", "same");
        let r = move_data(&old, &new);
        assert_eq!(r, MoveResult::default());
        assert!(!old.exists());
    }

    #[test]
    fn interrupted_move_finishes_next_time() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        // What a killed run leaves: a temp file, a half-written copy, a finished copy, no settings.json.
        put(&new, "prices.json.moving", "partial tmp");
        put(&new, "scan_state.json", "half");
        put(&new, "crash.log", "log");

        let r = move_data(&old, &new);

        assert_eq!(r, MoveResult { moved: true, failed: None, old_left: None });
        assert_eq!(read(&new, "scan_state.json"), "state", "the partial copy is replaced");
        assert_eq!(read(&new, "prices.json"), "prices");
        assert!(!new.join("prices.json.moving").exists());
        assert!(new.join("settings.json").is_file());
        assert!(!old.exists());
    }

    #[test]
    fn plain_text_key_does_not_stay_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        put(&old, "scan_state.json.bad", "sk-ant-test also here");
        let r = move_data(&old, &new);
        assert!(r.moved, "{r:?}");
        // Nothing is left in the old place at all.
        assert!(!old.exists());
        assert!(read(&new, "settings.json").contains("sk-ant-test"));
    }

    #[test]
    fn old_folder_with_foreign_file_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        put(&old, "notes.txt", "mine");

        let r = move_data(&old, &new);

        assert!(r.moved && r.failed.is_none());
        assert_eq!(r.old_left.as_deref(), Some(old.as_path()));
        assert_eq!(read(&old, "notes.txt"), "mine");
        assert!(!old.join("settings.json").exists(), "moved files are gone from old");
        assert_eq!(std::fs::read_dir(&old).unwrap().count(), 1);
    }

    #[test]
    fn an_old_updates_folder_does_not_keep_the_old_folder_alive() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        put(&old.join("updates"), "CerberusUsage-Setup-1.1.1.exe", "installer");
        let r = move_data(&old, &new);
        assert_eq!(r, MoveResult { moved: true, failed: None, old_left: None });
        assert!(!old.exists());
        assert!(!new.join("updates").exists(), "updates is not moved");
    }

    #[test]
    fn second_run_is_quiet() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        assert!(move_data(&old, &new).moved);
        let before = read(&new, "settings.json");
        assert_eq!(move_data(&old, &new), MoveResult::default());
        assert_eq!(read(&new, "settings.json"), before);
    }
}
