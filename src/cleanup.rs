//! Uninstall cleanup: removes the stored keys and the app data folders (best effort).
//!
//! Only reached through `--uninstall-cleanup`, which the uninstaller runs after the user said yes.
//! It deletes the two legacy key slots and at most two directories, and refuses any directory that
//! does not look like one of the app's own data folders: `<app folder>\config` (named exactly
//! `config`, next to `cerberus-usage.exe`) and the old `%LOCALAPPDATA%\CerberusUsage`.

use std::path::{Path, PathBuf};

use crate::data_dir::{CONFIG_DIR_NAME, DATA_FILES, LEGACY_DIR_NAME};
use crate::i18n::{tr, tr_args};
use crate::secrets::{SecretStore, Slot};

/// Name of the executable that has to sit next to the `config` folder.
const APP_EXE: &str = "cerberus-usage.exe";

/// Files in `config` that are not in [`DATA_FILES`] (they are never moved from an old data folder).
/// Each can also be left behind as `.tmp` (a cut-short save) or `.bad` (moved aside as unreadable).
const CLEANUP_EXTRA_FILES: [&str; 5] =
    ["freellm-windows.json", "limits-statusline.json", "limits-api.json", "limits-api-wait.json", crate::applog::FILE];

/// Deletes both legacy key slots and the data folders. Returns problem lines (they only go to
/// `crash.log`); never panics. A folder that does not exist is not a problem.
///
/// `config_dir` (the data folder of this exe) is refused unless it is absolute, named exactly `config`,
/// and its parent holds `cerberus-usage.exe`. `legacy_dir` is refused unless it is absolute, not a drive
/// root and named exactly `CerberusUsage`.
pub fn uninstall_cleanup(store: &dyn SecretStore, config_dir: Option<&Path>, legacy_dir: Option<&Path>) -> Vec<String> {
    let mut problems = Vec::new();
    let mut doomed: Vec<&Path> = Vec::new();
    if let Some(dir) = config_dir {
        if is_config_dir(dir) { doomed.push(dir) } else { problems.push(tr("cleanup.dir_refused")) }
    }
    if let Some(dir) = legacy_dir {
        if is_legacy_dir(dir) { doomed.push(dir) } else { problems.push(tr("cleanup.dir_refused")) }
    }
    for (slot, key) in [
        (Slot::ApiKey, "cleanup.api_key_failed"),
        (Slot::AdminKey, "cleanup.admin_key_failed"),
        (Slot::FreeLlmKey, "cleanup.freellm_key_failed"),
    ] {
        if let Err(e) = store.delete(slot) {
            problems.push(tr_args(key, &[("error", &e.to_string())]));
        }
    }
    for dir in doomed {
        let result = if Some(dir) == config_dir { remove_config_dir(dir) } else { std::fs::remove_dir_all(dir) };
        match result {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty => problems.push(tr("cleanup.dir_foreign")),
            Err(e) => problems.push(tr_args("cleanup.dir_failed", &[("error", &e.to_string())])),
        }
    }
    problems
}

/// Deletes what the app itself puts in its `config` folder, then the folder with `remove_dir` (never
/// recursive): a folder that already existed and holds someone else's files keeps them and stays.
fn remove_config_dir(dir: &Path) -> std::io::Result<()> {
    let mut own: Vec<String> = DATA_FILES.iter().map(|n| n.to_string()).collect();
    own.extend(DATA_FILES.iter().map(|n| format!("{n}.moving")));
    own.extend(["settings.json.tmp", "scan_state.json.tmp"].map(String::from));
    for n in CLEANUP_EXTRA_FILES {
        own.extend([n.to_string(), format!("{n}.tmp"), format!("{n}.bad")]);
    }
    for name in own {
        match crate::io_retry::retry_transient(|| std::fs::remove_file(dir.join(&name))) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    match std::fs::remove_dir_all(dir.join("updates")) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    // A file deleted a moment ago can still count as present (delete pending, scanner): ask again briefly.
    let mut tries = 0;
    loop {
        match crate::io_retry::retry_transient(|| std::fs::remove_dir(dir)) {
            Err(e) if e.kind() == std::io::ErrorKind::DirectoryNotEmpty && tries < 4 => {
                tries += 1;
                std::thread::sleep(std::time::Duration::from_millis(75));
            }
            other => return other,
        }
    }
}

/// Absolute, named exactly `config`, and the parent holds `cerberus-usage.exe`.
fn is_config_dir(dir: &Path) -> bool {
    dir.is_absolute()
        && dir.file_name().is_some_and(|n| n == CONFIG_DIR_NAME)
        && dir.parent().is_some_and(|p| p.join(APP_EXE).is_file())
}

/// Absolute, not a drive root, and named exactly `CerberusUsage`.
fn is_legacy_dir(dir: &Path) -> bool {
    dir.is_absolute() && dir.parent().is_some() && dir.file_name().is_some_and(|n| n == LEGACY_DIR_NAME)
}

/// Process exit code of `--uninstall-cleanup`: 0 when everything was removed, 1 otherwise. The
/// uninstaller shows a message for any other code than 0.
pub fn exit_code(problems: &[String]) -> i32 {
    if problems.is_empty() { 0 } else { 1 }
}

/// Entry point for `--uninstall-cleanup`: runs the cleanup and logs leftovers to `crash.log`
/// only when a data folder survived (otherwise there would be nowhere to put the log).
/// Returns the exit code for the uninstaller (see [`exit_code`]).
pub fn run_uninstall_cleanup() -> i32 {
    let config = crate::data_dir::config_dir_beside_exe();
    let legacy = crate::data_dir::legacy_dir();
    if config.is_none() && legacy.is_none() {
        return 1;
    }
    let problems = uninstall_cleanup(&crate::secrets::KeyringStore::new(), config.as_deref(), legacy.as_deref());
    let code = exit_code(&problems);
    if problems.is_empty() {
        return code;
    }
    // Never recreate a folder that was just removed: log only into one that is still there.
    let survivor: Option<PathBuf> = [config, legacy].into_iter().flatten().find(|d| d.exists());
    if let Some(dir) = survivor {
        let log = dir.join("crash.log");
        let now = chrono::Local::now();
        for line in problems {
            let _ = crate::crash::append_entry(&log, &crate::crash::format_entry(now, None, &line));
        }
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct FakeStore {
        deleted: RefCell<Vec<Slot>>,
        fail: bool,
    }

    impl SecretStore for FakeStore {
        fn get(&self, _s: Slot) -> Result<Option<String>, crate::secrets::SecretError> {
            Ok(None)
        }
        fn set(&self, _s: Slot, _v: &str) -> Result<(), crate::secrets::SecretError> {
            Ok(())
        }
        fn delete(&self, s: Slot) -> Result<(), crate::secrets::SecretError> {
            self.deleted.borrow_mut().push(s);
            if self.fail { Err(crate::secrets::SecretError::StoreUnavailable) } else { Ok(()) }
        }
    }

    /// A fake app folder: `<tmp>\app\cerberus-usage.exe`, returns the (not yet created) `config` below it.
    fn app_with_exe(tmp: &Path) -> PathBuf {
        let app = tmp.join("app");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::write(app.join(APP_EXE), b"exe").unwrap();
        app.join("config")
    }

    #[test]
    fn uninstall_cleanup_deletes_all_three_slots() {
        let store = FakeStore::default();
        let problems = uninstall_cleanup(&store, None, None);
        assert!(problems.is_empty(), "{problems:?}");
        assert_eq!(*store.deleted.borrow(), vec![Slot::ApiKey, Slot::AdminKey, Slot::FreeLlmKey]);
    }

    #[test]
    fn cleanup_removes_keys_and_both_data_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let config = app_with_exe(tmp.path());
        std::fs::create_dir_all(config.join("updates")).unwrap();
        std::fs::write(config.join("settings.json"), b"{}").unwrap();
        std::fs::write(config.join("updates").join("x"), b"x").unwrap();
        let legacy = tmp.path().join("CerberusUsage");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("crash.log"), b"x").unwrap();
        std::fs::write(legacy.join(crate::applog::FILE), b"x").unwrap();
        let sibling = tmp.path().join("Other");
        std::fs::create_dir_all(&sibling).unwrap();

        let store = FakeStore::default();
        let problems = uninstall_cleanup(&store, Some(&config), Some(&legacy));

        assert!(problems.is_empty(), "{problems:?}");
        assert!(!config.exists() && !legacy.exists());
        assert!(sibling.exists(), "sibling directory must stay");
        assert!(tmp.path().join("app").join(APP_EXE).exists(), "only config goes, not the app folder content");
        assert_eq!(*store.deleted.borrow(), vec![Slot::ApiKey, Slot::AdminKey, Slot::FreeLlmKey]);
    }

    /// The files 1.2 added to the data folder, spelled out so a name lost from the list shows here.
    const NEW_IN_1_2: [&str; 12] = [
        "freellm-windows.json",
        "freellm-windows.json.tmp",
        "freellm-windows.json.bad",
        "limits-statusline.json",
        "limits-statusline.json.tmp",
        "limits-statusline.json.bad",
        "limits-api.json",
        "limits-api.json.tmp",
        "limits-api.json.bad",
        "limits-api-wait.json",
        "limits-api-wait.json.tmp",
        "limits-api-wait.json.bad",
    ];

    #[test]
    fn config_dir_with_all_1_2_files_is_removed() {
        let tmp = tempfile::tempdir().unwrap();
        let config = app_with_exe(tmp.path());
        std::fs::create_dir_all(config.join("updates")).unwrap();
        for name in DATA_FILES.iter().chain(NEW_IN_1_2.iter()) {
            std::fs::write(config.join(name), b"x").unwrap();
        }
        remove_config_dir(&config).unwrap();
        assert!(!config.exists());
    }

    #[test]
    fn foreign_file_still_keeps_the_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let config = app_with_exe(tmp.path());
        std::fs::create_dir_all(&config).unwrap();
        for name in NEW_IN_1_2.iter().copied().chain(["limits-other.json"]) {
            std::fs::write(config.join(name), b"x").unwrap();
        }
        let error = remove_config_dir(&config).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::DirectoryNotEmpty);
        let left: Vec<_> = std::fs::read_dir(&config).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["limits-other.json"]);
    }

    #[test]
    fn a_foreign_config_folder_keeps_its_own_files_and_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let config = app_with_exe(tmp.path());
        std::fs::create_dir_all(config.join("updates")).unwrap();
        std::fs::write(config.join("settings.json"), b"{}").unwrap();
        std::fs::write(config.join("crash.log"), b"x").unwrap();
        std::fs::write(config.join("tool.ini"), b"someone else").unwrap();
        std::fs::create_dir_all(config.join("their-folder")).unwrap();
        std::fs::write(config.join("their-folder").join("data"), b"theirs").unwrap();

        let problems = uninstall_cleanup(&FakeStore::default(), Some(&config), None);

        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("nicht von Cerberus Usage"), "{problems:?}");
        assert_eq!(std::fs::read(config.join("tool.ini")).unwrap(), b"someone else");
        assert!(config.join("their-folder").join("data").exists());
        assert!(!config.join("settings.json").exists() && !config.join("crash.log").exists() && !config.join("updates").exists());
        assert_eq!(exit_code(&problems), 1);
    }

    #[test]
    fn cleanup_removes_a_config_that_holds_keys_and_still_clears_the_legacy_slots() {
        use crate::secrets::SecretStore as _;
        let tmp = tempfile::tempdir().unwrap();
        let config_dir = app_with_exe(tmp.path());
        let path = config_dir.join("settings.json");
        let config = crate::config_store::ConfigStore::new(path.clone());
        config.set(Slot::ApiKey, "sk-ant-test-NICHTECHT-1234").unwrap();
        config.set(Slot::AdminKey, "sk-ant-admin01-NICHTECHT-5678").unwrap();
        assert!(path.exists());

        let legacy = FakeStore::default();
        let problems = uninstall_cleanup(&legacy, Some(&config_dir), None);

        assert!(problems.is_empty(), "{problems:?}");
        assert!(!config_dir.exists(), "the config with the keys goes with the data folder");
        assert_eq!(*legacy.deleted.borrow(), vec![Slot::ApiKey, Slot::AdminKey, Slot::FreeLlmKey]);
    }

    #[test]
    fn exit_code_is_zero_only_without_problems() {
        assert_eq!(exit_code(&[]), 0);
        assert_eq!(exit_code(&["Datenordner konnte nicht gelöscht werden".to_string()]), 1);
        // A failed cleanup run reports a non-zero code through the same path.
        let store = FakeStore { fail: true, ..Default::default() };
        let problems = uninstall_cleanup(&store, None, None);
        assert_eq!(exit_code(&problems), 1);
    }

    #[test]
    fn cleanup_reports_but_survives_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let config = app_with_exe(tmp.path());
        std::fs::create_dir_all(&config).unwrap();
        let store = FakeStore { fail: true, ..Default::default() };

        let problems = uninstall_cleanup(&store, Some(&config), None);

        // All three slots are tried even though the first failed; the folder is removed regardless.
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert_eq!(store.deleted.borrow().len(), 3);
        assert!(!config.exists());
        assert!(problems.iter().all(|p| !p.contains("sk-ant")));
    }

    #[test]
    fn cleanup_missing_data_dirs_are_not_a_problem() {
        let tmp = tempfile::tempdir().unwrap();
        let config = app_with_exe(tmp.path());
        let legacy = tmp.path().join("CerberusUsage");
        let problems = uninstall_cleanup(&FakeStore::default(), Some(&config), Some(&legacy));
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn config_dir_is_refused_unless_absolute_named_config_and_next_to_the_exe() {
        let tmp = tempfile::tempdir().unwrap();
        let good = app_with_exe(tmp.path());
        // Named right, but the parent has no cerberus-usage.exe.
        let no_exe = tmp.path().join("elsewhere").join("config");
        // Parent holds the exe, folder named wrong (also wrong case).
        let wrong_name = tmp.path().join("app").join("data");
        let app2 = tmp.path().join("app2");
        std::fs::create_dir_all(&app2).unwrap();
        std::fs::write(app2.join(APP_EXE), b"exe").unwrap();
        let upper = app2.join("Config");
        // The exe name is a directory, not a file.
        let exe_is_dir = tmp.path().join("odd");
        std::fs::create_dir_all(exe_is_dir.join(APP_EXE)).unwrap();
        let odd_config = exe_is_dir.join("config");
        for d in [&no_exe, &wrong_name, &upper, &odd_config] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(d.join("keep.txt"), b"keep").unwrap();
        }

        for bad in [
            no_exe.clone(),
            wrong_name.clone(),
            upper.clone(),
            odd_config.clone(),
            tmp.path().join("app"),
            tmp.path().to_path_buf(),
            PathBuf::from(r"C:\"),
            PathBuf::from(r"C:\config"),
            PathBuf::from("config"),
            PathBuf::from(r"..\config"),
            PathBuf::new(),
        ] {
            let store = FakeStore::default();
            let problems = uninstall_cleanup(&store, Some(&bad), None);
            assert_eq!(problems.len(), 1, "{bad:?}: {problems:?}");
            assert!(problems[0].contains("Datenordner"), "{problems:?}");
        }
        assert!(no_exe.join("keep.txt").exists() && wrong_name.join("keep.txt").exists() && upper.join("keep.txt").exists());
        assert!(odd_config.join("keep.txt").exists());
        assert!(tmp.path().join("app").join(APP_EXE).exists());
        // The good one is accepted (and does not exist yet: nothing to do).
        assert!(uninstall_cleanup(&FakeStore::default(), Some(&good), None).is_empty());
    }

    #[test]
    fn legacy_dir_is_refused_unless_named_exactly() {
        let tmp = tempfile::tempdir().unwrap();
        let wrong_name = tmp.path().join("Documents");
        std::fs::create_dir_all(&wrong_name).unwrap();
        std::fs::write(wrong_name.join("keep.txt"), b"keep").unwrap();
        let lower = tmp.path().join("cerberususage");
        std::fs::create_dir_all(&lower).unwrap();

        for bad in [
            wrong_name.clone(),
            lower.clone(),
            tmp.path().to_path_buf(),
            PathBuf::from(r"C:\"),
            PathBuf::from(r"CerberusUsage"),
            PathBuf::from(r"..\CerberusUsage"),
            PathBuf::new(),
        ] {
            let store = FakeStore::default();
            let problems = uninstall_cleanup(&store, None, Some(&bad));
            assert_eq!(problems.len(), 1, "{bad:?}: {problems:?}");
            assert!(problems[0].contains("Datenordner"), "{problems:?}");
        }
        assert!(wrong_name.join("keep.txt").exists());
        assert!(lower.exists());
        assert!(tmp.path().exists());
    }

    #[test]
    fn a_refused_directory_does_not_stop_the_other_one_or_the_slots() {
        let tmp = tempfile::tempdir().unwrap();
        let legacy = tmp.path().join("CerberusUsage");
        std::fs::create_dir_all(&legacy).unwrap();
        let store = FakeStore::default();
        let problems = uninstall_cleanup(&store, Some(&tmp.path().join("nope")), Some(&legacy));
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(!legacy.exists());
        assert_eq!(store.deleted.borrow().len(), 3);
    }
}
