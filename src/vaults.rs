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
    /// Vault paths (see [`vault_key`]) that do NOT contain customer data. Inverted so "unknown" =
    /// customer. Compared with [`same_path`].
    pub vaults_without_customer_data: Vec<String>,
    /// The vault path (see [`vault_key`]) last started (any mode), used for the default pick.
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

/// The one key that identifies a vault everywhere in this app: its path as text. Used for the
/// picker selection, `last_started_vault`, `vaults_without_customer_data` and the launch itself
/// (`obsidian://open?path=…`). The `obsidian.json` id is never used as a key.
pub fn vault_key(v: &Vault) -> String {
    v.path.to_string_lossy().into_owned()
}

/// Reads and parses `obsidian.json` from the given path.
/// Returns `Ok(Vec<Vault>)` sorted by last-opened desc, then path.
/// Missing/empty/malformed file -> empty list (no panic).
/// A vault whose path is not in `vaults_without_customer_data` is a customer vault (inverted list).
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
            // Keyed by path, with the same rule as `Settings::vault_is_customer`, so the two can
            // never disagree about the same vault.
            let key = path.to_string_lossy();
            let is_customer = !settings.vaults_without_customer_data.iter().any(|p| same_path(p, &key));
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

/// The default vault for launch: last-started (a vault path, compared with [`same_path`]) if still
/// present, else first in sorted order.
pub fn default_vault<'a>(vaults: &'a [Vault], last_started: Option<&str>) -> Option<&'a Vault> {
    if let Some(last) = last_started
        && let Some(v) = vaults.iter().find(|v| same_path(&v.path.to_string_lossy(), last))
    {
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

/// Whether a *locked* vault is currently open in Obsidian: a customer vault while the
/// `freellm_allow_customer_vaults` switch is off (spec: "Ist ein gesperrter Vault geöffnet
/// (Schalter aus)"). With the switch on no vault is locked for FreeLLM, so this is always `false`.
/// Drives the locked-vault banner while a FreeLLM window is open.
pub fn locked_vault_open(vaults: &[Vault], allow_customer_vaults: bool) -> bool {
    !allow_customer_vaults && vaults.iter().any(|v| v.open && v.is_customer)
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

/// Opens Obsidian's own vault manager, where a folder can be opened or a new vault created.
pub const CHOOSE_VAULT: &str = "obsidian://choose-vault";

/// The single argument Obsidian is started with: an `obsidian://` address as it is, a vault folder
/// as an `open` address.
pub fn launch_arg(target: &str) -> String {
    if target.starts_with("obsidian://") {
        target.to_string()
    } else {
        build_obsidian_uri(Path::new(target))
    }
}

/// Builds the `obsidian://open?path=…` URI.
/// The path is URL-encoded once. No shell, no extra args.
pub fn build_obsidian_uri(vault_path: &Path) -> String {
    // Convert to string with forward slashes for consistent encoding on Windows
    let path_str = vault_path.to_string_lossy().replace('\\', "/");
    format!("obsidian://open?path={}", percent_encode(&path_str))
}

/// RFC 3986 percent-encoding: every byte of the UTF-8 form outside the unreserved set
/// `A-Z a-z 0-9 - . _ ~` becomes `%XX` (uppercase hex). Hand-written on purpose (no URL crate).
fn percent_encode(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len() * 3);
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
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
    fn unknown_vault_path_is_customer() {
        let dir = tempdir().unwrap();
        let json = r#"{"vaults": {"id1": {"path": "C:\\A", "ts": 1000}}}"#;
        let path = write_json(dir.path(), json);
        let settings = VaultSettings {
            // Only another vault's path is listed; the id of this one must not count either.
            vaults_without_customer_data: vec![r"C:\B".to_string(), "id1".to_string()],
            ..Default::default()
        };
        let v = read_vaults(&path, &settings);
        assert_eq!(v.len(), 1);
        assert!(v[0].is_customer); // inverted list: C:\A not in list -> customer
    }

    #[test]
    fn vault_path_in_allowlist_is_not_customer() {
        let dir = tempdir().unwrap();
        let json = r#"{"vaults": {"id1": {"path": "C:\\A", "ts": 1000}}}"#;
        let path = write_json(dir.path(), json);
        let settings = VaultSettings {
            // Same normalization as `Settings::vault_is_customer`: case, `/` vs `\`, trailing separator.
            vaults_without_customer_data: vec!["c:/a/".to_string()],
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
        // `last_started` is a vault path (see `vault_key`), compared like every other vault path.
        assert_eq!(default_vault(&v, Some(r"C:\B")), Some(&v[1]));
        assert_eq!(default_vault(&v, Some("c:/b/")), Some(&v[1]));
        assert_eq!(default_vault(&v, Some("b")), Some(&v[0]), "an id is not a path -> first");
        assert_eq!(default_vault(&v, Some(r"C:\C")), Some(&v[0])); // unknown -> first
        assert_eq!(default_vault(&v, None), Some(&v[0]));
    }

    #[test]
    fn vault_key_is_the_path() {
        let v = Vault { id: "a1b2c3d4e5f6a7b8".into(), path: r"C:\Vaults\Mine".into(), last_opened: None, is_customer: true, open: false };
        assert_eq!(vault_key(&v), r"C:\Vaults\Mine");
    }

    #[test]
    fn read_vaults_customer_flag_agrees_with_settings_after_a_toggle() {
        // The two classification paths (`Vault.is_customer` from `read_vaults`, and
        // `Settings::vault_is_customer` used by the launch gate and the drawer) must never disagree.
        let dir = tempdir().unwrap();
        let json = r#"{"vaults": {
            "a1b2c3d4e5f6a7b8": {"path": "C:\\Vaults\\Alpha", "ts": 2},
            "0011223344556677": {"path": "C:\\Vaults\\Beta", "ts": 1}
        }}"#;
        let file = write_json(dir.path(), json);
        let to_vault_settings = |s: &crate::settings::Settings| VaultSettings {
            freellm_allow_customer_vaults: s.freellm_allow_customer_vaults,
            vaults_without_customer_data: s.vaults_without_customer_data.clone(),
            last_started_vault: s.last_started_vault.clone(),
        };
        let mut settings = crate::settings::Settings::default();
        let agree = |settings: &crate::settings::Settings| {
            let list = read_vaults(&file, &to_vault_settings(settings));
            assert_eq!(list.len(), 2);
            for v in &list {
                assert_eq!(v.is_customer, settings.vault_is_customer(&vault_key(v)), "{:?}", v.path);
            }
            list
        };
        assert!(agree(&settings).iter().all(|v| v.is_customer), "unknown = customer");

        // Toggle with the exact key the drawer uses (`vault_key`).
        let alpha = agree(&settings).into_iter().find(|v| v.path.ends_with("Alpha")).unwrap();
        settings.set_vault_customer(&vault_key(&alpha), false);
        let list = agree(&settings);
        assert!(!list.iter().find(|v| v.path.ends_with("Alpha")).unwrap().is_customer);
        assert!(list.iter().find(|v| v.path.ends_with("Beta")).unwrap().is_customer);

        settings.set_vault_customer(&vault_key(&alpha), true);
        assert!(agree(&settings).iter().all(|v| v.is_customer));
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

        assert!(locked_vault_open(std::slice::from_ref(&open_customer), false));
        assert!(!locked_vault_open(&[open_non_customer], false));
        assert!(!locked_vault_open(&[closed_customer], false));
        assert!(!locked_vault_open(&[], false));
    }

    #[test]
    fn locked_vault_open_respects_the_allow_customer_vaults_switch() {
        // Spec: "Ist ein gesperrter Vault geöffnet (Schalter aus)". With the switch on, a customer
        // vault is not locked for FreeLLM, so there is nothing to warn about.
        let open_customer = Vault { id: "a".into(), path: "C:\\A".into(), last_opened: None, is_customer: true, open: true };
        assert!(locked_vault_open(std::slice::from_ref(&open_customer), false), "switch off -> banner");
        assert!(!locked_vault_open(&[open_customer], true), "switch on -> no banner");
    }

    #[test]
    fn launch_arg_passes_an_obsidian_address_through() {
        assert_eq!(launch_arg(CHOOSE_VAULT), "obsidian://choose-vault");
    }

    #[test]
    fn launch_arg_turns_a_path_into_an_open_address() {
        let path = r"C:\Vaults\Shop";
        assert_eq!(launch_arg(path), build_obsidian_uri(Path::new(path)));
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
    fn percent_encode_keeps_only_the_unreserved_set() {
        assert_eq!(percent_encode("AZaz09-._~"), "AZaz09-._~");
        assert_eq!(percent_encode("C:/My Vaults/Test & Vault#1"), "C%3A%2FMy%20Vaults%2FTest%20%26%20Vault%231");
        assert_eq!(percent_encode("%+?=\\"), "%25%2B%3F%3D%5C");
        // Non-ASCII: each UTF-8 byte, uppercase hex.
        assert_eq!(percent_encode("Kundenä€"), "Kunden%C3%A4%E2%82%AC");
        assert_eq!(
            build_obsidian_uri(Path::new(r"C:\Obsidian\Cerberus-Labs")),
            "obsidian://open?path=C%3A%2FObsidian%2FCerberus-Labs"
        );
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