//! User settings (`settings.json` in the data folder, see `data_dir`: `<app folder>\config`, or
//! `%LOCALAPPDATA%\CerberusUsage` when the app folder is not writable): credit baseline, top-ups, alert limits.
//!
//! All amounts are nano-USD (`u64`), timestamps are RFC 3339. API and admin keys live here too,
//! encrypted with DPAPI by default (see `config_store`).

use std::io::{self, Write};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::i18n::{tr, tr_args};

/// Credit balance at a known point in time (read from the Console by the user).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    pub amount_nano: u64,
    pub at: DateTime<Utc>,
}

/// Credit added after the baseline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TopUp {
    pub amount_nano: u64,
    pub at: DateTime<Utc>,
}

/// How a stored key value is encoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyForm {
    /// Base64 of a DPAPI blob (current Windows user).
    Dpapi,
    /// The key itself, readable in the file.
    Plain,
}

/// A key as stored in `settings.json`. `Debug` never prints the value.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredKey {
    pub form: KeyForm,
    pub value: String,
}

impl std::fmt::Debug for StoredKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredKey").field("form", &self.form).field("value", &"<redacted>").finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub baseline: Option<Baseline>,
    pub topups: Vec<TopUp>,
    pub monthly_budget_nano: Option<u64>,
    pub low_balance_nano: Option<u64>,
    /// Obsidian executable; `None` searches the usual locations.
    pub obsidian_path: Option<PathBuf>,
    /// Claude projects folder; `None` uses `CLAUDE_CONFIG_DIR` or `%USERPROFILE%\.claude\projects`.
    pub logs_root: Option<PathBuf>,
    /// Look for new releases on GitHub (at start and every 24 h). Off: no request to GitHub unless the
    /// user asks for a check or installs.
    #[serde(default = "default_true")]
    pub check_updates: bool,
    /// Ask Anthropic's download server whether a newer Claude Code exists.
    #[serde(default = "default_true")]
    pub check_claude_updates: bool,
    /// Interface language code; `None` follows the system.
    pub language: Option<String>,
    /// Keys are written readable instead of DPAPI-encrypted.
    pub keys_plaintext: bool,
    pub api_key: Option<StoredKey>,
    pub admin_key: Option<StoredKey>,
    /// FreeLLM unified key (stored in keyring via Slot::FreeLlmKey).
    pub freellm_key: Option<StoredKey>,
    /// FreeLLM base URL; `None` uses the default.
    pub freellm_url: Option<String>,
    /// FreeLLM may open vaults that contain customer data. Default false.
    pub freellm_allow_customer_vaults: bool,
    /// Vault paths (`vaults::vault_key`) that do NOT contain customer data. Inverted so "unknown" =
    /// customer.
    pub vaults_without_customer_data: Vec<String>,
    /// The vault path (`vaults::vault_key`) last started (any mode), used for the default pick.
    pub last_started_vault: Option<String>,
    /// The subscription plan last recognised ("Pro", "Max", "Team"), named while Obsidian is closed.
    pub last_plan: Option<String>,
    /// Ask Anthropic for the Max limits with the Claude login token (`limits_api`) in every mode.
    /// Default false: then it runs only while "Max" is recognised.
    pub limits_api_enabled: bool,
    /// The request was switched off by hand: recognising "Max" then does not start it either.
    pub limits_api_off: bool,
    /// `limits::window_key` of the week window whose 90 % banner was closed.
    pub limits_banner_dismissed: Option<i64>,
}

fn default_true() -> bool {
    true
}

/// What the user wants for the Max limits request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitsChoice {
    /// The default: it runs while "Max" is recognised.
    Auto,
    Always,
    Off,
}

impl Settings {
    /// Off wins over on.
    pub fn limits_choice(&self) -> LimitsChoice {
        match (self.limits_api_off, self.limits_api_enabled) {
            (true, _) => LimitsChoice::Off,
            (false, true) => LimitsChoice::Always,
            (false, false) => LimitsChoice::Auto,
        }
    }
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            baseline: None,
            topups: Vec::new(),
            monthly_budget_nano: None,
            low_balance_nano: None,
            obsidian_path: None,
            logs_root: None,
            check_updates: true,
            check_claude_updates: true,
            language: None,
            keys_plaintext: false,
            api_key: None,
            admin_key: None,
            freellm_key: None,
            freellm_url: None,
            freellm_allow_customer_vaults: false,
            vaults_without_customer_data: Vec::new(),
            last_started_vault: None,
            last_plan: None,
            limits_api_enabled: false,
            limits_api_off: false,
            limits_banner_dismissed: None,
        }
    }
}

impl Settings {
    /// Whether the vault at `path` is treated as containing customer data. The list names
    /// vaults *without* customer data, so an unknown path counts as a customer vault.
    pub fn vault_is_customer(&self, path: &str) -> bool {
        !self.vaults_without_customer_data.iter().any(|p| crate::vaults::same_path(p, path))
    }

    /// Marks the vault at `path` as containing customer data (or not), keeping each path in the
    /// list at most once.
    pub fn set_vault_customer(&mut self, path: &str, customer: bool) {
        let listed = self.vaults_without_customer_data.iter().any(|p| crate::vaults::same_path(p, path));
        if customer {
            if listed {
                self.vaults_without_customer_data.retain(|p| !crate::vaults::same_path(p, path));
            }
        } else if !listed {
            self.vaults_without_customer_data.push(path.to_string());
        }
    }
}

/// `settings.json` in the data folder (`crate::data_dir::data_dir`). Errors when there is no data
/// folder at all (no app folder and no `LOCALAPPDATA`): there is deliberately no fallback to a
/// relative or temporary path.
pub fn default_path() -> io::Result<PathBuf> {
    crate::data_dir::data_dir()
        .map(|d| d.join("settings.json"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no data folder"))
}

/// Loads the settings. A missing file is normal (defaults, no error). An unreadable or broken
/// file yields defaults plus a fixed user-facing message; the file itself is never touched,
/// so the user can repair it.
pub fn load(path: &Path) -> (Settings, Option<String>) {
    // A read that lands inside the rename of a save fails for a moment; retry instead of reporting a broken file.
    let bytes = match crate::io_retry::retry_transient(|| std::fs::read(path)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return (Settings::default(), None),
        Err(_) => {
            return (
                Settings::default(),
                Some(tr("settings.read_failed")),
            );
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(s) => (s, None),
        Err(e) => (
            Settings::default(),
            Some(tr_args(
                "settings.invalid",
                &[("line", &e.line().to_string()), ("column", &e.column().to_string())],
            )),
        ),
    }
}

/// Writes the settings atomically: temporary file next to the target, then rename.
pub fn save(path: &Path, settings: &Settings) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let bytes = serde_json::to_vec_pretty(settings).map_err(io::Error::other)?;
        let mut file = crate::io_retry::retry_transient(|| std::fs::File::create(&tmp))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        crate::io_retry::retry_transient(|| std::fs::rename(&tmp, path))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utc(s: &str) -> DateTime<Utc> {
        s.parse().unwrap()
    }

    #[test]
    fn last_plan_survives_save_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        save(&path, &Settings { last_plan: Some("Pro".to_string()), ..Settings::default() }).unwrap();
        assert_eq!(load(&path).0.last_plan.as_deref(), Some("Pro"));
    }

    #[test]
    fn missing_file_gives_defaults_without_error() {
        let dir = tempfile::tempdir().unwrap();
        let (s, err) = load(&dir.path().join("settings.json"));
        assert_eq!(s, Settings::default());
        assert!(err.is_none());
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("settings.json");
        let s = Settings {
            baseline: Some(Baseline { amount_nano: 50_000_000_000, at: utc("2026-11-01T08:30:00Z") }),
            topups: vec![TopUp { amount_nano: 10_000_000_000, at: utc("2026-11-03T12:00:00Z") }],
            monthly_budget_nano: Some(20_000_000_000),
            low_balance_nano: None,
            obsidian_path: None,
            logs_root: None,
            check_updates: false,
            check_claude_updates: false,
            language: Some("de".to_string()),
            keys_plaintext: true,
            api_key: Some(StoredKey { form: KeyForm::Plain, value: "x".to_string() }),
            admin_key: None,
            freellm_key: None,
            freellm_url: None,
            freellm_allow_customer_vaults: false,
            vaults_without_customer_data: Vec::new(),
            last_started_vault: None,
            last_plan: Some("Team".to_string()),
            limits_api_enabled: true,
            limits_api_off: true,
            limits_banner_dismissed: Some(497_223),
        };
        save(&path, &s).unwrap();
        assert_eq!(load(&path), (s, None));
        assert!(!dir.path().join("sub").join("settings.json.tmp").exists());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("2026-11-01T08:30:00Z"), "RFC 3339 expected: {text}");
    }

    #[test]
    fn old_settings_file_defaults_to_checking() {
        // A file written before the setting existed, and an empty object, both mean "check".
        let old: Settings = serde_json::from_str(r#"{"monthly_budget_nano": 5}"#).unwrap();
        assert!(old.check_updates);
        let empty: Settings = serde_json::from_str("{}").unwrap();
        assert!(empty.check_updates && Settings::default().check_updates);
        let off: Settings = serde_json::from_str(r#"{"check_updates": false}"#).unwrap();
        assert!(!off.check_updates);
    }

    #[test]
    fn old_settings_without_new_fields_load_with_defaults() {
        // The 1.1.1 file shape: keys and paths exist, but none of the FreeLLM/vault fields yet.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"baseline": null, "topups": [], "monthly_budget_nano": 7, "low_balance_nano": null,
                "obsidian_path": null, "logs_root": null, "check_updates": true, "language": "de",
                "keys_plaintext": false, "api_key": null, "admin_key": null}"#,
        )
        .unwrap();
        let (s, err) = load(&path);
        assert!(err.is_none());
        assert!(s.freellm_key.is_none());
        assert_eq!(s.freellm_url, None);
        assert!(!s.freellm_allow_customer_vaults);
        assert!(s.vaults_without_customer_data.is_empty());
        assert_eq!(s.last_started_vault, None);
    }

    #[test]
    fn limits_settings_default_to_off() {
        assert!(!Settings::default().limits_api_enabled, "asking in every mode is opt-in");
        let old: Settings = serde_json::from_str(r#"{"monthly_budget_nano": 5}"#).unwrap();
        assert!(!old.limits_api_enabled);
        assert!(!old.limits_api_off, "nobody switched it off yet");
        assert_eq!(old.limits_banner_dismissed, None);
    }

    #[test]
    fn debug_output_never_contains_freellm_key() {
        let s = Settings {
            freellm_key: Some(StoredKey { form: KeyForm::Plain, value: "freellm-test-SECRET-1234".to_string() }),
            ..Settings::default()
        };
        let shown = format!("{s:?} {:#?}", s.freellm_key);
        assert!(!shown.contains("SECRET"), "leaked: {shown}");
        assert!(shown.contains("<redacted>"));
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""form":"plain""#));
    }

    #[test]
    fn new_vault_counts_as_customer_vault() {
        let p = r"C:\Obsidian\SomeVault";
        let mut s = Settings::default();
        assert!(s.vault_is_customer(p), "unknown path must count as customer");

        s.set_vault_customer(p, false);
        assert!(!s.vault_is_customer(p));
        assert_eq!(s.vaults_without_customer_data.len(), 1);

        s.set_vault_customer(p, true);
        assert!(s.vault_is_customer(p));
        assert!(s.vaults_without_customer_data.is_empty());

        // Marking twice does not duplicate the entry, and path comparison goes through
        // `vaults::same_path` (case-insensitive, `/` = `\`, trailing separators ignored).
        s.set_vault_customer(p, false);
        s.set_vault_customer(r"c:\obsidian\somevault\", false);
        assert_eq!(s.vaults_without_customer_data.len(), 1);
        assert!(!s.vault_is_customer(r"C:/Obsidian/SomeVault/"));
    }

    #[test]
    fn old_config_loads_with_defaults() {
        // The v1.0.1 file shape: no language, no keys.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"baseline": null, "topups": [], "monthly_budget_nano": 7, "low_balance_nano": null,
                "obsidian_path": null, "logs_root": null, "check_updates": true}"#,
        )
        .unwrap();
        let (s, err) = load(&path);
        assert!(err.is_none());
        assert!(!s.keys_plaintext && s.api_key.is_none() && s.admin_key.is_none() && s.language.is_none());
        assert_eq!(s.monthly_budget_nano, Some(7));
    }

    #[test]
    fn debug_never_shows_a_key() {
        let s = Settings {
            api_key: Some(StoredKey { form: KeyForm::Plain, value: "sk-ant-test-SECRET".to_string() }),
            admin_key: Some(StoredKey { form: KeyForm::Dpapi, value: "sk-ant-test-SECRET".to_string() }),
            ..Settings::default()
        };
        let shown = format!("{s:?} {:#?}", s.api_key);
        assert!(!shown.contains("SECRET"), "leaked: {shown}");
        assert!(shown.contains("<redacted>"));
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains(r#""form":"plain""#) && json.contains(r#""form":"dpapi""#));
    }

    #[test]
    fn partial_file_fills_missing_fields_with_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"monthly_budget_nano": 5}"#).unwrap();
        let (s, err) = load(&path);
        assert!(err.is_none());
        assert_eq!(s.monthly_budget_nano, Some(5));
        assert!(s.baseline.is_none() && s.topups.is_empty());
    }

    #[test]
    fn broken_settings_file_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let broken = r#"{"baseline": {"amount_nano": "oops", SECRET-ish"#;
        std::fs::write(&path, broken).unwrap();

        let (s, err) = load(&path);
        assert_eq!(s, Settings::default());
        let msg = err.expect("a broken file must be reported");
        assert!(!msg.contains("SECRET"), "message must not echo file content");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
    }

    #[test]
    fn old_settings_file_without_paths_still_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"topups": [], "monthly_budget_nano": 7}"#).unwrap();
        let (s, err) = load(&path);
        assert!(err.is_none());
        assert_eq!(s.monthly_budget_nano, Some(7));
        assert!(s.obsidian_path.is_none() && s.logs_root.is_none());

        let with = Settings { obsidian_path: Some(PathBuf::from(r"D:\O\Obsidian.exe")), logs_root: Some(PathBuf::from(r"E:\logs")), ..Settings::default() };
        save(&path, &with).unwrap();
        assert_eq!(load(&path), (with, None));
    }

    #[test]
    fn default_path_is_settings_json_in_the_data_folder() {
        // Unit tests get a throwaway data folder (see `data_dir::data_dir`), never a real one.
        let p = default_path().unwrap();
        assert!(p.is_absolute() && p.ends_with("config/settings.json"), "{p:?}");
        assert_eq!(p.parent().map(|d| d.to_path_buf()), crate::data_dir::data_dir());
    }

    #[cfg(windows)]
    #[test]
    fn a_read_during_a_brief_exclusive_lock_still_succeeds() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        save(&path, &Settings { monthly_budget_nano: Some(9), ..Settings::default() }).unwrap();
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let held = path.clone();
        let holder = std::thread::spawn(move || {
            let file = std::fs::OpenOptions::new().read(true).share_mode(0).open(&held).unwrap();
            locked_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(120));
            drop(file);
        });
        locked_rx.recv().unwrap();
        let (s, err) = load(&path);
        holder.join().unwrap();
        assert!(err.is_none(), "{err:?}");
        assert_eq!(s.monthly_budget_nano, Some(9));
    }
}
