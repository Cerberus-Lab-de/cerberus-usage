//! The one data folder of the app: `<exe folder>\config`, or `%LOCALAPPDATA%\CerberusUsage` when the
//! app folder is not writable. Everything the app keeps (`settings.json` with the keys, the scan
//! state, the price file, `crash.log`, the installer log, `updates\`) lives there.
//!
//! Version 1.1.0 and older kept the data in `%LOCALAPPDATA%\CerberusUsage`. On the first start after
//! the update [`prepare`] moves it, but only for an installed app (see [`may_move_data`]). The keys are
//! in `settings.json` and are no longer in the credential store, so the move must never lose that
//! file: every file is copied, hashed against its source and renamed into place, `settings.json` last
//! (its presence means "done"), and only files that were copied are deleted from the old folder.
//! Afterwards a quiet sweep removes what is certainly disposable from the old folder.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use sha2::{Digest, Sha256};

/// Name of the data folder beside the executable.
pub const CONFIG_DIR_NAME: &str = "config";
/// Name of the old data folder below `%LOCALAPPDATA%`.
pub const LEGACY_DIR_NAME: &str = "CerberusUsage";
/// The uninstaller Inno Setup puts next to the app: its presence means "installed".
pub const UNINSTALLER: &str = "unins000.exe";

pub const SETTINGS: &str = "settings.json";
const SCAN_STATE: &str = "scan_state.json";
/// Every file the app keeps in the data folder, in copy order: `settings.json` last. `updates\` is a
/// download cache and is not moved.
pub const DATA_FILES: [&str; 6] =
    [SCAN_STATE, "scan_state.json.bad", "prices.json", "crash.log", "update-install.log", SETTINGS];
/// A failed copy of these does not stop the move; they stay in the old folder for this run.
const OPTIONAL: [&str; 3] = ["scan_state.json.bad", "crash.log", "update-install.log"];
/// Left behind when a save is cut short (the installer ends the old app by force). Never the only copy.
const SAVE_TEMPS: [&str; 2] = ["settings.json.tmp", "scan_state.json.tmp"];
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

/// Something the window should say about the choice of folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Warn {
    /// `config` holds the settings but cannot be written to: it stays in use, saving will fail.
    NotWritable,
    /// The app folder cannot be used, the old folder is in use instead.
    UsingLegacy,
}

/// The decision of [`plan_dir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub choice: Option<DirChoice>,
    pub warn: Option<Warn>,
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

/// [`choose_dir`] plus where the data is: a `config` that already holds the settings stays in use
/// whatever the probe says (a second, empty set of data in the old folder would hide the keys).
/// `installed` false (a copy of the exe): the old folder as the only choice is not worth a warning.
pub fn plan_dir(
    exe_dir: Option<&Path>,
    legacy: Option<&Path>,
    writable: &dyn Fn(&Path) -> bool,
    config_has_settings: bool,
    installed: bool,
) -> Plan {
    let Some(exe_dir) = exe_dir else {
        return Plan { choice: choose_dir(None, legacy, writable), warn: None };
    };
    let beside = exe_dir.join(CONFIG_DIR_NAME);
    let ok = writable(&beside);
    if config_has_settings || ok {
        let warn = (!ok).then_some(Warn::NotWritable);
        return Plan { choice: Some(DirChoice::Beside(beside)), warn };
    }
    match legacy {
        Some(l) => Plan { choice: Some(DirChoice::Legacy(l.to_path_buf())), warn: installed.then_some(Warn::UsingLegacy) },
        None => Plan { choice: None, warn: None },
    }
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

/// The old data (and the old credential entries) may only be touched by the installed app, never by
/// a debug build or a copy of the exe: such a copy would take the real keys along into its own folder.
pub fn may_move_data(uninstaller_beside_exe: bool, debug_build: bool) -> bool {
    uninstaller_beside_exe && !debug_build
}

/// [`may_move_data`] for the running exe.
pub fn app_is_installed() -> bool {
    exe_dir().is_some_and(|d| may_move_data(d.join(UNINSTALLER).is_file(), cfg!(debug_assertions)))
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

/// What the start did about the data folder, for the notice in the window.
#[derive(Debug, Clone)]
pub struct StartupMove {
    pub result: MoveResult,
    /// The old folder (empty when there is none).
    pub from: PathBuf,
    /// The folder the data should be in: `<app folder>\config`.
    pub to: PathBuf,
    pub warn: Option<Warn>,
}

/// The outcome of [`resolve`].
#[derive(Debug, Clone)]
pub struct Resolved {
    /// The data folder for this run.
    pub dir: Option<PathBuf>,
    pub result: MoveResult,
}

/// Applies a plan: runs `mover` (old, new) when the data may move, and picks the folder for this run.
/// A failed move leaves the old folder untouched and in use.
pub fn resolve(
    plan: &Plan,
    legacy: Option<&Path>,
    installed: bool,
    mover: &dyn Fn(&Path, &Path) -> MoveResult,
) -> Resolved {
    match &plan.choice {
        Some(DirChoice::Beside(new)) => {
            let mut result = MoveResult::default();
            // A copy of the exe leaves the old data alone; a folder that cannot be written has no use for it.
            if installed && plan.warn != Some(Warn::NotWritable) && let Some(old) = legacy {
                result = mover(old, new);
            }
            let dir = match (&result.failed, legacy) {
                (Some(_), Some(old)) => Some(old.to_path_buf()),
                _ => Some(new.clone()),
            };
            Resolved { dir, result }
        }
        Some(DirChoice::Legacy(p)) => Resolved { dir: Some(p.clone()), result: MoveResult::default() },
        None => Resolved { dir: None, result: MoveResult::default() },
    }
}

/// Run once at start, after the single-instance lock: moves the old data folder (installed app only)
/// and fixes the answer of [`data_dir`] for the rest of the run. Returns what happened (the report is
/// also kept for [`take_startup_move`]).
pub fn prepare() -> MoveResult {
    let exe = exe_dir();
    let legacy = legacy_dir();
    let installed = app_is_installed();
    let config_has_settings = exe
        .as_ref()
        .is_some_and(|d| is_file(&d.join(CONFIG_DIR_NAME).join(SETTINGS)).unwrap_or(true));
    let plan = plan_dir(exe.as_deref(), legacy.as_deref(), &probe_writable, config_has_settings, installed);
    let resolved = resolve(&plan, legacy.as_deref(), installed, &move_data);
    let to = exe.map(|d| d.join(CONFIG_DIR_NAME)).or_else(|| legacy.clone()).unwrap_or_default();
    let report = StartupMove { result: resolved.result.clone(), from: legacy.unwrap_or_default(), to, warn: plan.warn };
    *STARTUP_MOVE.lock().unwrap_or_else(PoisonError::into_inner) = Some(report);
    let _ = DIR.set(resolved.dir);
    resolved.result
}

/// The report of [`prepare`], handed over once.
pub fn take_startup_move() -> Option<StartupMove> {
    STARTUP_MOVE.lock().unwrap_or_else(PoisonError::into_inner).take()
}

/// Outcome of [`move_data`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MoveResult {
    /// Everything arrived in the new folder (the copied old files are deleted).
    pub moved: bool,
    /// The move did not happen; the old folder is untouched and stays in use. Never holds file contents.
    pub failed: Option<String>,
    /// The old folder still exists after the move (or after finding a config that wins).
    pub old_left: Option<PathBuf>,
    /// The old `settings.json` is still there. It may hold keys, so this is worth its own notice.
    pub old_settings_left: bool,
}

/// Whether `path` is a file. Only `NotFound` counts as absent: any other error (a filter driver, a
/// lock, a denied folder) is an error and must not be read as "nothing there".
fn is_file(path: &Path) -> io::Result<bool> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(m.is_file()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn sha256_of(path: &Path) -> io::Result<Vec<u8>> {
    let bytes = crate::io_retry::retry_transient(|| std::fs::read(path))?;
    Ok(Sha256::digest(&bytes).to_vec())
}

fn identical(a: &Path, b: &Path) -> bool {
    matches!((sha256_of(a), sha256_of(b)), (Ok(x), Ok(y)) if x == y)
}

/// The target exists, differs, and was modified after the source: it holds newer data, keep it.
fn target_is_newer(src: &Path, dst: &Path) -> bool {
    let modified = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    match (modified(src), modified(dst)) {
        (Some(s), Some(d)) => d > s,
        _ => false,
    }
}

fn temp_name(name: &str) -> String {
    format!("{name}{TEMP_SUFFIX}")
}

fn remove_file_quiet(path: &Path) {
    let _ = crate::io_retry::retry_transient(|| std::fs::remove_file(path));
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
/// never deletes anything in the old folder that was not copied (the sweep aside).
pub fn move_data(old: &Path, new: &Path) -> MoveResult {
    move_with(old, new, &|_| Ok(()))
}

/// [`move_data`] with a hook that runs right before each file is renamed into place (tests make it fail).
fn move_with(old: &Path, new: &Path, before_rename: &dyn Fn(&str) -> io::Result<()>) -> MoveResult {
    let mut result = MoveResult::default();
    if old == new {
        return result;
    }
    let probe = |dir: &Path, name: &str| is_file(&dir.join(name)).map_err(|e| format!("{name}: {e}"));
    let seen = (|| Ok::<_, String>((probe(old, SETTINGS)?, probe(old, SCAN_STATE)?, probe(new, SETTINGS)?)))();
    let (old_settings, old_scan, new_settings) = match seen {
        Ok(v) => v,
        Err(e) => {
            result.failed = Some(e);
            return result;
        }
    };

    // Nothing to move. The old folder may still hold leftovers: clean them quietly.
    if !old_settings && !old_scan {
        sweep(old, new, &[]);
        return result;
    }

    // The new settings win: nothing is overwritten, identical old files are redundant.
    if new_settings {
        let out = sweep(old, new, &[]);
        result.old_settings_left = out.settings_left;
        result.old_left = out.dir_left.then(|| old.to_path_buf());
        return result;
    }

    if let Err(e) = std::fs::create_dir_all(new) {
        result.failed = Some(e.to_string());
        return result;
    }
    // Leftovers of an interrupted run.
    for name in DATA_FILES {
        let _ = std::fs::remove_file(new.join(temp_name(name)));
    }
    let mut copied: Vec<&str> = Vec::new();
    // Optional files that stayed behind, and files whose newer target was kept.
    let mut kept: Vec<&str> = Vec::new();
    for name in DATA_FILES {
        let optional = OPTIONAL.contains(&name);
        let outcome: Result<bool, String> = (|| {
            if !is_file(&old.join(name)).map_err(|e| e.to_string())? {
                return Ok(false);
            }
            let dst = new.join(name);
            if is_file(&dst).map_err(|e| e.to_string())? {
                if identical(&old.join(name), &dst) {
                    // A finished copy of an interrupted run.
                    return Ok(true);
                }
                if target_is_newer(&old.join(name), &dst) {
                    kept.push(name);
                    return Ok(false);
                }
            }
            copy_verified(old, new, name, before_rename).map_err(|e| e.to_string())?;
            Ok(true)
        })();
        match outcome {
            Ok(true) => copied.push(name),
            Ok(false) => {}
            Err(_) if optional => {
                let _ = std::fs::remove_file(new.join(temp_name(name)));
                kept.push(name);
            }
            Err(e) => {
                for n in DATA_FILES {
                    remove_file_quiet(&new.join(temp_name(n)));
                }
                for n in &copied {
                    remove_file_quiet(&new.join(n));
                }
                result.failed = Some(format!("{name}: {e}"));
                return result;
            }
        }
    }

    // Everything needed arrived: delete the copied files from old, settings first.
    for name in DATA_FILES.iter().rev().filter(|n| copied.contains(n)) {
        remove_file_quiet(&old.join(name));
    }
    result.moved = true;
    let out = sweep(old, new, &kept);
    result.old_settings_left = out.settings_left;
    result.old_left = out.dir_left.then(|| old.to_path_buf());
    result
}

/// What is left in the old folder after a sweep.
struct Swept {
    dir_left: bool,
    settings_left: bool,
}

/// Removes what is certainly disposable from the old folder, silently: the logs, the cut-short save
/// files, `updates\`, and any known file byte-identical to the one in the new folder; then `remove_dir`
/// (never recursive). A differing `settings.json` is never deleted. Acts only when the new folder holds
/// the settings or the old one has none; failures are ignored (the next start tries again).
/// `keep` names optional files that did not arrive and must stay.
fn sweep(old: &Path, new: &Path, keep: &[&str]) -> Swept {
    let old_has = is_file(&old.join(SETTINGS)).unwrap_or(true);
    let new_has = is_file(&new.join(SETTINGS)).unwrap_or(false);
    if old_has && !new_has {
        return Swept { dir_left: old.exists(), settings_left: true };
    }
    for name in OPTIONAL.iter().chain(SAVE_TEMPS.iter()) {
        if !keep.contains(name) {
            remove_file_quiet(&old.join(name));
        }
    }
    let _ = std::fs::remove_dir_all(old.join("updates"));
    for name in [SETTINGS, SCAN_STATE, "prices.json"] {
        let (o, n) = (old.join(name), new.join(name));
        if matches!(is_file(&o), Ok(true)) && matches!(is_file(&n), Ok(true)) && identical(&o, &n) {
            remove_file_quiet(&o);
        }
    }
    let settings_left = is_file(&old.join(SETTINGS)).unwrap_or(true);
    let dir_left = match std::fs::remove_dir(old) {
        Ok(()) => false,
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(_) => true,
    };
    Swept { dir_left, settings_left }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::windows::fs::OpenOptionsExt;
    use std::panic::{AssertUnwindSafe, catch_unwind};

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

    /// An empty `SOME.NAME.tmp` that another program puts in place of a file just deleted, holds
    /// locked and removes within 50 ms (seen with Kaspersky installed). The app writes no upper case
    /// names, so it is never one of ours.
    fn is_foreign_placeholder(entry: &std::fs::DirEntry) -> bool {
        let name = entry.file_name().to_string_lossy().into_owned();
        name.strip_suffix(".tmp").is_some_and(|stem| !stem.chars().any(|c| c.is_ascii_lowercase()))
            && entry.metadata().is_ok_and(|m| m.len() == 0)
    }

    /// The files in a folder, without foreign placeholders.
    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = match std::fs::read_dir(dir) {
            Ok(rd) => rd
                .map(|e| e.unwrap())
                .filter(|e| !is_foreign_placeholder(e))
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect(),
            Err(_) => vec!["<no folder>".to_string()],
        };
        v.sort();
        v
    }

    #[test]
    fn a_foreign_placeholder_is_not_counted_as_a_file_of_ours() {
        let tmp = tempfile::tempdir().unwrap();
        for name in ["SCAN_STATE.JSON.BAD.tmp", "CRASH.LOG.tmp", "settings.json.tmp", "crash.log.moving"] {
            put(tmp.path(), name, "");
        }
        put(tmp.path(), "NOT_EMPTY.tmp", "x");
        assert_eq!(names(tmp.path()), ["NOT_EMPTY.tmp", "crash.log.moving", "settings.json.tmp"]);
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

    /// Holds the file open so that others can read but not delete or write it (a sharing violation).
    fn hold_no_delete(path: &Path) -> std::fs::File {
        std::fs::OpenOptions::new().read(true).share_mode(1).open(path).unwrap()
    }

    /// Holds the file open exclusively: others cannot even read it.
    fn hold_exclusive(path: &Path) -> std::fs::File {
        std::fs::OpenOptions::new().read(true).share_mode(0).open(path).unwrap()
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

    // ---- the gate and the plan ----

    #[test]
    fn only_an_installed_release_build_moves_the_data() {
        assert!(may_move_data(true, false));
        assert!(!may_move_data(false, false), "a copy of the exe leaves the real data alone");
        assert!(!may_move_data(true, true), "a debug build never moves, even beside an uninstaller");
        assert!(!may_move_data(false, true));
    }

    #[test]
    fn a_config_with_settings_stays_in_use_even_when_the_probe_fails() {
        let plan = plan_dir(Some(Path::new(r"C:\App")), Some(Path::new(r"C:\Old")), &|_| false, true, true);
        assert_eq!(plan.choice, Some(DirChoice::Beside(p(r"C:\App\config"))));
        assert_eq!(plan.warn, Some(Warn::NotWritable));
        // Writable: no warning.
        let ok = plan_dir(Some(Path::new(r"C:\App")), Some(Path::new(r"C:\Old")), &|_| true, true, true);
        assert_eq!(ok.warn, None);
    }

    #[test]
    fn the_old_folder_as_fallback_comes_with_a_warning_for_an_installed_app() {
        let plan = plan_dir(Some(Path::new(r"C:\App")), Some(Path::new(r"C:\Old")), &|_| false, false, true);
        assert_eq!(plan.choice, Some(DirChoice::Legacy(p(r"C:\Old"))));
        assert_eq!(plan.warn, Some(Warn::UsingLegacy));
        // A copy of the exe has no other choice: no warning.
        let copy = plan_dir(Some(Path::new(r"C:\App")), Some(Path::new(r"C:\Old")), &|_| false, false, false);
        assert_eq!(copy.warn, None);
        // No exe path at all: no warning either.
        let none = plan_dir(None, Some(Path::new(r"C:\Old")), &|_| false, false, true);
        assert_eq!((none.choice, none.warn), (Some(DirChoice::Legacy(p(r"C:\Old"))), None));
    }

    #[test]
    fn a_file_named_config_gives_the_old_folder_with_a_warning() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("config"), b"x").unwrap();
        let plan = plan_dir(Some(tmp.path()), Some(Path::new(r"C:\Old")), &probe_writable, false, true);
        assert_eq!(plan.choice, Some(DirChoice::Legacy(p(r"C:\Old"))));
        assert_eq!(plan.warn, Some(Warn::UsingLegacy));
    }

    // ---- resolve ----

    fn plan_beside() -> Plan {
        Plan { choice: Some(DirChoice::Beside(p(r"C:\App\config"))), warn: None }
    }

    #[test]
    fn a_failed_move_keeps_running_from_the_old_folder() {
        let failing = |_: &Path, _: &Path| MoveResult { failed: Some("x".into()), ..Default::default() };
        let r = resolve(&plan_beside(), Some(Path::new(r"C:\Old")), true, &failing);
        assert_eq!(r.dir, Some(p(r"C:\Old")));
        assert!(r.result.failed.is_some());
    }

    #[test]
    fn a_good_move_runs_from_the_new_folder_and_sees_both_paths() {
        let seen = std::cell::RefCell::new(None);
        let ok = |o: &Path, n: &Path| {
            *seen.borrow_mut() = Some((o.to_path_buf(), n.to_path_buf()));
            MoveResult { moved: true, ..Default::default() }
        };
        let r = resolve(&plan_beside(), Some(Path::new(r"C:\Old")), true, &ok);
        assert_eq!(r.dir, Some(p(r"C:\App\config")));
        assert_eq!(*seen.borrow(), Some((p(r"C:\Old"), p(r"C:\App\config"))));
    }

    #[test]
    fn a_copy_of_the_exe_never_calls_the_mover() {
        let boom = |_: &Path, _: &Path| -> MoveResult { panic!("must not move") };
        let r = resolve(&plan_beside(), Some(Path::new(r"C:\Old")), false, &boom);
        assert_eq!(r.dir, Some(p(r"C:\App\config")));
        assert_eq!(r.result, MoveResult::default());
        // Nor does a folder that cannot be written to.
        let plan = Plan { warn: Some(Warn::NotWritable), ..plan_beside() };
        assert_eq!(resolve(&plan, Some(Path::new(r"C:\Old")), true, &boom).dir, Some(p(r"C:\App\config")));
    }

    #[test]
    fn legacy_and_nothing_resolve_without_moving() {
        let boom = |_: &Path, _: &Path| -> MoveResult { panic!("must not move") };
        let legacy = Plan { choice: Some(DirChoice::Legacy(p(r"C:\Old"))), warn: Some(Warn::UsingLegacy) };
        assert_eq!(resolve(&legacy, Some(Path::new(r"C:\Old")), true, &boom).dir, Some(p(r"C:\Old")));
        let none = Plan { choice: None, warn: None };
        assert_eq!(resolve(&none, None, true, &boom).dir, None);
    }

    // ---- the move ----

    #[test]
    fn moves_everything_and_deletes_old() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("app").join("config"));
        full_old(&old);
        let before = read(&old, "settings.json");

        let r = move_data(&old, &new);

        assert_eq!(r, MoveResult { moved: true, ..Default::default() });
        assert_eq!(read(&new, "settings.json"), before);
        assert_eq!(read(&new, "scan_state.json"), "state");
        assert_eq!(read(&new, "scan_state.json.bad"), "bad");
        assert_eq!(read(&new, "prices.json"), "prices");
        assert_eq!(read(&new, "crash.log"), "log");
        assert_eq!(read(&new, "update-install.log"), "ilog");
        assert!(!old.exists(), "old folder is gone");
        let temps = names(&new).iter().filter(|n| n.ends_with(TEMP_SUFFIX)).count();
        assert_eq!(temps, 0);
    }

    #[test]
    fn missing_optional_files_are_fine() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        put(&old, "settings.json", "{}");
        let r = move_data(&old, &new);
        assert_eq!(r, MoveResult { moved: true, ..Default::default() });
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
        assert!(old.join("prices.json").exists() && !new.exists(), "user content is never moved or deleted here");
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
        assert!(names(&new).is_empty(), "no moved file may remain in new");
        for n in DATA_FILES {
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
        for n in DATA_FILES {
            assert!(old.join(n).is_file(), "{n} must still be in old");
        }
        assert!(!new.join("settings.json").exists() && !new.join("scan_state.json").exists());
        assert!(new.join("prices.json").is_dir(), "the folder in the way is not ours to remove");
    }

    #[test]
    fn a_blocking_file_that_cannot_be_read_fails_the_move() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        for locked in ["prices.json", "scan_state.json", "settings.json"] {
            let guard = hold_exclusive(&old.join(locked));
            let r = move_data(&old, &new);
            drop(guard);
            assert!(!r.moved && r.failed.as_deref().is_some_and(|m| m.contains(locked)), "{locked}: {r:?}");
            for n in DATA_FILES {
                assert!(old.join(n).is_file(), "{locked}: {n} must still be in old");
            }
            assert!(names(&new).is_empty(), "{locked}: nothing may stay in new: {:?}", names(&new));
        }
    }

    #[test]
    fn a_locked_optional_file_is_skipped_and_stays_in_old() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        let guard = hold_exclusive(&old.join("update-install.log"));

        let r = move_data(&old, &new);

        drop(guard);
        assert!(r.moved && r.failed.is_none(), "{r:?}");
        assert_eq!(r.old_left.as_deref(), Some(old.as_path()));
        assert!(!r.old_settings_left);
        assert_eq!(names(&old), vec!["update-install.log"], "only the locked file stays, and it was not deleted");
        assert_eq!(read(&old, "update-install.log"), "ilog");
        assert!(!new.join("update-install.log").exists() && new.join("settings.json").is_file());
        // The next start sweeps the log away, quietly, and the folder with it.
        assert_eq!(move_data(&old, &new), MoveResult::default());
        assert!(!old.exists());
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
        assert!(r.old_settings_left, "the old settings differ and may hold keys");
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
        assert!(!r.old_settings_left);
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
        // What a killed run leaves: a temp file, a stale half copy, a finished copy, no settings.json.
        put(&new, "prices.json.moving", "partial tmp");
        put(&new, "scan_state.json", "half");
        std::fs::File::options()
            .write(true)
            .open(new.join("scan_state.json"))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1))
            .unwrap();
        put(&new, "crash.log", "log");

        let r = move_data(&old, &new);

        assert_eq!(r, MoveResult { moved: true, ..Default::default() });
        assert_eq!(read(&new, "scan_state.json"), "state", "the older partial copy is replaced");
        assert_eq!(read(&new, "prices.json"), "prices");
        assert!(!new.join("prices.json.moving").exists());
        assert!(new.join("settings.json").is_file());
        assert!(!old.exists());
    }

    #[test]
    fn a_target_newer_than_its_source_is_not_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        // The scan state in new was written after the old one: the app kept scanning in config.
        put(&new, "scan_state.json", "newer state");
        // Explicit time: file times are coarse, the two writes could share a tick.
        std::fs::File::options()
            .write(true)
            .open(new.join("scan_state.json"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(60))
            .unwrap();

        let r = move_data(&old, &new);

        assert!(r.moved, "{r:?}");
        assert_eq!(read(&new, "scan_state.json"), "newer state");
        assert_eq!(read(&old, "scan_state.json"), "state", "the stale one stays, it was not copied");
        assert_eq!(r.old_left.as_deref(), Some(old.as_path()));
        assert!(!old.join("settings.json").exists());
    }

    #[test]
    fn plain_text_key_does_not_stay_behind() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        put(&old, "scan_state.json.bad", "sk-ant-test also here");
        // Cut-short saves of the forced end of 1.1.0.
        put(&old, "settings.json.tmp", r#"{"api_key":{"form":"plain","value":"sk-ant-test"}}"#);
        put(&old, "scan_state.json.tmp", "sk-ant-test");
        let r = move_data(&old, &new);
        assert!(r.moved, "{r:?}");
        // Nothing is left in the old place at all.
        assert!(!old.exists(), "{:?}", names(&old));
        assert!(read(&new, "settings.json").contains("sk-ant-test"));
    }

    #[test]
    fn old_folder_with_foreign_file_stays() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        put(&old, "notes.txt", "mine");

        let r = move_data(&old, &new);

        assert!(r.moved && r.failed.is_none() && !r.old_settings_left);
        assert_eq!(r.old_left.as_deref(), Some(old.as_path()));
        assert_eq!(read(&old, "notes.txt"), "mine");
        assert_eq!(names(&old), vec!["notes.txt"]);
    }

    #[test]
    fn an_old_updates_folder_does_not_keep_the_old_folder_alive() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        put(&old.join("updates"), "CerberusUsage-Setup-1.1.1.exe", "installer");
        let r = move_data(&old, &new);
        assert_eq!(r, MoveResult { moved: true, ..Default::default() });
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

    // ---- delete failure, the sweep, kills ----

    #[test]
    fn an_old_settings_file_that_cannot_be_deleted_is_reported_as_such() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        let guard = hold_no_delete(&old.join("settings.json"));

        let r = move_data(&old, &new);

        assert!(r.moved && r.failed.is_none(), "{r:?}");
        assert!(r.old_settings_left, "the notice must know a file with keys remains");
        assert_eq!(r.old_left.as_deref(), Some(old.as_path()));
        assert_eq!(names(&old), vec!["settings.json"]);
        assert!(read(&new, "settings.json").contains("sk-ant-test"));

        // After one save the new file differs: the old one is never deleted by the sweep, and every start says so.
        put(&new, "settings.json", "saved later");
        let again = move_data(&old, &new);
        assert!(!again.moved && again.old_settings_left, "{again:?}");
        assert!(old.join("settings.json").exists());
        drop(guard);
    }

    #[test]
    fn the_sweep_clears_leftovers_at_later_starts_without_a_trigger() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        put(&new, "settings.json", "s");
        // What a relaunched installer leaves after a successful move.
        put(&old, "update-install.log", "ilog");
        put(&old.join("updates"), "CerberusUsage-Setup-1.1.1.exe", "installer");
        put(&old, "crash.log", "log");

        assert_eq!(move_data(&old, &new), MoveResult::default(), "silent");
        assert!(!old.exists());
        // Foreign content keeps the folder, still silent.
        put(&old, "update-install.log", "ilog");
        put(&old, "notes.txt", "mine");
        assert_eq!(move_data(&old, &new), MoveResult::default());
        assert_eq!(names(&old), vec!["notes.txt"]);
    }

    #[test]
    fn the_sweep_never_deletes_a_differing_settings_file() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        put(&new, "settings.json", "new");
        put(&old, "settings.json", "different");
        let r = move_data(&old, &new);
        assert!(r.old_settings_left);
        assert_eq!(read(&old, "settings.json"), "different");
    }

    #[test]
    fn the_sweep_does_nothing_while_the_new_settings_are_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
        full_old(&old);
        let r = sweep(&old, &new, &[]);
        assert!(r.settings_left && r.dir_left);
        for n in DATA_FILES {
            assert!(old.join(n).exists(), "{n}");
        }
    }

    #[test]
    fn only_not_found_counts_as_absent() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(matches!(is_file(&tmp.path().join("missing")), Ok(false)));
        assert!(matches!(is_file(tmp.path()), Ok(false)), "a folder is not a file");
        std::fs::write(tmp.path().join("f"), b"x").unwrap();
        assert!(matches!(is_file(&tmp.path().join("f")), Ok(true)));
        // An invalid name is an error, never "not there".
        assert!(is_file(&tmp.path().join("a<b")).is_err());
    }

    /// A kill (a panic that skips the rollback) before each rename leaves old complete, and the next start finishes.
    #[test]
    fn a_kill_before_each_rename_loses_nothing_and_the_next_start_finishes() {
        for kill_at in 0..6 {
            let tmp = tempfile::tempdir().unwrap();
            let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
            full_old(&old);
            let calls = std::cell::Cell::new(0);
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                move_with(&old, &new, &|_| {
                    let n = calls.get();
                    calls.set(n + 1);
                    if n == kill_at { panic!("killed") } else { Ok(()) }
                })
            }));
            assert!(outcome.is_err(), "kill_at {kill_at}");
            for n in DATA_FILES {
                assert!(old.join(n).is_file(), "kill_at {kill_at}: {n} must still be in old");
            }
            let r = move_data(&old, &new);
            assert!(r.moved && r.failed.is_none() && r.old_left.is_none(), "kill_at {kill_at}: {r:?}");
            assert!(!old.exists(), "kill_at {kill_at}");
            assert_eq!(names(&new).len(), 6, "kill_at {kill_at}: {:?}", names(&new));
        }
    }

    /// A kill during the delete phase: every state after k deletes ends clean at the next start.
    #[test]
    fn a_kill_during_the_delete_phase_is_cleaned_up_at_the_next_start() {
        let delete_order: Vec<&str> = DATA_FILES.iter().rev().copied().collect();
        for with_scan_state in [true, false] {
            for k in 0..=6 {
                let tmp = tempfile::tempdir().unwrap();
                let (old, new) = (tmp.path().join("old"), tmp.path().join("config"));
                full_old(&old);
                if !with_scan_state {
                    std::fs::remove_file(old.join("scan_state.json")).unwrap();
                }
                assert!(move_data(&old, &new).moved);
                // Rebuild the state after k deletes: the old files that were not deleted yet are back.
                std::fs::create_dir_all(&old).unwrap();
                for name in &delete_order[k..] {
                    if with_scan_state || *name != "scan_state.json" {
                        std::fs::copy(new.join(name), old.join(name)).unwrap();
                    }
                }
                let r = move_data(&old, &new);
                assert!(r.failed.is_none() && !r.old_settings_left, "scan {with_scan_state} k {k}: {r:?}");
                assert!(!old.exists(), "scan {with_scan_state} k {k}: {:?}", names(&old));
                assert!(read(&new, "settings.json").contains("sk-ant-test"));
            }
        }
    }
}
