//! Reads `obsidian.json`, builds the vault list, handles the customer-data gate,
//! and produces the `obsidian://open?path=…` URI for a chosen vault.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// A vault entry as stored in `obsidian.json`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ObsidianVaultRaw {
    path: String,
    ts: Option<u64>,
    open: Option<bool>,
}

/// The parsed `obsidian.json` structure.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct ObsidianJson {
    vaults: Option<std::collections::HashMap<String, ObsidianVaultRaw>>,
    cli: Option<serde_json::Value>,
}

/// A vault ready for display and launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Vault {
    pub id: String,
    pub path: PathBuf,
    pub last_opened: Option<DateTime<Utc>>,
    pub is_customer: bool,
    /// Whether Obsidian currently has this vault open (from `obsidian.json`'s own `open` flag).
    pub open: bool,
}

/// Settings additions for 1.2.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct VaultSettings {
    /// FreeLLM may open vaults that contain customer data. Default false.
    pub freellm_allow_customer_vaults: bool,
    /// Vault ids that do NOT contain customer data. Inverted so "unknown" = customer.
    pub vaults_without_customer_data: Vec<String>,
    /// The vault id last started (any mode), used for default ordering.
    pub last_started_vault: Option<String>,
}

/// Classification result for the launch gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchGate {
    /// FreeLLM may launch this vault.
    Allow,
    /// FreeLLM would launch a customer vault and the setting is off.
    BlockCustomer,
}

/// Reads and parses `obsidian.json` from the given path.
/// Returns `Ok(Vec<Vault>)` sorted by last-opened desc, then path.
/// Missing/empty/malformed file -> empty list (no panic).
/// Unknown vault ids are treated as customer vaults (inverted list).
pub fn read_vaults(
    obsidian_json_path: &Path,
    settings: &VaultSettings,
) -> Vec<Vault> {
    let content = match fs::read_to_string(obsidian_json_path) {
        Ok(c) => c,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(_) => return Vec::new(),
    };

    let raw: ObsidianJson = match serde_json::from_str(&content) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };

    let Some(vaults_map) = raw.vaults else {
        return Vec::new();
    };

    let mut vaults: Vec<Vault> = vaults_map
        .into_iter()
        .filter_map(|(id, v)| {
            let path = PathBuf::from(v.path.trim());
            if path.as_os_str().is_empty() {
                return None;
            }
            let last_opened = v.ts.and_then(|ms| {
                DateTime::from_timestamp_millis(ms as i64)
            });
            let is_customer = !settings.vaults_without_customer_data.contains(&id);
            let open = v.open.unwrap_or(false);
            Some(Vault {
                id,
                path,
                last_opened,
                is_customer,
                open,
            })
        })
        .collect();

    // Sort: last-opened desc (None last), then path for stability
    vaults.sort_by(|a, b| {
        match (a.last_opened, b.last_opened) {
            (Some(ta), Some(tb)) => tb.cmp(&ta),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.path.cmp(&b.path),
        }
    });

    vaults
}

/// The default vault for launch: last-started if still present, else first in sorted order.
pub fn default_vault<'a>(vaults: &'a [Vault], last_started: Option<&str>) -> Option<&'a Vault> {
    if let Some(id) = last_started
        && let Some(v) = vaults.iter().find(|v| v.id == id) {
            return Some(v);
        }
    vaults.first()
}

/// Checks the customer-data gate for a FreeLLM launch.
pub fn check_launch_gate(vault: &Vault, settings: &VaultSettings) -> LaunchGate {
    if vault.is_customer && !settings.freellm_allow_customer_vaults {
        LaunchGate::BlockCustomer
    } else {
        LaunchGate::Allow
    }
}

/// Whether a customer vault is currently open in Obsidian. An always-on safety reminder for the
/// locked-vault banner while a FreeLLM session is active: deliberately simple, and deliberately NOT
/// gated by `freellm_allow_customer_vaults` — that switch only affects whether FreeLLM may launch a
/// customer vault in the first place (`check_launch_gate`), not whether the user is reminded that one
/// is open right now.
pub fn locked_vault_open(vaults: &[Vault]) -> bool {
    vaults.iter().any(|v| v.open && v.is_customer)
}

/// Path to Obsidian's own vault list (`obsidian.json`). In a debug build, `CERBERUS_USAGE_OBSIDIAN_JSON`
/// overrides it (so controller checks on a temp copy never read the real vault list); release builds
/// always use the real `%APPDATA%\obsidian\obsidian.json` (roaming `APPDATA`, not this app's own
/// `LOCALAPPDATA`-based settings folder). `None` when `APPDATA` is not set.
pub fn obsidian_json_path() -> Option<PathBuf> {
    if cfg!(debug_assertions)
        && let Some(path) = std::env::var_os("CERBERUS_USAGE_OBSIDIAN_JSON")
        && !path.is_empty()
    {
        return Some(PathBuf::from(path));
    }
    std::env::var_os("APPDATA")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .map(|base| base.join("obsidian").join("obsidian.json"))
}

/// Builds the `obsidian://open?path=…` URI.
/// The path is URL-encoded once. No shell, no extra args.
pub fn build_obsidian_uri(vault_path: &Path) -> String {
    // Convert to string with forward slashes for consistent encoding on Windows
    let path_str = vault_path.to_string_lossy().replace('\\', "/");
    let encoded = urlencoding::encode(&path_str);
    format!("obsidian://open?path={}", encoded)
}

/// Compares two path strings for equality without touching the filesystem.
/// Case-insensitive, `/` and `\` are treated as equivalent, and trailing
/// separators are ignored. Pure string comparison: no `std::fs`, no
/// `Path::canonicalize`, because the paths may come from `obsidian.json`
/// and may not exist on disk yet.
pub fn same_path(a: &str, b: &str) -> bool {
    fn normalize(s: &str) -> String {
        let unified = s.replace('/', "\\");
        let trimmed = unified.trim_end_matches('\\');
        trimmed.to_lowercase()
    }
    normalize(a) == normalize(b)
}

/// Checks if a vault path looks like a root folder (not a file inside it).
/// Heuristic: no extension, or directory exists.
pub fn is_vault_root(path: &Path) -> bool {
    if path.extension().is_some() {
        return false;
    }
    // We don't hit the filesystem here; the launcher does a preflight.
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;
    use tempfile::tempdir;

    fn write_json(dir: &Path, content: &str) -> PathBuf {
        let path = dir.join("obsidian.json");
        let mut f = File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        path
    }

    #[test]
    fn missing_file_returns_empty() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("obsidian.json");
        let settings = VaultSettings::default();
        let v = read_vaults(&path, &settings);
        assert!(v.is_empty());
    }

    #[test]
    fn empty_vaults_object_returns_empty() {
        let dir = tempdir().unwrap();
        let path = write_json(dir.path(), r#"{"vaults":{}}"#);
        let settings = VaultSettings::default();
        let v = read_vaults(&path, &settings);
        assert!(v.is_empty());
    }

    #[test]
    fn malformed_json_returns_empty() {
        let dir = tempdir().unwrap();
        let path = write_json(dir.path(), "{ not json }");
        let settings = VaultSettings::default();
        let v = read_vaults(&path, &settings);
        assert!(v.is_empty());
    }

    #[test]
    fn reads_and_sorts_by_last_opened() {
        let dir = tempdir().unwrap();
        let json = r#"{
            "vaults": {
                "id1": {"path": "C:\\A", "ts": 1000, "open": false},
                "id2": {"path": "C:\\B", "ts": 2000, "open": true},
                "id3": {"path": "C:\\C", "ts": 1500, "open": false}
            }
        }"#;
        let path = write_json(dir.path(), json);
        let settings = VaultSettings::default();
        let v = read_vaults(&path, &settings);
        assert_eq!(v.len(), 3);
        assert_eq!(v[0].id, "id2"); // ts=2000
        assert_eq!(v[1].id, "id3"); // ts=1500
        assert_eq!(v[2].id, "id1"); // ts=1000
        assert!(v[0].open); // id2: "open": true
        assert!(!v[1].open); // id3: "open": false
        assert!(!v[2].open); // id1: "open": false
    }

    #[test]
    fn missing_open_flag_defaults_to_false() {
        let dir = tempdir().unwrap();
        let json = r#"{"vaults": {"id1": {"path": "C:\\A", "ts": 1000}}}"#;
        let path = write_json(dir.path(), json);
        let settings = VaultSettings::default();
        let v = read_vaults(&path, &settings);
        assert!(!v[0].open);
    }

    #[test]
    fn unknown_vault_id_is_customer() {
        let dir = tempdir().unwrap();
        let json = r#"{"vaults": {"id1": {"path": "C:\\A", "ts": 1000}}}"#;
        let path = write_json(dir.path(), json);
        let settings = VaultSettings {
            vaults_without_customer_data: vec!["id2".to_string()], // id1 NOT in list
            ..Default::default()
        };
        let v = read_vaults(&path, &settings);
        assert_eq!(v.len(), 1);
        assert!(v[0].is_customer); // inverted list: id1 not in list -> customer
    }

    #[test]
    fn vault_in_allowlist_is_not_customer() {
        let dir = tempdir().unwrap();
        let json = r#"{"vaults": {"id1": {"path": "C:\\A", "ts": 1000}}}"#;
        let path = write_json(dir.path(), json);
        let settings = VaultSettings {
            vaults_without_customer_data: vec!["id1".to_string()],
            ..Default::default()
        };
        let v = read_vaults(&path, &settings);
        assert!(!v[0].is_customer);
    }

    #[test]
    fn default_vault_prefers_last_started() {
        let v = vec![
            Vault { id: "a".into(), path: "C:\\A".into(), last_opened: None, is_customer: false, open: false },
            Vault { id: "b".into(), path: "C:\\B".into(), last_opened: None, is_customer: false, open: false },
        ];
        assert_eq!(default_vault(&v, Some("b")), Some(&v[1]));
        assert_eq!(default_vault(&v, Some("c")), Some(&v[0])); // unknown -> first
        assert_eq!(default_vault(&v, None), Some(&v[0]));
    }

    #[test]
    fn launch_gate_allows_non_customer() {
        let v = Vault { id: "x".into(), path: "C:\\X".into(), last_opened: None, is_customer: false, open: false };
        let s = VaultSettings::default();
        assert_eq!(check_launch_gate(&v, &s), LaunchGate::Allow);
    }

    #[test]
    fn launch_gate_blocks_customer_when_off() {
        let v = Vault { id: "x".into(), path: "C:\\X".into(), last_opened: None, is_customer: true, open: false };
        let s = VaultSettings { freellm_allow_customer_vaults: false, ..Default::default() };
        assert_eq!(check_launch_gate(&v, &s), LaunchGate::BlockCustomer);
    }

    #[test]
    fn launch_gate_allows_customer_when_on() {
        let v = Vault { id: "x".into(), path: "C:\\X".into(), last_opened: None, is_customer: true, open: false };
        let s = VaultSettings { freellm_allow_customer_vaults: true, ..Default::default() };
        assert_eq!(check_launch_gate(&v, &s), LaunchGate::Allow);
    }

    #[test]
    fn locked_vault_open_true_only_for_an_open_customer_vault() {
        let open_customer = Vault { id: "a".into(), path: "C:\\A".into(), last_opened: None, is_customer: true, open: true };
        let open_non_customer = Vault { id: "b".into(), path: "C:\\B".into(), last_opened: None, is_customer: false, open: true };
        let closed_customer = Vault { id: "c".into(), path: "C:\\C".into(), last_opened: None, is_customer: true, open: false };

        assert!(locked_vault_open(&[open_customer.clone()]));
        assert!(!locked_vault_open(&[open_non_customer]));
        assert!(!locked_vault_open(&[closed_customer]));
        assert!(!locked_vault_open(&[]));
    }

    #[test]
    fn locked_vault_open_ignores_the_allow_customer_vaults_switch() {
        // Deliberate: this is a safety reminder banner, not the launch gate. It fires regardless
        // of whether the user already flipped `freellm_allow_customer_vaults` on. The function
        // itself takes no settings at all, so there is nothing to flip here -- this test documents
        // that fact against the brief's explicit requirement.
        let open_customer = Vault { id: "a".into(), path: "C:\\A".into(), last_opened: None, is_customer: true, open: true };
        assert!(locked_vault_open(&[open_customer]));
    }

    #[test]
    fn build_obsidian_uri_encodes_path() {
        let uri = build_obsidian_uri(Path::new(r"C:\Obsidian\Cerberus-Labs"));
        assert!(uri.starts_with("obsidian://open?path="));
        assert!(uri.contains("%3A")); // :
        assert!(uri.contains("%5C") || uri.contains("%2F")); // backslash or forward slash
    }

    #[test]
    fn build_obsidian_uri_handles_spaces_and_special() {
        let uri = build_obsidian_uri(Path::new(r"C:\My Vaults\Test & Vault#1"));
        assert!(uri.contains("%20")); // space
        assert!(uri.contains("%26")); // &
        assert!(uri.contains("%23")); // #
    }

    #[test]
    fn identical_paths_are_the_same() {
        assert!(same_path(r"C:\Vaults\Alpha", r"C:\Vaults\Alpha"));
    }

    #[test]
    fn differing_case_is_still_the_same_path() {
        assert!(same_path(r"C:\Vaults\Alpha", r"c:\vaults\alpha"));
    }

    #[test]
    fn forward_and_backward_slashes_are_equivalent() {
        assert!(same_path("C:/Vaults/Alpha", r"C:\Vaults\Alpha"));
    }

    #[test]
    fn trailing_separator_is_ignored_in_either_direction() {
        assert!(same_path(r"C:\Vaults\Alpha\", r"C:\Vaults\Alpha"));
        assert!(same_path(r"C:\Vaults\Alpha", r"C:\Vaults\Alpha\"));
    }

    #[test]
    fn genuinely_different_paths_are_not_the_same() {
        assert!(!same_path(r"C:\Vaults\Alpha", r"C:\Vaults\Beta"));
    }

    #[test]
    fn case_and_trailing_separator_differences_combine() {
        assert!(same_path(r"C:\Vaults\Alpha\", "c:/vaults/alpha"));
    }
}