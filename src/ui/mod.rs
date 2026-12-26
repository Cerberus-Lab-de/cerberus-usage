//! The single egui window: mode display, launcher buttons, usage cards and tables, key settings.

mod banners;
mod chart;
mod claude_row;
mod cockpit;
pub(crate) mod details;
mod limit_bars;
mod drawer;
mod freellm_dialog;
mod vault_dialog;
mod vault_table;
pub mod theme;
mod updates;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering, AtomicU32};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use eframe::egui::{self, RichText};

use std::sync::Mutex;
use crate::applog::AppLog;
use crate::claude_code::{Checker, ClaudeEvent, ClaudeHandle, WindowsCli, spawn_claude};
use crate::settings::LimitsChoice;
use crate::analytics::{DEFAULT_API_INTERVAL, Http, UreqHttp};
use crate::update::UpdateHttp;
use crate::update_worker::spawn_update_checker;
use crate::cards::{BalanceCard, api_card, balance_card, update_settings};
use crate::format::{limits_tooltip, money, outcome_message, pause_text, unpriced_text};
use crate::i18n::{tr, tr_args};
use crate::limits::{BarKind, LimitsState};
use crate::limits_api::{LimitsEvent, PollTiming, spawn_poller};
use crate::statusline_setup::{ClaudePaths, claude_paths};
use crate::launcher::{
    LaunchOutcome, LaunchRequest, Mode, System, WindowsSystem, close_obsidian, is_customer_for_launch, launch,
    open_in_running,
    routing_env_names,
};
use crate::paths::{Env, real_env, resolve_logs_root};
use crate::paths_ui::PathsPanel;
use crate::pricing::{PriceTable, format_usd};
use crate::report::Bucket;
use crate::settings::Settings;
use crate::vaults::{Vault, VaultSettings, default_vault, obsidian_json_path, read_vaults, vault_key};
use crate::config_store::{ConfigStore, KeyStore, MigrationResult, migrate_keys};
use crate::secrets::{KeyringStore, SecretError, SecretStore, Slot, validate_key};
use crate::tray::{CloseAction, Tray, TooltipInput, WindowControl, icon_state, tooltip};
use crate::view::{
    DetailKind, EscTarget, esc_may_close, esc_target, fit_height, grow_cap, judge_resize, resumes_auto, Resize,
    mode_card_for, toggle_detail,
};
use banners::{BannerAction, BannerEvent, BannerInput, BannerItem, banner_items, banner_strip, week_banner};
use details::{DetailData, DetailView, animated_area, effective_tab};
use drawer::{Notes, Section};
use theme::palette::{BG, MUTED, PANEL};
use crate::worker::{DEFAULT_INTERVAL, Snapshot, WorkerConfig, spawn_worker};

/// How often the background thread asks whether Obsidian runs (each check spawns `tasklist`).
const MODE_POLL_INTERVAL: Duration = Duration::from_secs(5);
/// After a successful start, "not running" polls are ignored for this long (the process may not show up yet).
const START_GRACE: Duration = Duration::from_secs(15);
/// The "Obsidian was started in … mode" notice goes away on its own after this long.
const STARTED_NOTICE_TTL: Duration = Duration::from_secs(8);

pub use crate::view::ModeDisplay;
use crate::detect::{Detected, Plan};
use crate::detector::Scan;

/// What to show as the current mode. `started_by_app` is the mode of the last start by this app.
/// `free_window_open` is the shared tracker's answer to "is a FreeLLM window currently open" —
/// used only when this app did not start the running Obsidian itself (e.g. after an app restart
/// while Obsidian was already running in FreeLLM mode).
pub fn mode_display(started_by_app: Option<Mode>, running: bool, free_window_open: bool) -> ModeDisplay {
    if !running {
        return ModeDisplay::Closed;
    }
    match started_by_app {
        Some(Mode::Max) => ModeDisplay::Max,
        Some(Mode::ApiKey) => ModeDisplay::ApiKey,
        Some(Mode::FreeLlm) => ModeDisplay::FreeLlm,
        None if free_window_open => ModeDisplay::FreeLlm,
        None => ModeDisplay::Unknown,
    }
}

/// Lays what the detector found over `base` (the answer of [`mode_display`]). The detector only
/// ever moves the display towards more cost, except where nothing was known. The flag says that the
/// shown mode comes from the detector.
pub fn with_detection(base: ModeDisplay, detected: Option<Detected>) -> (ModeDisplay, bool) {
    let found = match detected {
        _ if base == ModeDisplay::Closed => return (base, false),
        None | Some(Detected::Unverified) => return (base, false),
        Some(Detected::Unknown) => return (ModeDisplay::Unknown, false),
        Some(Detected::Max) => ModeDisplay::Max,
        Some(Detected::FreeLlm) => ModeDisplay::FreeLlm,
        Some(Detected::ApiKey) => ModeDisplay::ApiKey,
    };
    let cost = |m: ModeDisplay| match m {
        ModeDisplay::ApiKey => 2,
        ModeDisplay::FreeLlm => 1,
        _ => 0,
    };
    if base == ModeDisplay::Unknown || cost(found) > cost(base) { (found, true) } else { (base, false) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoticeKind {
    Info,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub kind: NoticeKind,
    pub text: String,
}

/// Which confirm dialog is open: the existing "Obsidian is running, close it?" one, the FreeLLM
/// data-handling warning (shown once per run), "this vault has customer data, really start?"
/// (shown every time), or "FreeLLMAPI is not installed, open its website?".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfirmKind {
    Close,
    FreeLlmWarning,
    CustomerData,
    FreeLlmInstall,
}

/// A confirm dialog waiting for the user's answer, and what to relaunch once it is given.
/// `customer_confirmed`: whether the FreeLLM customer-data gate was already confirmed for this
/// launch attempt, carried forward so a `Close` dialog that follows does not lose it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingConfirm {
    pub mode: Mode,
    pub kind: ConfirmKind,
    pub customer_confirmed: bool,
}

/// Whether the FreeLLM data-handling warning still needs to be shown: once per app run, not once
/// per launch attempt.
fn needs_freellm_warning(warned: bool) -> bool {
    !warned
}

/// The secret-store slot that holds the credential for `mode`, if any (`Max` needs none).
fn key_slot_for(mode: Mode) -> Option<Slot> {
    match mode {
        Mode::Max => None,
        Mode::ApiKey => Some(Slot::ApiKey),
        Mode::FreeLlm => Some(Slot::FreeLlmKey),
    }
}

/// Everything the window shows. Typed key text lives in `key_input` until it is saved (or deleted).
/// `settings` is a copy of the settings file, so it also holds the stored keys as `StoredKey`: DPAPI
/// blobs by default, the readable key itself in plain-text mode. No code path displays those values.
pub struct AppState {
    pub snapshot: Option<Snapshot>,
    pub mode: ModeDisplay,
    started_by_app: Option<Mode>,
    /// Whether Obsidian runs. `None` until the process check has given its first real answer.
    running: Option<bool>,
    /// Whether the shared FreeLLM tracker currently has an open window, read once per frame.
    free_window_open: bool,
    /// The last answer of the detector and whether the processes differed.
    detected: Option<(Detected, bool)>,
    /// The shown mode comes from the detector, not from a start by this app.
    pub mode_detected: bool,
    pub mode_mixed: bool,
    /// Whether a customer vault is currently open while a FreeLLM window is active, read once per
    /// frame from the same shared state. Drives the locked-vault banner and tooltip line.
    locked_vault_open: bool,
    ignore_closed_until: Option<Instant>,
    /// A launch is in flight: mode and whether closing Obsidian was confirmed.
    pub launching: Option<(Mode, bool)>,
    /// Waiting for the user to confirm closing Obsidian, the FreeLLM data warning, or opening a
    /// customer vault, before starting (or relaunching) in this mode.
    pub confirm: Option<PendingConfirm>,
    /// Whether `confirmed_customer_data` was already true for the launch attempt currently in
    /// flight (or the one that just finished): read by `apply_outcome` so a `NeedsConfirmation`
    /// that follows an already-confirmed customer vault keeps that confirmation on the relaunch,
    /// instead of silently resetting it and looping back to the customer-data dialog.
    pending_customer_confirmed: bool,
    /// The FreeLLM data-handling warning has already been shown once this run (shown at most once
    /// per app run, not once per launch attempt).
    pub freellm_warned: bool,
    /// The vault list for the picker row, read once at startup (see `CerberusApp::new`); never
    /// refreshed live.
    pub vaults: Vec<Vault>,
    /// The path (`vaults::vault_key`, never the `obsidian.json` id) of the vault the user picked
    /// (or the default), passed to `launch` for FreeLlm (and any
    /// other mode, so the same vault reopens next time).
    pub selected_vault: Option<String>,
    pub notice: Option<Notice>,
    /// When the current notice removes itself (only the "started" notice does).
    notice_expires: Option<Instant>,
    /// Content of the masked key field; cleared after a successful save.
    pub key_input: String,
    /// Whether an API key is stored (`None`: store not readable).
    pub key_stored: Option<bool>,
    /// Content of the masked admin-key field; same rules as `key_input`.
    pub admin_key_input: String,
    pub admin_key_stored: Option<bool>,
    /// Content of the masked FreeLLM key field.
    pub freellm_key_input: String,
    pub freellm_key_stored: Option<bool>,
    /// The stored key is in the settings file but cannot be decrypted here (other PC or user).
    pub key_undecryptable: bool,
    pub admin_key_undecryptable: bool,
    pub freellm_key_undecryptable: bool,
    /// Last settings read from the file (for the cards and the lists in the settings panel).
    pub settings: Settings,
    pub settings_path: Option<PathBuf>,
    /// Text fields of the settings panel (amounts as typed).
    pub baseline_input: String,
    pub topup_input: String,
    pub budget_input: String,
    pub low_balance_input: String,
    /// The user typed in the limit field since it was last filled from the file. Only edited fields are
    /// saved, so a stale field can never overwrite the limit in the file.
    pub budget_edited: bool,
    pub low_balance_edited: bool,
    /// Same for the start value field (filled from the file, committed on Enter or blur).
    pub baseline_edited: bool,
    /// The background service has ended (its channel is closed): the numbers are no longer updated.
    pub worker_gone: bool,
    /// The note about an unreadable saved state is shown once.
    state_note_shown: bool,
    /// The settings problem of the last snapshot, to notice when the file breaks or is repaired.
    seen_settings_error: Option<String>,
    /// The last [`AppState::reload_settings`] read what is really there.
    pub settings_readable: bool,
    settings_file_seen: bool,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            snapshot: None,
            mode: ModeDisplay::Unknown,
            started_by_app: None,
            running: None,
            free_window_open: false,
            detected: None,
            mode_detected: false,
            mode_mixed: false,
            locked_vault_open: false,
            ignore_closed_until: None,
            launching: None,
            confirm: None,
            pending_customer_confirmed: false,
            freellm_warned: false,
            vaults: Vec::new(),
            selected_vault: None,
            notice: None,
            notice_expires: None,
            key_input: String::new(),
            key_stored: None,
            admin_key_input: String::new(),
            admin_key_stored: None,
            freellm_key_input: String::new(),
            freellm_key_stored: None,
            key_undecryptable: false,
            admin_key_undecryptable: false,
            freellm_key_undecryptable: false,
            settings: Settings::default(),
            settings_path: None,
            baseline_input: String::new(),
            topup_input: String::new(),
            budget_input: String::new(),
            low_balance_input: String::new(),
            budget_edited: false,
            low_balance_edited: false,
            baseline_edited: false,
            worker_gone: false,
            state_note_shown: false,
            seen_settings_error: None,
            settings_readable: false,
            settings_file_seen: false,
        }
    }

    /// A new state with all key flags already read.
    pub fn with_keys(store: &dyn SecretStore) -> Self {
        let mut state = Self::new();
        state.refresh_keys(store);
        state
    }

    /// Reads the key states again when the settings problem reported by the worker has changed (the
    /// file broke or was repaired while the app runs), so the flags follow without a restart. Compares
    /// with the previous snapshot only, so it reads nothing on frames where nothing changed. Returns
    /// whether it read.
    pub fn refresh_keys_if_settings_error_changed(&mut self, error: Option<&str>, store: &dyn SecretStore) -> bool {
        if self.seen_settings_error.as_deref() == error {
            return false;
        }
        self.seen_settings_error = error.map(str::to_string);
        self.refresh_keys(store);
        true
    }

    /// Reads both key states from the store again (after a save, a delete or a storage switch; never per
    /// frame). The values are dropped at once.
    pub fn refresh_keys(&mut self, store: &dyn SecretStore) {
        (self.key_stored, self.key_undecryptable) = key_check(store, Slot::ApiKey);
        (self.admin_key_stored, self.admin_key_undecryptable) = key_check(store, Slot::AdminKey);
        (self.freellm_key_stored, self.freellm_key_undecryptable) = key_check(store, Slot::FreeLlmKey);
    }

    /// Shows `notice` until it is closed (or replaced). Only [`Self::apply_outcome`] sets a timer.
    pub fn set_notice(&mut self, notice: Option<Notice>) {
        self.notice = notice;
        self.notice_expires = None;
    }

    /// The user closed the notice.
    pub fn dismiss_notice(&mut self) {
        self.set_notice(None);
    }

    /// Whether the current notice goes away by itself, so it needs no close button.
    pub fn notice_expires(&self) -> bool {
        self.notice.is_some() && self.notice_expires.is_some()
    }

    /// Drops the "started" notice once its time is up.
    pub fn tick_notice(&mut self, now: Instant) {
        if self.notice_expires.is_some_and(|at| now >= at) {
            self.set_notice(None);
        }
    }

    /// The launch thread ended without a result (it panicked): the buttons come back, with an error.
    pub fn apply_launch_lost(&mut self) {
        self.launching = None;
        self.set_notice(Some(Notice {
            kind: NoticeKind::Error,
            text: tr("ui.launch_lost"),
        }));
    }

    /// Shows the one-time note from loading the saved state, unless a notice is already up.
    pub fn show_state_note_once(&mut self, note: Option<&str>) {
        // An existing notice (for example "move failed, key not lost") is never replaced; the note
        // waits and is shown once the notice is gone.
        if self.state_note_shown || self.notice.is_some() {
            return;
        }
        if let Some(text) = note {
            self.state_note_shown = true;
            self.set_notice(Some(Notice { kind: NoticeKind::Info, text: text.to_string() }));
        }
    }

    /// Re-reads `settings.json` for display. A broken or missing file keeps the last good copy; the
    /// problem itself comes from the worker snapshot (`settings_error`).
    pub fn reload_settings(&mut self) {
        if let Some(path) = &self.settings_path {
            let present = path.exists();
            let (settings, error) = crate::settings::load(path);
            // A file that was there and is gone reads as defaults, which is not what was chosen.
            self.settings_readable = error.is_none() && (present || !self.settings_file_seen);
            self.settings_file_seen |= present;
            if error.is_none() {
                self.settings = settings;
                // Fields the user has not touched follow the file (broken at start, edited externally).
                if !self.baseline_edited {
                    self.baseline_input = amount_input(self.settings.baseline.as_ref().map(|b| b.amount_nano));
                }
                if !self.budget_edited {
                    self.budget_input = amount_input(self.settings.monthly_budget_nano);
                }
                if !self.low_balance_edited {
                    self.low_balance_input = amount_input(self.settings.low_balance_nano);
                }
            }
        }
    }

    fn recompute_mode(&mut self) {
        let base = match self.running {
            // No real answer yet (check blocked, settings unreadable): never claim "closed".
            None => ModeDisplay::Unknown,
            Some(running) => mode_display(self.started_by_app, running, self.free_window_open),
        };
        let found = self.running.and(self.detected);
        (self.mode, self.mode_detected) = with_detection(base, found.map(|(d, _)| d));
        // With an unchecked session nothing can be said about which case is the most expensive.
        self.mode_mixed = self.mode != ModeDisplay::Closed
            && found.is_some_and(|(d, mixed)| mixed && d != Detected::Unverified);
    }

    /// Latest answer of the detector.
    pub fn apply_detected(&mut self, detected: Option<(Detected, bool)>) {
        self.detected = detected;
        self.recompute_mode();
    }

    /// Reads the shared FreeLLM/vault state once per frame (the caller holds the lock only long
    /// enough to copy these two bools out, see `CerberusApp::poll`). Recomputes the mode, so a
    /// restart while a FreeLLM Obsidian is still running settles on `FreeLlm` instead of `Unknown`.
    pub fn apply_free_state(&mut self, free_window_open: bool, locked_vault_open: bool) {
        self.free_window_open = free_window_open;
        self.locked_vault_open = locked_vault_open;
        self.recompute_mode();
    }

    /// Latest answer of the Obsidian process check: `None` while it has never answered. Once there
    /// was a real answer, `None` changes nothing.
    pub fn apply_answer(&mut self, answer: Option<bool>, now: Instant) {
        match answer {
            Some(running) => self.apply_running(running, now),
            None => self.recompute_mode(),
        }
    }

    /// A real answer of the Obsidian process check.
    pub fn apply_running(&mut self, running: bool, now: Instant) {
        if running {
            self.running = Some(true);
        } else {
            if self.ignore_closed_until.is_some_and(|until| now < until) {
                return;
            }
            self.ignore_closed_until = None;
            if self.running == Some(true) {
                // Obsidian was closed: whoever starts it next, we no longer know the mode.
                self.started_by_app = None;
            }
            if self.running != Some(false) && self.notice_expires.is_some() {
                // The running state changed: the "started" notice no longer describes it.
                self.set_notice(None);
            }
            self.running = Some(false);
        }
        self.recompute_mode();
    }

    fn apply_started(&mut self, mode: Mode, now: Instant) {
        self.started_by_app = Some(mode);
        // What was found before belongs to the Obsidian that has just been replaced.
        self.detected = None;
        self.running = Some(true);
        self.ignore_closed_until = Some(now + START_GRACE);
        self.recompute_mode();
    }

    /// Result of a finished launch attempt.
    pub fn apply_outcome(&mut self, mode: Mode, outcome: LaunchOutcome, now: Instant) {
        self.launching = None;
        match outcome {
            // The customer-data gate was already confirmed for this attempt (or not: `false` is the
            // correct default for every non-FreeLLM attempt, which never sets this flag anyway):
            // carried forward so the close dialog's "yes" relaunches without losing it.
            LaunchOutcome::NeedsConfirmation => {
                self.confirm = Some(PendingConfirm {
                    mode,
                    kind: ConfirmKind::Close,
                    customer_confirmed: self.pending_customer_confirmed,
                });
            }
            // Shown every time (never suppressed like the FreeLLM warning): opening a customer
            // vault is a per-launch decision, not a one-off app-run notice.
            LaunchOutcome::NeedsCustomerConfirmation => {
                self.confirm = Some(PendingConfirm { mode, kind: ConfirmKind::CustomerData, customer_confirmed: false });
            }
            LaunchOutcome::FreeLlmNotInstalled => {
                self.confirm = Some(PendingConfirm { mode, kind: ConfirmKind::FreeLlmInstall, customer_confirmed: false });
            }
            LaunchOutcome::Started => {
                self.apply_started(mode, now);
                self.set_notice(outcome_message(mode, outcome).map(|text| Notice { kind: NoticeKind::Info, text }));
                self.notice_expires = self.notice.as_ref().map(|_| now + STARTED_NOTICE_TTL);
            }
            _ => {
                self.set_notice(outcome_message(mode, outcome).map(|text| Notice { kind: NoticeKind::Error, text }));
            }
        }
    }

    /// Result of a `launcher::close_obsidian` run, triggered from the locked-vault banner's "close"
    /// action. A normal close is silent (no forcing happened, nothing to report); a timeout or other
    /// failure shows the same text the launch path would show.
    pub fn apply_close_outcome(&mut self, outcome: LaunchOutcome) {
        self.set_notice(close_outcome_notice(outcome));
    }
}

impl Default for AppState {
    fn default() -> Self {
        Self::new()
    }
}

/// Validate and store a key. Errors are fixed messages, never the value.
pub fn save_key(store: &dyn SecretStore, slot: Slot, input: &str) -> Result<(), String> {
    let value = input.trim();
    validate_key(slot, value)?;
    store.set(slot, value).map_err(|e| e.to_string())
}

pub fn save_api_key(store: &dyn SecretStore, input: &str) -> Result<(), String> {
    save_key(store, Slot::ApiKey, input)
}

/// The store the app reads and writes keys through: the settings file with the old credential-store
/// entries as a fallback. Without a settings path there is no file to use, so the credential store stays.
fn key_store(settings_path: Option<&Path>) -> Arc<dyn SecretStore + Send + Sync> {
    match settings_path {
        Some(path) => Arc::new(KeyStore::new(ConfigStore::new(path.to_path_buf()), Arc::new(KeyringStore::new()))),
        None => Arc::new(KeyringStore::new()),
    }
}

/// Runs the one-time key move for the settings file at `path`; returns what did not move cleanly.
fn migrate_at_start(path: &Path) -> MigrationResult {
    migrate_keys(&KeyringStore::new(), &ConfigStore::new(path.to_path_buf()))
}

/// Notice for the move of the data folder. Names folders only, never file contents.
fn data_move_notice_text(m: &crate::data_dir::StartupMove) -> Option<String> {
    use crate::data_dir::Warn;
    let (from, to) = (m.from.display().to_string(), m.to.display().to_string());
    let mut parts = Vec::new();
    match m.warn {
        Some(Warn::NotWritable) => parts.push(tr_args("data_dir.not_writable", &[("dir", &to)])),
        Some(Warn::UsingLegacy) => parts.push(tr_args("data_dir.using_old", &[("dir", &from)])),
        None => {}
    }
    if m.result.failed.is_some() {
        parts.push(tr_args("move_data.failed", &[("old", &from), ("new", &to)]));
    } else if m.result.old_settings_left {
        // Its own wording: this file may hold keys, and the data did not simply move.
        parts.push(tr_args("move_data.old_settings_left", &[("old", &from), ("new", &to)]));
    } else if let Some(left) = &m.result.old_left {
        parts.push(tr_args("move_data.old_left", &[("old", &left.display().to_string()), ("new", &to)]));
    }
    if parts.is_empty() { None } else { Some(parts.join(" ")) }
}

/// Notice for keys that did not move cleanly. Names the key type only, never a value.
fn move_notice_text(result: &MigrationResult) -> Option<String> {
    let names = |slots: &[Slot]| slots.iter().map(|&s| key_label(s)).collect::<Vec<_>>().join(&tr("ui.and"));
    let mut parts = Vec::new();
    if !result.not_moved.is_empty() {
        parts.push(tr_args("move.not_moved", &[("names", &names(&result.not_moved))]));
    }
    if !result.old_entry_left.is_empty() {
        parts.push(tr_args("move.old_left", &[("names", &names(&result.old_entry_left))]));
    }
    if parts.is_empty() { None } else { Some(parts.join(" ")) }
}

/// Presence check only; the value is dropped immediately. (The app uses [`key_check`]; tests use this.)
#[cfg(test)]
fn key_stored(store: &dyn SecretStore, slot: Slot) -> Option<bool> {
    store.get(slot).ok().map(|v| v.is_some())
}

/// Presence check plus whether the key is there but cannot be decrypted. The value is dropped at once.
fn key_check(store: &dyn SecretStore, slot: Slot) -> (Option<bool>, bool) {
    match store.get(slot) {
        Ok(v) => (Some(v.is_some()), false),
        Err(SecretError::NotDecryptable) => (None, true),
        Err(_) => (None, false),
    }
}

/// Fixed id of a key field, so its widget state can be found again.
fn key_field_id(slot: Slot) -> egui::Id {
    match slot {
        Slot::ApiKey => egui::Id::unique("api-key-field"),
        Slot::AdminKey => egui::Id::unique("admin-key-field"),
        Slot::FreeLlmKey => egui::Id::unique("freellm-key-field"),
    }
}

/// Empties a key field *and* drops its egui widget state. egui keeps the undo history of a text edit
/// (also of password fields) in the context for the process lifetime, so clearing only the string would
/// let Ctrl+Z bring the key back.
fn wipe_key_field(ctx: &egui::Context, id: egui::Id, input: &mut String) {
    input.clear();
    ctx.data_mut(|d| d.remove::<egui::text_edit::TextEditState>(id));
}

/// Name of a key inside a sentence ("API key", "admin key").
fn key_label(slot: Slot) -> String {
    tr(match slot {
        Slot::ApiKey => "key.name.api",
        Slot::AdminKey => "key.name.admin",
        Slot::FreeLlmKey => "key.name.freellm",
    })
}

/// An optional limit as it is typed into its field (`65.03`, empty for none).
fn amount_input(nano: Option<u64>) -> String {
    // The language's decimal mark, without grouping: `parse_usd_nano` takes "65,03" and "65.03".
    let mark = if money(0).contains(',') { "," } else { "." };
    nano.map(|n| format_usd(n).trim_start_matches('$').replace('.', mark)).unwrap_or_default()
}

/// Status line of a key slot. An unreadable store must not look like "no key".
pub fn key_status_text(stored: Option<bool>) -> String {
    key_status_line(stored, false)
}

/// Like [`key_status_text`], but a key that is stored and cannot be decrypted on this PC or user says so
/// and asks for a new input instead of looking like an unreadable store.
pub fn key_status_line(stored: Option<bool>, undecryptable: bool) -> String {
    if undecryptable {
        return tr("key.status.undecryptable");
    }
    tr(match stored {
        Some(true) => "key.status.stored",
        Some(false) => "key.status.not_stored",
        None => "key.status.unreadable",
    })
}

/// Cost cell of a table row. A row where no request had a price shows only the note, not "$0.00".
pub fn cost_cell_text(b: &Bucket) -> String {
    let usd = money(b.cost_nano);
    match unpriced_text(b.unpriced_requests) {
        Some(note) if b.cost_nano == 0 && b.unpriced_requests >= b.requests => note,
        Some(note) => format!("{usd} · {note}"),
        None => usd,
    }
}

/// The log folder for the worker. A settings file that exists but cannot be read is "unknown", never
/// the automatic folder: scanning the wrong folder would wipe the history of a custom one.
pub fn logs_target(settings_path: Option<&Path>, env: Env) -> (PathBuf, Option<String>) {
    let mut configured = None;
    if let Some(path) = settings_path {
        let (settings, error) = crate::settings::load(path);
        if error.is_some() {
            return (
                PathBuf::new(),
                Some(tr_args("ui.logs_settings_unreadable", &[("path", &path.display().to_string())])),
            );
        }
        configured = settings.logs_root;
    }
    // Resolved once: a changed setting applies after a restart. Never a relative path.
    match resolve_logs_root(configured.as_deref(), env) {
        Ok(p) => (p, None),
        Err(e) => (PathBuf::new(), Some(e.to_string())),
    }
}

enum LaunchMsg {
    Done(Mode, LaunchOutcome),
    /// One more window in the running Obsidian.
    Opened(LaunchOutcome),
    StoreError(SecretError),
}

/// Notice for the outcome of `launcher::close_obsidian`, reusing the launch path's own mapping:
/// `close_obsidian` can only ever return `Closed`, `CloseTimedOut`, `ProcessCheckFailed` or
/// `ObsidianUnavailable`, none of which read the `mode` argument (only `Started` does, and
/// `close_obsidian` never returns that), so any `Mode` works here. A successful close is silent
/// (`Closed` maps to `None`), matching "normal close, no forcing": nothing to report.
fn close_outcome_notice(outcome: LaunchOutcome) -> Option<Notice> {
    outcome_message(Mode::Max, outcome).map(|text| Notice { kind: NoticeKind::Error, text })
}

/// Runs `launcher::close_obsidian` on its own thread, so the locked-vault banner's "close" action
/// never blocks the UI thread while it polls for the process to exit.
fn spawn_close_obsidian(ctx: egui::Context) -> Receiver<LaunchOutcome> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let sys = WindowsSystem { settings_path: crate::settings::default_path().ok() };
        let outcome = close_obsidian(&sys);
        let _ = tx.send(outcome);
        ctx.request_repaint();
    });
    rx
}

/// Everything one `spawn_launch` call needs, owned so the launch thread needs no borrow back into
/// the UI state: the mode, the two confirmations already given (if any), and the vault to open.
struct LaunchInputs {
    mode: Mode,
    confirmed_close: bool,
    confirmed_customer_data: bool,
    vault: Option<String>,
}

/// The `LaunchRequest` for `inputs`, the resolved `key` and the freshly loaded `settings`: the FreeLLM
/// address, the customer-data gate (keyed by the vault path, same as the drawer's checkboxes) and
/// the switch. `open` are the vaults Obsidian restores with a restart. Pure, so the picker -> launch chain is testable without a real Obsidian.
fn launch_request<'a>(
    inputs: &'a LaunchInputs,
    key: Option<&'a str>,
    settings: &'a Settings,
    open: &[String],
) -> LaunchRequest<'a> {
    LaunchRequest {
        mode: inputs.mode,
        key,
        freellm_url: settings.freellm_url.as_deref(),
        vault: inputs.vault.as_deref(),
        vault_is_customer: is_customer_for_launch(settings, inputs.vault.as_deref())
            || open.iter().any(|path| settings.vault_is_customer(path)),
        allow_customer_vaults: settings.freellm_allow_customer_vaults,
        confirmed_close: inputs.confirmed_close,
        confirmed_customer_data: inputs.confirmed_customer_data,
    }
}

/// The picker's initial selection at startup: the last-started vault if still listed, else the
/// first one — as its key (the path, see `vaults::vault_key`), never its `obsidian.json` id.
fn initial_selected_vault(vaults: &[Vault], last_started: Option<&str>) -> Option<String> {
    default_vault(vaults, last_started).map(vault_key)
}

/// Runs `launch` on its own thread (it may wait ~20 s for Obsidian to close). The credential, the
/// settings (for the FreeLLM URL, the customer-vault gate and `last_started_vault`) and the
/// customer-data decision are all read/written here, never on the UI thread.
fn spawn_launch(inputs: LaunchInputs, shared: crate::freellm_windows::SharedFree, ctx: egui::Context) -> Receiver<LaunchMsg> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let msg = {
            let key = match key_slot_for(inputs.mode) {
                None => Ok(None),
                Some(slot) => key_store(crate::settings::default_path().ok().as_deref()).get(slot),
            };
            match key {
                Ok(key) => {
                    let settings_path = crate::settings::default_path().ok();
                    let (settings, _settings_error) = match &settings_path {
                        Some(path) => crate::settings::load(path),
                        None => (Settings::default(), None),
                    };
                    let sys = WindowsSystem { settings_path: settings_path.clone() };
                    // Read now: Obsidian keeps these open flags and restores those vaults.
                    let open: Vec<String> = obsidian_json_path()
                        .map(|p| read_vaults(&p, &VaultSettings::default()))
                        .unwrap_or_default()
                        .iter()
                        .filter(|v| v.open)
                        .map(vault_key)
                        .collect();
                    let outcome = launch(&sys, &launch_request(&inputs, key.as_deref(), &settings, &open));
                    if outcome == LaunchOutcome::Started {
                        let now = chrono::Utc::now();
                        // A fresh start closes any FreeLLM window the tracker still had open
                        // (`on_spawn_mut` does that for every mode) and opens a new one for
                        // `FreeLlm`. The disk write happens after the lock is released (see
                        // `on_spawn_and_persist`), same as every other persistence of this shared
                        // state: that lock is also taken once per frame by the UI thread and by
                        // the mode poller, so holding it across a blocking file write would freeze
                        // whichever of those is waiting on it.
                        on_spawn_and_persist(&shared, inputs.mode, now);
                        if let (Some(vault), Some(path)) = (inputs.vault.clone(), settings_path.as_ref()) {
                            remember_vault(path, vault);
                        }
                    }
                    LaunchMsg::Done(inputs.mode, outcome)
                }
                Err(e) => LaunchMsg::StoreError(e),
            }
        };
        let _ = tx.send(msg);
        ctx.request_repaint();
    });
    rx
}

/// Reads each vault's folder on a thread of its own, so an unreachable drive delays only its line.
fn spawn_vault_checks(
    folders: Vec<PathBuf>,
    url: Option<crate::freellm::LocalUrl>,
    ctx: egui::Context,
) -> Receiver<(usize, vault_dialog::Check)> {
    let (tx, rx) = mpsc::channel();
    for (index, vault) in folders.into_iter().enumerate() {
        let (tx, url, ctx) = (tx.clone(), url.clone(), ctx.clone());
        std::thread::spawn(move || {
            let env = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
            let places = crate::detector::Places {
                user_profile: env("USERPROFILE"),
                program_files: env("ProgramFiles"),
                obsidian_json: obsidian_json_path(),
            };
            let billing = match &url {
                Some(url) => crate::detector::vault_route(&crate::detector::WindowsSource, &places, &vault, url),
                None => Some(Detected::Unverified),
            };
            let _ = tx.send((index, vault_dialog::Check { billing, missing: !vault.is_dir() }));
            ctx.request_repaint();
        });
    }
    rx
}

/// Runs `open_in_running` on its own thread.
fn spawn_add_window(target: String, ctx: egui::Context) -> Receiver<LaunchMsg> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let settings_path = crate::settings::default_path().ok();
        let sys = WindowsSystem { settings_path: settings_path.clone() };
        let outcome = open_in_running(&sys, &target);
        if outcome == LaunchOutcome::Started
            && let Some(path) = settings_path.as_ref()
        {
            remember_vault(path, target);
        }
        let _ = tx.send(LaunchMsg::Opened(outcome));
        ctx.request_repaint();
    });
    rx
}

/// The poller's answer after one check: a failed check keeps the previous answer.
fn poll_answer(check: std::io::Result<bool>, previous: Option<bool>) -> Option<bool> {
    match check {
        Ok(running) => Some(running),
        Err(_) => previous,
    }
}

/// The shared process-check state is three-valued: no answer yet, running, not running.
const PROC_UNKNOWN: u8 = 0;
const PROC_RUNNING: u8 = 1;
const PROC_CLOSED: u8 = 2;

fn proc_code(answer: Option<bool>) -> u8 {
    match answer {
        None => PROC_UNKNOWN,
        Some(true) => PROC_RUNNING,
        Some(false) => PROC_CLOSED,
    }
}

fn proc_answer(code: u8) -> Option<bool> {
    match code {
        PROC_RUNNING => Some(true),
        PROC_CLOSED => Some(false),
        _ => None,
    }
}

/// Runs `Tracker::observe_mut` under `shared`'s lock, then — only if a save is now due — persists
/// the windows to disk with the lock released, re-locking only to record `mark_saved`. The disk
/// write (`write_windows_atomic`: create, write, `sync_all`, rename, each retried on a transient
/// failure) never happens while the lock is held: that lock is also taken once per frame by the UI
/// thread and by the worker thread, so holding it across a write would be the same freeze hazard as
/// holding it across a file read. A failed write is swallowed (best effort, same as every other
/// background persistence in this app): the in-memory state is still correct, and a later tick with
/// a save due will just try again. Returns `(free_running_before, free_running_after)`.
fn observe_and_persist(
    shared: &crate::freellm_windows::SharedFree,
    answer: Option<bool>,
    now: DateTime<chrono::Utc>,
) -> (bool, bool) {
    let (before, after, needs_save) = {
        let mut guard = crate::freellm_windows::lock(shared);
        let before = guard.tracker.free_running();
        let needs_save = guard.tracker.observe_mut(answer, now);
        let after = guard.tracker.free_running();
        (before, after, needs_save)
    };
    if needs_save {
        persist_snapshot(shared, now);
    }
    (before, after)
}

/// Writes the tracker's current windows to disk under `freellm_windows::persist_lock` (so the
/// launch thread and the poller never write concurrently), taking the snapshot only once that lock
/// is held, so the last write on disk is always the newest state. The `SharedFree` lock is held only
/// for the snapshot and for `mark_saved`, never across the write.
fn persist_snapshot(shared: &crate::freellm_windows::SharedFree, now: DateTime<chrono::Utc>) {
    let _persist = crate::freellm_windows::persist_lock();
    let (path, windows) = {
        let guard = crate::freellm_windows::lock(shared);
        (guard.tracker.path().to_path_buf(), guard.tracker.windows().to_vec())
    };
    if crate::freellm_windows::write_windows_atomic(&path, &windows).is_ok() {
        crate::freellm_windows::lock(shared).tracker.mark_saved(now);
    }
}

/// Runs `Tracker::on_spawn_mut` under `shared`'s lock, then persists the windows to disk with the
/// lock released, re-locking only to record `mark_saved` — the exact same lock-released-before-the
/// -write shape as [`observe_and_persist`] (see its doc for why), just for a spawn instead of a
/// poll tick. `on_spawn_mut` always needs a save, so this never skips the write the way
/// `observe_and_persist` can.
fn on_spawn_and_persist(shared: &crate::freellm_windows::SharedFree, mode: Mode, now: DateTime<chrono::Utc>) {
    crate::freellm_windows::lock(shared).tracker.on_spawn_mut(mode, now);
    persist_snapshot(shared, now);
}

/// One poll tick's work on the shared FreeLLM state: observes the process answer (see
/// [`observe_and_persist`], which keeps the disk write off this lock), and, only while a FreeLLM
/// window is open, re-reads the vault list and settings to decide whether a customer vault is
/// currently open. Returns true if anything observable (`free_running` or `locked_vault_open`)
/// changed, so the caller knows whether to request a repaint. The lock is never held across a file
/// read or a disk write: `observe_and_persist` releases it before writing, and the two reads below
/// (`settings::load`, `read_vaults`) run between two short, separate lock scopes.
///
/// `locked_vault_open` is forced to `false` whenever the settings file is unreadable — not just left
/// alone — because `settings::load` always returns a usable (default) `Settings` even on failure, and
/// `Settings::default()`'s empty `vaults_without_customer_data` would otherwise make every vault count
/// as a customer vault (a false alarm), the opposite of "unreliable -> false".
fn poll_step(
    shared: &crate::freellm_windows::SharedFree,
    answer: Option<bool>,
    now: DateTime<chrono::Utc>,
    vault_file: &Path,
    settings_path: &Path,
) -> bool {
    let was_locked = crate::freellm_windows::lock(shared).locked_vault_open;
    let (was_free_running, free_running_now) = observe_and_persist(shared, answer, now);
    // Only while a FreeLLM window is open is there anything to warn about; otherwise no vault can
    // be "locked" in the sense this banner cares about, and the file reads are skipped entirely.
    let new_locked = if free_running_now {
        let (settings, settings_error) = crate::settings::load(settings_path);
        if settings_error.is_some() {
            false
        } else {
            let vault_settings = crate::vaults::VaultSettings {
                freellm_allow_customer_vaults: settings.freellm_allow_customer_vaults,
                vaults_without_customer_data: settings.vaults_without_customer_data.clone(),
                last_started_vault: settings.last_started_vault.clone(),
            };
            let vaults = crate::vaults::read_vaults(vault_file, &vault_settings);
            crate::vaults::locked_vault_open(&vaults, settings.freellm_allow_customer_vaults)
        }
    } else {
        false
    };
    let mut guard = crate::freellm_windows::lock(shared);
    guard.locked_vault_open = new_locked;
    was_free_running != free_running_now || was_locked != new_locked
}

/// One mode-poller iteration after a process check. Returns `(display_answer, state_changed)`.
///
/// The check result has two consumers that deliberately diverge on a failed check:
/// - the mode display gets [`poll_answer`] (a failed check keeps the last answer, so the mode
///   does not flicker to "closed" or "unknown" on one blocked `tasklist`);
/// - the FreeLLM tracker gets the raw result (`Err` -> `None`, "unknown"), so a check that never
///   answered can neither extend an open window nor close it after the spawn grace.
fn poll_tick(
    shared: &crate::freellm_windows::SharedFree,
    check: std::io::Result<bool>,
    last: Option<bool>,
    now: DateTime<chrono::Utc>,
    vault_file: Option<&Path>,
    settings_path: Option<&Path>,
) -> (Option<bool>, bool) {
    let tracker_answer = check.as_ref().ok().copied();
    let display_answer = poll_answer(check, last);
    let state_changed = match (vault_file, settings_path) {
        (Some(vault_file), Some(settings_path)) => poll_step(shared, tracker_answer, now, vault_file, settings_path),
        // Without both paths the locked-vault check cannot run; still observe the process answer
        // (lock-free write, same as `poll_step`) so `free_running` stays accurate.
        _ => {
            let (before, after) = observe_and_persist(shared, tracker_answer, now);
            before != after
        }
    };
    (display_answer, state_changed)
}

/// Polls `obsidian_running()` in the background; the latest answer is in the returned state
/// (see [`proc_answer`]). It stays "unknown" until a check really answers. Also drives the shared
/// FreeLLM tracker (see [`poll_step`]), so the UI thread only ever has to read `shared` once per
/// frame, never poll a process itself.
fn spawn_mode_poller(ctx: egui::Context, shared: crate::freellm_windows::SharedFree) -> Arc<AtomicU8> {
    let running = Arc::new(AtomicU8::new(PROC_UNKNOWN));
    let out = running.clone();
    std::thread::spawn(move || {
        let sys = WindowsSystem { settings_path: crate::settings::default_path().ok() };
        let mut last: Option<bool> = None;
        loop {
            // The image name follows the Obsidian path from the settings.
            // Unknown image name (unreadable settings): keep the last answer.
            if let Some(image) = sys.current_image_name() {
                let settings_path = crate::settings::default_path().ok();
                let vault_file = crate::vaults::obsidian_json_path();
                let (answer, state_changed) = poll_tick(
                    &shared,
                    sys.obsidian_running(&image),
                    last,
                    chrono::Utc::now(),
                    vault_file.as_deref(),
                    settings_path.as_deref(),
                );
                out.store(proc_code(answer), Ordering::Relaxed);
                if last != answer || state_changed {
                    last = answer;
                    ctx.request_repaint();
                }
            }
            std::thread::sleep(MODE_POLL_INTERVAL);
        }
    });
    running
}

/// The detector's answer as one byte: 0 nothing, else the result plus [`MIXED`].
const MIXED: u8 = 0x10;
const DETECTED: [Detected; 5] =
    [Detected::Max, Detected::Unverified, Detected::FreeLlm, Detected::Unknown, Detected::ApiKey];

fn detected_code(found: Option<(Detected, bool)>) -> u8 {
    found.map_or(0, |(d, mixed)| {
        let index = DETECTED.iter().position(|&x| x == d).unwrap_or(1);
        index as u8 + 1 + if mixed { MIXED } else { 0 }
    })
}

fn detected_answer(code: u8) -> Option<(Detected, bool)> {
    let index = usize::from(code & !MIXED).checked_sub(1)?;
    DETECTED.get(index).map(|&d| (d, code & MIXED != 0))
}

/// What the detector thread and the window share. `epoch` counts the starts: an answer from a
/// search that began before the latest start describes the Obsidian that was replaced.
#[derive(Default)]
struct Found {
    code: AtomicU8,
    epoch: AtomicU32,
    scan: Mutex<Scan>,
}

impl Found {
    fn epoch(&self) -> u32 {
        self.epoch.load(Ordering::SeqCst)
    }

    fn started(&self) {
        self.epoch.fetch_add(1, Ordering::SeqCst);
        self.code.store(0, Ordering::SeqCst);
        *self.scan_slot() = Scan::default();
    }

    fn scan_slot(&self) -> std::sync::MutexGuard<'_, Scan> {
        self.scan.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn scan(&self) -> Scan {
        self.scan_slot().clone()
    }

    /// Like [`Found::publish`], for what was seen besides the route.
    fn publish_scan(&self, epoch: u32, scan: Scan) -> bool {
        let mut slot = self.scan_slot();
        if self.epoch() != epoch || *slot == scan {
            return false;
        }
        *slot = scan;
        true
    }

    /// Returns whether the shown value changed.
    fn publish(&self, epoch: u32, code: u8) -> bool {
        self.epoch() == epoch && self.code.swap(code, Ordering::SeqCst) != code
    }

    fn answer(&self) -> Option<(Detected, bool)> {
        detected_answer(self.code.load(Ordering::SeqCst))
    }
}

/// The plan to name: the recognised one, else the one last recognised. None when sessions differ.
fn shown_plan(scan: &Scan, last: Option<&str>) -> Option<Plan> {
    if scan.plans_differ {
        return None;
    }
    scan.plan.or_else(|| last.and_then(Plan::from_name))
}

/// Looks in the background at how the running Obsidian is billed (`detector`). A thread of its own,
/// because asking the CLI can take seconds.
fn spawn_detector(ctx: egui::Context) -> Arc<Found> {
    let found = Arc::new(Found::default());
    let out = found.clone();
    std::thread::spawn(move || {
        let sys = WindowsSystem { settings_path: crate::settings::default_path().ok() };
        let folder = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from);
        let places = crate::detector::Places {
            user_profile: folder("USERPROFILE"),
            program_files: folder("ProgramFiles"),
            obsidian_json: crate::vaults::obsidian_json_path(),
        };
        let mut detector = crate::detector::Detector::default();
        loop {
            if let Some(image) = sys.current_image_name() {
                let configured = sys.settings_path.as_deref().and_then(|p| crate::settings::load(p).0.freellm_url);
                let url = configured
                    .and_then(|u| crate::freellm::parse_local_url(&u).ok())
                    .or_else(|| crate::freellm::parse_local_url(crate::freellm::DEFAULT_URL).ok());
                if let Some(url) = url {
                    let epoch = out.epoch();
                    // A panic message could quote what was read, and a dead thread would leave the
                    // last answer on screen.
                    let answer = crate::crash::catch_sensitive(|| {
                        detector.detect(&crate::detector::WindowsSource, &places, &image, &url, Instant::now())
                    })
                    .unwrap_or_else(|| {
                        detector = crate::detector::Detector::default();
                        Some((Detected::Unverified, false))
                    });
                    let seen = out.publish_scan(epoch, detector.last.clone());
                    if out.publish(epoch, detected_code(answer)) || seen {
                        ctx.request_repaint();
                    }
                }
            }
            std::thread::sleep(MODE_POLL_INTERVAL);
        }
    });
    found
}

/// Whether the usage request runs: always, never, or by itself while "Max" is recognised.
#[derive(Default)]
pub struct AutoLimits {
    /// "Max" was recognised in this run: the last values stay on screen after Obsidian is closed.
    seen_max: bool,
    /// "Off" was chosen in this run. Counts even when it could not be saved.
    off_now: bool,
}

impl AutoLimits {
    /// A choice was clicked. "Off" counts from here on.
    pub fn chose(&mut self, choice: LimitsChoice) {
        self.off_now |= choice == LimitsChoice::Off;
    }

    /// The choice is on disk.
    pub fn saved(&mut self, choice: LimitsChoice) {
        self.off_now = choice == LimitsChoice::Off;
    }

    /// The choice that counts.
    pub fn effective(&self, saved: LimitsChoice) -> LimitsChoice {
        if self.off_now { LimitsChoice::Off } else { saved }
    }

    /// (ask Anthropic now, keep showing what was asked). `readable` is false while the settings
    /// cannot be read: then an "off" could be hidden in them.
    pub fn decide(&mut self, saved: LimitsChoice, readable: bool, mode: ModeDisplay) -> (bool, bool) {
        match self.effective(saved) {
            LimitsChoice::Off => (false, false),
            LimitsChoice::Always => (true, true),
            LimitsChoice::Auto => {
                let ask = readable && mode == ModeDisplay::Max;
                self.seen_max |= ask;
                (ask, self.seen_max)
            }
        }
    }
}

/// Writes the started vault into the settings as they are now: the launch takes a while, and the
/// copy it began with may be outdated.
fn remember_vault(path: &std::path::Path, vault: String) {
    // Obsidian's vault manager is not a vault to come back to.
    if vault == crate::vaults::CHOOSE_VAULT {
        return;
    }
    let _ = crate::cards::update_settings(path, |s| Ok(Settings { last_started_vault: Some(vault), ..s.clone() }));
}

/// The switch of the usage poller and its events. Without Claude's folder no thread is started;
/// with it the thread runs and stays idle while the switch is off.
fn start_limits_poller(
    paths: Option<ClaudePaths>,
    enabled: bool,
    dir: PathBuf,
    http: Arc<dyn Http + Send + Sync>,
    ctx: egui::Context,
) -> (Arc<AtomicBool>, Option<Receiver<LimitsEvent>>) {
    let enabled = Arc::new(AtomicBool::new(enabled));
    let events = paths.map(|paths| {
        let (tx, rx) = mpsc::channel();
        spawn_poller(enabled.clone(), paths.credentials, dir, http, PollTiming::default(), tx, ctx);
        rx
    });
    (enabled, events)
}

/// The limit window the log reports as used up, while that lasts.
fn paused_bar(snapshot: Option<&Snapshot>, now: DateTime<chrono::Utc>) -> Option<BarKind> {
    let pause = snapshot?.report.as_ref()?.pause.as_ref()?;
    limit_bars::pause_bar(&pause.limit_type).filter(|_| pause.until > now)
}

/// Hides the closed banner. A week banner also stays hidden for its window after a restart.
fn dismiss_banner(state: &mut AppState, limits: &mut LimitsState, dismissed: &mut HashSet<String>, key: String) {
    if key == "notice" {
        state.dismiss_notice();
    }
    if let Some(window) = key.strip_prefix("limits.week:").and_then(|k| k.parse::<i64>().ok()) {
        limits.dismissed = Some(window);
        if let Some(path) = state.settings_path.clone() {
            match update_settings(&path, |s| Ok(Settings { limits_banner_dismissed: Some(window), ..s.clone() })) {
                Ok(settings) => state.settings = settings,
                Err(text) => state.set_notice(Some(Notice { kind: NoticeKind::Error, text })),
            }
        }
    }
    dismissed.insert(key);
}

pub struct CerberusApp {
    state: AppState,
    snapshots: Receiver<Snapshot>,
    obsidian_running: Arc<AtomicU8>,
    /// The detector's answer.
    detected: Arc<Found>,
    launch_rx: Option<Receiver<LaunchMsg>>,
    /// Open while the user picks the vault to start.
    vault_dialog: Option<vault_dialog::VaultDialog>,
    /// When the vault list was last read for the table.
    vaults_read: Option<Instant>,
    table_vaults: Vec<Vault>,
    /// The locked-vault banner's "close Obsidian" action, running on its own thread.
    close_rx: Option<Receiver<LaunchOutcome>>,
    /// Shared with the worker (pricing) and the mode poller (locked-vault banner): the FreeLLM
    /// time-window tracker and whether a customer vault is currently open.
    free: crate::freellm_windows::SharedFree,
    paths: PathsPanel,
    control: Arc<WindowControl>,
    store: Arc<dyn SecretStore + Send + Sync>,
    prices_as_of: String,
    tray: Option<Tray>,
    /// Names (never values) of routing variables that are set in this process's environment.
    routing_names: Vec<&'static str>,
    /// Top-bar logo, decoded once at startup.
    logo: egui::TextureHandle,
    /// The open figure-card detail; only one at a time.
    detail: Option<DetailKind>,
    /// The detail that is drawn: `detail`, or the one that is still folding up.
    detail_shown: Option<DetailKind>,
    detail_view: DetailView,
    /// Openness (0..=1) of the detail area this frame.
    detail_openness: f32,
    /// The settings drawer is open (the slide itself is animated in `draw_drawer`).
    drawer_open: bool,
    /// Section the drawer should scroll to once drawn.
    drawer_scroll: Option<Section>,
    /// A text field had the focus at the end of the previous frame (see `esc_may_close`).
    text_focused_last_frame: bool,
    /// Result messages shown directly under the settings field they belong to.
    notes: Notes,
    /// The user chose a window height of their own.
    user_resized: bool,
    /// The height the app had asked for before the user chose one.
    auto_height: Option<f32>,
    /// Set by a second start; `logic` answers it.
    show_asked: Arc<AtomicBool>,
    was_visible: bool,
    /// Pixels per point and when it last changed.
    scale: Option<(f32, Option<Instant>)>,
    /// Inner size the app last asked for (or saw first).
    last_requested: Option<egui::Vec2>,
    /// The window size before the last request, to tell "not arrived yet" from "arrived differently".
    size_before_request: Option<egui::Vec2>,
    requested_at: Option<Instant>,
    /// Last state of the update checker and its dialogs.
    update: updates::UpdateUi,
    /// The warning before keys are stored as plain text is open.
    plaintext_confirm_open: bool,
    /// The "install FreeLLMAPI" flow and its dialog.
    installer: crate::freellm_install::Installer,
    /// Whether FreeLLMAPI is missing, and when that was last looked up.
    freellm_missing: (bool, Option<Instant>),
    /// Languages offered in the drawer and files that were skipped; read when the drawer opens.
    languages: Vec<crate::i18n::LangInfo>,
    lang_problems: Vec<crate::i18n::LangProblem>,
    /// The drawer was open in the previous frame (a change to open triggers the folder scan).
    drawer_was_open: bool,
    /// The vault list for the drawer's "Vaults" section, read from `obsidian.json` when the drawer
    /// opens (same edge as the language scan), never on every frame.
    drawer_vaults: Vec<Vault>,
    /// The status line files and what Claude's settings hold, read when the drawer opens and after a
    /// click. `None` when Claude's folder is unknown.
    drawer_status_line: Option<drawer::StatusLineView>,
    /// Keys of banners the user closed this run; a banner with that `dismiss_key` stays hidden
    /// until the key is cleared (only "notice" is ever cleared, once the notice is gone).
    dismissed_banners: HashSet<String>,
    /// The Max limits from the status line bridge and the usage endpoint.
    limits: LimitsState,
    /// The switch of the usage poller; `limits` follows it.
    limits_api: Arc<AtomicBool>,
    auto_limits: AutoLimits,
    applog: AppLog,
    claude: claude_row::ClaudeUi,
    limits_rx: Option<Receiver<LimitsEvent>>,
}

/// A request younger than this may not have reached the window yet.
const RESIZE_SETTLE: Duration = Duration::from_millis(500);
const START_HEIGHT: f32 = 640.0;

fn is_maximized(ctx: &egui::Context) -> bool {
    ctx.input(|i| i.viewport().maximized.unwrap_or(false) || i.viewport().fullscreen.unwrap_or(false))
}

impl CerberusApp {
    fn new(cc: &eframe::CreationContext<'_>, icon: &egui::IconData) -> Self {
        let ctx = cc.egui_ctx.clone();
        theme::apply(&ctx);
        let control = WindowControl::new();
        let tray = match Tray::new(&ctx, &control, icon) {
            Ok(t) => Some(t),
            Err(_) => None, // without a tray icon the X button closes the app
        };

        let data_dir = data_dir();
        let _ = std::fs::create_dir_all(&data_dir);
        let prices_path = PriceTable::default_override_path().unwrap_or_else(|| data_dir.join("prices.json"));
        let prices_as_of = PriceTable::load(&prices_path).as_of().to_string();

        let settings_path = crate::settings::default_path().ok();
        let (logs_root, logs_unavailable) = logs_target(settings_path.as_deref(), &real_env);
        // Once per start, before anything reads a key: keys saved by v1.0.x move into the settings file.
        // Only the installed app touches the credential store: a debug build or a copy of the exe would
        // take the real keys into its own folder.
        let failed_moves = settings_path
            .as_deref()
            .filter(|_| crate::data_dir::app_is_installed())
            .map(migrate_at_start)
            .unwrap_or_default();

        // The shared FreeLLM tracker: one `Arc<Mutex<_>>`, cloned to the worker (pricing), the mode
        // poller (observes the process and the locked-vault flag) and this struct (per-frame read).
        // `obsidian_running: None` here is correct: the first real poll tells the truth, this is
        // only ever a cold-start placeholder.
        let freellm_windows_path = data_dir.join("freellm-windows.json");
        let tracker = crate::freellm_windows::Tracker::load(&freellm_windows_path, chrono::Utc::now(), None);
        let free: crate::freellm_windows::SharedFree =
            Arc::new(std::sync::Mutex::new(crate::freellm_windows::FreeShared { tracker, locked_vault_open: false }));

        let notify_ctx = ctx.clone();
        let snapshots = spawn_worker(
            WorkerConfig {
                logs_root,
                logs_unavailable,
                state_path: data_dir.join("scan_state.json"),
                prices_path,
                interval: DEFAULT_INTERVAL,
                secrets: key_store(settings_path.as_deref()),
                http: Arc::new(UreqHttp::new()),
                api_interval: DEFAULT_API_INTERVAL,
                settings_path: crate::settings::default_path().ok(),
                free: Some(free.clone()),
            },
            Box::new(move || notify_ctx.request_repaint()),
        );
        // The previous update's installer is no longer needed (best effort; a setup that is still
        // shutting down may hold it, then the next start gets it).
        crate::update::clean_update_dir(&data_dir);
        let update_ctx = ctx.clone();
        let launch_flag = Arc::new(AtomicBool::new(false));
        let (update_tx, update_rx) = spawn_update_checker(
            Arc::new(UpdateHttp::new()),
            crate::settings::default_path().ok(),
            Arc::clone(&launch_flag),
            move || update_ctx.request_repaint(),
        );
        let detected = spawn_detector(ctx.clone());
        let obsidian_running = spawn_mode_poller(ctx, free.clone());

        // Read once here; the per-frame code only looks at the cached flags.
        let store = key_store(settings_path.as_deref());
        let mut state = AppState::with_keys(&*store);
        state.settings_path = settings_path.clone();
        let data_move = crate::data_dir::take_startup_move().as_ref().and_then(data_move_notice_text);
        let notice_text = [data_move, move_notice_text(&failed_moves)].into_iter().flatten().collect::<Vec<_>>().join(" ");
        if !notice_text.is_empty() {
            state.set_notice(Some(Notice { kind: NoticeKind::Error, text: notice_text }));
        }
        state.reload_settings();
        crate::i18n::set_plan(shown_plan(&Scan::default(), state.settings.last_plan.as_deref()));
        // Read once, like every other startup-only state here; no live refresh (see the struct's
        // own doc comment on `vaults`).
        let vault_settings = VaultSettings {
            freellm_allow_customer_vaults: state.settings.freellm_allow_customer_vaults,
            vaults_without_customer_data: state.settings.vaults_without_customer_data.clone(),
            last_started_vault: state.settings.last_started_vault.clone(),
        };
        state.vaults = obsidian_json_path().map(|p| read_vaults(&p, &vault_settings)).unwrap_or_default();
        state.selected_vault = initial_selected_vault(&state.vaults, state.settings.last_started_vault.as_deref());
        // `main` already picked the language and scanned the folder; only the skipped files are taken over.
        let lang_problems = crate::i18n::take_startup_problems();
        let paths = PathsPanel::new(&state.settings);
        let logo = cc.egui_ctx.load_texture(
            "logo",
            egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba),
            egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear)),
        );

        let mut limits = LimitsState::default();
        limits.dismissed = state.settings.limits_banner_dismissed;
        let limits_api = Arc::new(AtomicBool::new(state.settings.limits_choice() == LimitsChoice::Always));

        Self {
            limits,
            limits_api,
            auto_limits: AutoLimits::default(),
            applog: AppLog::default(),
            claude: Default::default(),
            limits_rx: None,
            state,
            snapshots,
            obsidian_running,
            detected,
            launch_rx: None,
            close_rx: None,
            free,
            paths,
            control,
            store,
            prices_as_of,
            tray,
            routing_names: routing_env_names(&|n| real_env(n).map(|v| v.to_string_lossy().into_owned())),
            logo,
            detail: None,
            detail_shown: None,
            detail_view: DetailView::default(),
            detail_openness: 0.0,
            drawer_open: false,
            drawer_scroll: None,
            text_focused_last_frame: false,
            notes: Notes::new(),
            user_resized: false,
            auto_height: None,
            show_asked: Arc::default(),
            was_visible: true,
            scale: None,
            last_requested: None,
            size_before_request: None,
            requested_at: None,
            update: updates::UpdateUi::new(update_tx, update_rx, launch_flag),
            plaintext_confirm_open: false,
            installer: crate::freellm_install::Installer::new(Arc::new(crate::freellm_install::RealBackend)),
            freellm_missing: (false, None),
            languages: crate::i18n::available(),
            lang_problems,
            drawer_was_open: false,
            vault_dialog: None,
            vaults_read: None,
            table_vaults: Vec::new(),
            drawer_vaults: Vec::new(),
            drawer_status_line: None,
            dismissed_banners: HashSet::new(),
        }
    }

    /// Starts the usage poller. Not part of `new`: this reaches into Claude's folder.
    fn start_limits(&mut self, ctx: egui::Context) {
        self.applog = AppLog::new(data_dir().join(crate::applog::FILE));
        self.applog.started(env!("CARGO_PKG_VERSION"));
        self.claude.start(start_claude(ctx.clone()));
        (self.limits_api, self.limits_rx) = start_limits_poller(
            claude_paths(&real_env),
            self.state.settings.limits_choice() == LimitsChoice::Always,
            data_dir(),
            Arc::new(UreqHttp::new()),
            ctx,
        );
    }

    /// Sets the poller's switch from the saved choice and the recognised mode.
    fn sync_limits_switch(&mut self) {
        let choice = self.state.settings.limits_choice();
        let (ask, show) = self.auto_limits.decide(choice, self.state.settings_readable, self.state.mode);
        self.limits_api.store(ask, Ordering::SeqCst);
        self.limits.set_api_on(show);
        let s = &self.state;
        self.applog.status(s.mode, s.mode_detected, s.mode_mixed, ask, s.settings_readable);
    }

    /// Takes in new limit data and merges it again.
    fn poll_limits(&mut self, ctx: &egui::Context) {
        let now = chrono::Utc::now();
        self.claude.poll(&mut self.applog);
        self.sync_limits_switch();
        self.limits.reload_if_changed(&data_dir());
        if let Some(rx) = &self.limits_rx {
            while let Ok(event) = rx.try_recv() {
                let LimitsEvent::Api(state, _) = &event;
                self.applog.usage(state);
                self.limits.apply(event);
            }
        }
        self.limits.update(now.timestamp(), paused_bar(self.state.snapshot.as_ref(), now));
        if let Some(wait) = self.limits.next_wakeup(now.timestamp()) {
            ctx.request_repaint_after(wait);
        }
    }

    /// Pulls in everything that happened off the UI thread. Called from `logic`, which eframe also runs
    /// while the window is hidden.
    fn poll(&mut self, ctx: &egui::Context) {
        // The channel is unbounded: take everything, keep the newest.
        let mut fresh = false;
        loop {
            match self.snapshots.try_recv() {
                Ok(snapshot) => {
                    self.state.snapshot = Some(snapshot);
                    fresh = true;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.state.worker_gone = true;
                    break;
                }
            }
        }
        if fresh {
            let note = self.state.snapshot.as_ref().and_then(|s| s.state_note.clone());
            self.state.show_state_note_once(note.as_deref());
            self.state.reload_settings();
            self.limits.dismissed = self.state.settings.limits_banner_dismissed;
            self.paths.refresh(&self.state.settings);
            let error = self.state.snapshot.as_ref().and_then(|s| s.settings_error.clone());
            self.state.refresh_keys_if_settings_error_changed(error.as_deref(), &*self.store);
        }
        self.paths.poll_dialog();
        self.installer.poll();
        if self.update.poll() {
            // The installer is running: leave through the normal quit path.
            self.control.quit(ctx);
        }
        let now = Instant::now();
        self.state.apply_answer(proc_answer(self.obsidian_running.load(Ordering::Relaxed)), now);
        // Cheap per-frame read of the shared FreeLLM/vault state (the mode poller thread is the
        // only writer): never held across drawing a frame, just a lock, two bool copies, unlock.
        let (free_window_open, locked_vault_open) = {
            let guard = crate::freellm_windows::lock(&self.free);
            (guard.tracker.free_running(), guard.locked_vault_open)
        };
        self.state.apply_free_state(free_window_open, locked_vault_open);
        self.state.apply_detected(self.detected.answer());
        self.apply_plan();
        self.state.tick_notice(now);
        self.poll_limits(ctx);
        if let (Some(tray), Some(snapshot)) = (self.tray.as_mut(), &self.state.snapshot) {
            let update = self.update.available_version();
            let update_available = update.is_some();
            let tip = tooltip(&TooltipInput {
                snapshot,
                mode: self.state.mode,
                routing_active: !self.routing_names.is_empty(),
                locked_vault_open: self.state.locked_vault_open,
                limits: self.limits.view().and_then(|v| limits_tooltip(v, chrono::Utc::now().timestamp())),
                update,
            });
            tray.update(tip, icon_state(&snapshot.alerts, update_available));
        }

        self.update.set_launch_running(self.launch_running());
        if let Some(rx) = &self.launch_rx {
            let received = match rx.try_recv() {
                Ok(msg) => Some(Some(msg)),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(None),
            };
            if let Some(msg) = received {
                self.launch_rx = None;
                // A waiting "Quit" goes through now.
                self.control.set_launch_busy(ctx, false);
                let Some(msg) = msg else {
                    self.state.apply_launch_lost();
                    return;
                };
                match msg {
                    LaunchMsg::Done(mode, outcome) => {
                        let started = outcome == LaunchOutcome::Started;
                        self.applog.launch(mode, &outcome);
                        self.state.apply_outcome(mode, outcome, now);
                        // A start with another mode must not leave the request running until the next frame.
                        self.sync_limits_switch();
                        if started {
                            self.detected.started();
                            // Re-check once the grace period is over (the poller only reports changes).
                            ctx.request_repaint_after(START_GRACE + Duration::from_secs(1));
                            // And once more for the "started" notice to go away.
                            ctx.request_repaint_after(STARTED_NOTICE_TTL + Duration::from_millis(200));
                        }
                    }
                    LaunchMsg::Opened(outcome) => {
                        self.applog.launch(Mode::Max, &outcome);
                        self.state.launching = None;
                        let notice = if outcome == LaunchOutcome::Started {
                            Some(Notice { kind: NoticeKind::Info, text: tr("notice.vault_opened") })
                        } else {
                            outcome_message(Mode::Max, outcome).map(|text| Notice { kind: NoticeKind::Error, text })
                        };
                        self.state.set_notice(notice);
                        self.state.notice_expires = (self.state.notice.as_ref())
                            .filter(|n| matches!(n.kind, NoticeKind::Info))
                            .map(|_| now + STARTED_NOTICE_TTL);
                    }
                    LaunchMsg::StoreError(e) => {
                        self.applog.key_store_failed();
                        self.state.launching = None;
                        self.state.set_notice(Some(Notice { kind: NoticeKind::Error, text: e.to_string() }));
                    }
                }
            }
        }
        if let Some(rx) = &self.close_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.close_rx = None;
                    self.state.apply_close_outcome(outcome);
                }
                Err(TryRecvError::Empty) => {}
                // The thread panicked without sending: nothing to report, the banner simply
                // offers the action again on the next click.
                Err(TryRecvError::Disconnected) => self.close_rx = None,
            }
        }
    }

    /// Obsidian is being started: updating is refused until that is done.
    fn launch_running(&self) -> bool {
        self.launch_rx.is_some() || self.state.launching.is_some()
    }

    fn start_launch(&mut self, ctx: &egui::Context, mode: Mode, confirmed_close: bool, confirmed_customer_data: bool) {
        if self.launch_rx.is_some() {
            return;
        }
        self.state.set_notice(None);
        self.state.launching = Some((mode, confirmed_close));
        self.state.pending_customer_confirmed = confirmed_customer_data;
        self.control.set_launch_busy(ctx, true);
        let inputs = LaunchInputs {
            mode,
            confirmed_close,
            confirmed_customer_data,
            vault: self.state.selected_vault.clone(),
        };
        self.launch_rx = Some(spawn_launch(inputs, self.free.clone(), ctx.clone()));
        self.update.set_launch_running(true);
    }

    /// Names the recognised plan in all texts and remembers it for the time Obsidian is closed.
    fn apply_plan(&mut self) {
        let scan = self.detected.scan();
        crate::i18n::set_plan(shown_plan(&scan, self.state.settings.last_plan.as_deref()));
        let Some(name) = scan.plan.map(|p| p.name().to_string()) else { return };
        if self.state.settings.last_plan.as_deref() == Some(name.as_str()) {
            return;
        }
        // Kept in memory even when saving fails, so it is not retried on every frame.
        self.state.settings.last_plan = Some(name.clone());
        if let Some(path) = &self.state.settings_path {
            let _ = crate::cards::update_settings(path, |s| Ok(Settings { last_plan: Some(name), ..s.clone() }));
        }
    }

    /// Clicking a mode button asks for the vault first.
    fn handle_mode_click(&mut self, ctx: &egui::Context, mode: Mode) {
        if self.launch_rx.is_none() {
            self.vault_dialog = Some(self.new_vault_dialog(ctx, mode));
            ctx.request_repaint();
        }
    }

    /// The dialog over a fresh read of the settings, Obsidian's vault list and each vault's own
    /// settings.
    fn new_vault_dialog(&mut self, ctx: &egui::Context, mode: Mode) -> vault_dialog::VaultDialog {
        let settings = self
            .state
            .settings_path
            .as_deref()
            .map(|p| crate::settings::load(p).0)
            .unwrap_or_else(|| self.state.settings.clone());
        let vault_settings = VaultSettings {
            freellm_allow_customer_vaults: settings.freellm_allow_customer_vaults,
            vaults_without_customer_data: settings.vaults_without_customer_data.clone(),
            last_started_vault: settings.last_started_vault.clone(),
        };
        self.state.vaults = obsidian_json_path().map(|p| read_vaults(&p, &vault_settings)).unwrap_or_default();
        let mut dialog = vault_dialog::VaultDialog::new(
            mode,
            &self.state.vaults,
            settings.last_started_vault.as_deref(),
            self.state.running == Some(true),
            settings.freellm_allow_customer_vaults,
        );
        let url = settings
            .freellm_url
            .as_deref()
            .and_then(|u| crate::freellm::parse_local_url(u).ok())
            .or_else(|| crate::freellm::parse_local_url(crate::freellm::DEFAULT_URL).ok());
        dialog.watch(spawn_vault_checks(dialog.folders(), url, ctx.clone()));
        dialog
    }

    /// Obsidian's vault list, read again at the pace of the background checks.
    fn refresh_vaults(&mut self, ctx: &egui::Context) {
        if self.vaults_read.is_none_or(|at| at.elapsed() >= MODE_POLL_INTERVAL) {
            self.vaults_read = Some(Instant::now());
            self.table_vaults = obsidian_json_path().map(|p| read_vaults(&p, &VaultSettings::default())).unwrap_or_default();
        }
        // The open flags change without any other event.
        ctx.request_repaint_after(MODE_POLL_INTERVAL);
    }

    fn draw_vault_dialog(&mut self, ctx: &egui::Context) {
        if self.vault_dialog.is_none() {
            return;
        }
        self.refresh_vaults(ctx);
        let obsidian = vault_dialog::Running {
            running: self.state.running == Some(true),
            shown: self.state.mode,
            detected: self.state.detected,
            own_route: self.detected.scan().own_route,
        };
        let Some(dialog) = self.vault_dialog.as_mut() else { return };
        let mode = dialog.mode;
        dialog.set_open(&self.table_vaults, obsidian.running);
        dialog.restart = vault_dialog::restarts(mode, &obsidian);
        let (target, route) = match vault_dialog::draw(ctx, dialog) {
            None => return,
            Some(vault_dialog::Answer::Cancel) => {
                self.vault_dialog = None;
                return;
            }
            Some(vault_dialog::Answer::Choose(target)) => {
                let route = dialog.route_for(target.as_deref());
                (target, route)
            }
            // Already asked about.
            Some(vault_dialog::Answer::OpenAnyway(target)) => (target, None),
        };
        match vault_dialog::next_step(mode, target.as_deref(), route, &obsidian) {
            vault_dialog::Step::AskOtherBilling => dialog.ask = Some(target),
            vault_dialog::Step::AddWindow => {
                self.vault_dialog = None;
                if let Some(target) = target {
                    self.add_window(ctx, target);
                }
            }
            vault_dialog::Step::Launch => {
                self.vault_dialog = None;
                self.state.selected_vault = target;
                self.continue_launch(ctx, mode);
            }
        }
    }

    /// Opens `target` in the running Obsidian; nothing is closed and the billing stays.
    fn add_window(&mut self, ctx: &egui::Context, target: String) {
        if self.launch_rx.is_some() {
            return;
        }
        self.state.set_notice(None);
        self.state.launching = Some((Mode::Max, false));
        self.control.set_launch_busy(ctx, true);
        self.launch_rx = Some(spawn_add_window(target, ctx.clone()));
        self.update.set_launch_running(true);
    }

    /// After the vault choice: `FreeLlm` shows the data-handling warning first, once per run;
    /// every other choice (and a FreeLlm one once already warned) starts the launch directly.
    fn continue_launch(&mut self, ctx: &egui::Context, mode: Mode) {
        if mode == Mode::FreeLlm && needs_freellm_warning(self.state.freellm_warned) {
            self.state.confirm = Some(PendingConfirm { mode, kind: ConfirmKind::FreeLlmWarning, customer_confirmed: false });
            return;
        }
        self.start_launch(ctx, mode, false, false);
    }

    fn input_mut(&mut self, slot: Slot) -> &mut String {
        match slot {
            Slot::ApiKey => &mut self.state.key_input,
            Slot::AdminKey => &mut self.state.admin_key_input,
            Slot::FreeLlmKey => &mut self.state.freellm_key_input,
        }
    }

}


impl eframe::App for CerberusApp {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll(ctx);
        // Answered from here, so a second start learns whether this thread is alive.
        if self.show_asked.swap(false, Ordering::SeqCst) {
            crate::single_instance::signal(crate::single_instance::APP_SHOWN_EVENT);
        }
        // Opened again from the tray: the height follows the content again.
        let visible = self.control.is_visible();
        if visible && !self.was_visible {
            self.user_resized = false;
        }
        self.was_visible = visible;
        // Close handling lives here, not in `ui`: eframe skips `ui` while the window is minimized or
        // hidden, and a close request then must still hide the window instead of ending the app.
        self.control.set_minimized(ctx.input(|i| i.viewport().minimized.unwrap_or(false)));
        if ctx.input(|i| i.viewport().close_requested()) {
            match self.control.close_action() {
                CloseAction::Exit => {}
                CloseAction::Hide => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.control.hide(ctx);
                }
                CloseAction::WaitForLaunch => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
                    self.control.quit_when_idle(ctx);
                }
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.track_window_size(&ctx);
        self.handle_escape(&ctx);

        // The notice is gone (dismissed or expired): let a later, distinct notice reuse the id.
        if self.state.notice.is_none() {
            self.dismissed_banners.remove("notice");
        }
        let items = self.banners();
        egui::Panel::top("top-bar")
            .frame(egui::Frame::new().fill(PANEL).inner_margin(egui::Margin::symmetric(12, 8)))
            .show(ui, |ui| cockpit::top_bar(ui, &self.logo, &mut self.drawer_open));
        if !items.is_empty() {
            let event = egui::Panel::top("banner-strip")
                .frame(egui::Frame::new().fill(BG).inner_margin(egui::Margin::symmetric(12, 8)))
                .show_separator_line(false)
                .show(ui, |ui| banner_strip(ui, &items))
                .inner;
            match event {
                Some(BannerEvent::Dismiss(key)) => {
                    dismiss_banner(&mut self.state, &mut self.limits, &mut self.dismissed_banners, key);
                }
                Some(BannerEvent::Action(BannerAction::CloseObsidian)) => {
                    // A normal close (no forcing); the outcome lands in `poll()` as a notice.
                    // Ignored while one is already running: the button disappears once the
                    // banner itself goes away (Obsidian closes, or the vault is no longer open).
                    if self.close_rx.is_none() {
                        self.close_rx = Some(spawn_close_obsidian(ctx.clone()));
                    }
                }
                None => {}
            }
        }
        // Below the top bar and the banner strip: where the backdrop and the drawer go.
        let body = ui.available_rect_before_wrap();
        egui::CentralPanel::default().frame(egui::Frame::new().fill(BG).inner_margin(egui::Margin::same(12))).show(
            ui,
            |ui| {
                // The drawer covers this: nothing behind it may take the focus or a click.
                if self.drawer_open {
                    ui.disable();
                }
                let out = egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    self.draw(ui, &ctx);
                });
                self.fit_window(&ctx, out.content_size.y, out.inner_rect.height());
            },
        );
        self.draw_drawer(&ctx, body);
        self.draw_confirm(&ctx);
        let launch_running = self.launch_running();
        self.update.draw_confirm(&ctx, launch_running);
        self.draw_plaintext_confirm(&ctx);
        freellm_dialog::draw(&ctx, &mut self.installer);
        self.draw_vault_dialog(&ctx);
        self.text_focused_last_frame = ctx.egui_wants_keyboard_input();
    }
}

// ---- drawing -------------------------------------------------------------------------------------

impl CerberusApp {
    /// Every v1 banner, in severity colours. The notice, if any, is always the last one. Items the
    /// user already dismissed this run are dropped before drawing.
    fn banners(&self) -> Vec<BannerItem> {
        let snapshot = self.state.snapshot.as_ref();
        let pause_text = snapshot
            .and_then(|s| s.report.as_ref())
            .and_then(|r| r.pause.as_ref())
            .map(|pause| pause_text(pause.until.with_timezone(&Local), Local::now(), &pause.limit_type));
        let alerts: &[crate::balance::Alert] = snapshot.map_or(&[], |s| s.alerts.as_slice());
        let mut items = banner_items(&BannerInput {
            quit_waiting: self.control.quit_waiting(),
            routing_names: &self.routing_names,
            locked_vault_open: self.state.locked_vault_open,
            worker_gone: self.state.worker_gone,
            pause_text,
            week_banner: self
                .limits
                .view()
                .and_then(|v| week_banner(v, self.limits.dismissed, chrono::Utc::now().timestamp())),
            scan_error: snapshot.and_then(|s| s.scan_error.as_deref()),
            settings_error: snapshot.and_then(|s| s.settings_error.as_deref()),
            settings_path: self.state.settings_path.as_deref(),
            alerts,
            notice: self.state.notice.as_ref(),
            notice_expires: self.state.notice_expires(),
        });
        items.retain(|item| item.dismiss_key.as_deref().is_none_or(|k| !self.dismissed_banners.contains(k)));
        items
    }

    /// Opens, switches or closes the detail area and queues the matching window change.
    fn set_detail(&mut self, new: Option<DetailKind>) {
        if new == self.detail {
            return;
        }
        self.detail = new;
        self.detail_view.rows_expanded = false;
        if let Some(kind) = new {
            self.detail_view.tab = effective_tab(kind, self.detail_view.tab);
        }
    }

    /// Whether the FreeLLM tile offers the installation: nothing found on this PC and no own
    /// address set (an own address means an own server). Looked up every few seconds, so the tile
    /// turns into the start button by itself once the setup is through.
    fn freellm_is_missing(&mut self, ctx: &egui::Context) -> bool {
        const EVERY: Duration = Duration::from_secs(3);
        if self.freellm_missing.1.is_none_or(|at| at.elapsed() >= EVERY) {
            self.freellm_missing = (!crate::freellm::installed_here(), Some(Instant::now()));
        }
        let missing = self.freellm_missing.0 && self.state.settings.freellm_url.is_none();
        if missing {
            ctx.request_repaint_after(EVERY);
        }
        missing
    }

    /// Esc closes the topmost layer: confirm dialog, drawer, detail. A focused text field keeps its Esc.
    fn handle_escape(&mut self, ctx: &egui::Context) {
        let esc = ctx.input(|i| i.key_pressed(egui::Key::Escape));
        if !esc_may_close(esc, self.text_focused_last_frame, ctx.egui_wants_keyboard_input()) {
            return;
        }
        // The installer dialog is drawn last, so it is the topmost layer.
        if self.installer.is_open() {
            self.installer.cancel();
            return;
        }
        match esc_target(
            self.plaintext_confirm_open,
            self.update.confirm_is_open(),
            self.state.confirm.is_some(),
            self.drawer_open,
            self.detail.is_some(),
        ) {
            EscTarget::PlaintextConfirm => self.plaintext_confirm_open = false,
            EscTarget::UpdateConfirm => self.update.cancel_confirm(),
            EscTarget::Confirm => self.state.confirm = None,
            EscTarget::Drawer => self.drawer_open = false,
            EscTarget::Detail => self.set_detail(None),
            EscTarget::Nothing => {}
        }
    }

    /// Notices when the user chose a window height (see `judge_resize`).
    fn track_window_size(&mut self, ctx: &egui::Context) {
        note_scale(&mut self.scale, ctx);
        if ctx.input(|i| i.viewport().minimized.unwrap_or(false)) {
            return;
        }
        let Some(rect) = ctx.input(|i| i.viewport().inner_rect) else { return };
        let actual = rect.size();
        let Some(requested) = self.last_requested else {
            self.last_requested = Some(actual);
            return;
        };
        let young = self.requested_at.is_some_and(|at| at.elapsed() < RESIZE_SETTLE);
        let scaled = self.scale.and_then(|(_, at)| at).is_some_and(|at| at.elapsed() < RESIZE_SETTLE);
        if self.user_resized && !young && resumes_auto(self.auto_height, actual.y) {
            self.user_resized = false;
            self.last_requested = Some(actual);
            return;
        }
        let before = self.size_before_request.map(|s| s.y);
        match judge_resize(actual.y, requested.y, before, young, is_maximized(ctx), scaled) {
            Resize::Keep => {}
            Resize::Adopt => self.last_requested = Some(actual),
            Resize::User => {
                if !self.user_resized {
                    self.auto_height = Some(requested.y);
                }
                self.user_resized = true;
                self.last_requested = Some(actual);
            }
        }
    }

    fn request_height(&mut self, ctx: &egui::Context, current: egui::Vec2, height: f32) {
        let size = egui::vec2(current.x, height);
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
        self.size_before_request = Some(current);
        self.last_requested = Some(size);
        self.requested_at = Some(Instant::now());
    }

    /// Makes the window as high as its content, within the work area. Not while the user has set a
    /// height of their own, not before the figures are there and not while a detail is animating.
    fn fit_window(&mut self, ctx: &egui::Context, content_height: f32, scroll_height: f32) {
        let animating = self.detail_openness > 0.0 && self.detail_openness < 1.0;
        let ready = self.state.snapshot.as_ref().is_some_and(|s| s.report.is_some());
        if self.user_resized || animating || !ready || is_maximized(ctx) {
            return;
        }
        if let Some(left) = self.requested_at.and_then(|at| RESIZE_SETTLE.checked_sub(at.elapsed())) {
            ctx.request_repaint_after(left);
            return;
        }
        let Some(rect) = ctx.input(|i| i.viewport().inner_rect) else { return };
        let (size, current) = (rect.size(), rect.height());
        let (monitor, top, chrome) = ctx.input(|i| {
            let v = i.viewport();
            let chrome = v.outer_rect.map(|o| (o.height() - current).max(0.0));
            (v.monitor_size.map(|m| m.y), v.outer_rect.map(|o| o.min.y), chrome)
        });
        let mut needed = current - scroll_height + content_height;
        // The settings drawer is a long list: give it at least the start height.
        if self.drawer_open {
            needed = needed.max(START_HEIGHT);
        }
        if let Some(height) = fit_height(current, needed, grow_cap(monitor, chrome.unwrap_or(0.0), top)) {
            self.request_height(ctx, size, height);
        }
    }

    fn draw(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        ui.spacing_mut().item_spacing.y = 10.0;
        let paused = self.state.snapshot.as_ref().and_then(|s| s.report.as_ref()).is_some_and(|r| r.pause.is_some());
        let mut missing = self.freellm_is_missing(ctx).then(cockpit::FreeLlmMissing::default);
        if let Some(mode) = cockpit::mode_card_ui(
            ui,
            mode_card_for(
                        self.state.mode,
                        !self.routing_names.is_empty(),
                        self.state.mode_detected,
                        self.state.mode_mixed,
                    ),
            cockpit::highlighted(self.state.mode, paused),
            self.state.mode != ModeDisplay::Closed,
            self.state.launching,
            self.update.start_block_reason().as_deref(),
            missing.as_mut(),
        ) {
            self.handle_mode_click(ctx, mode);
        }
        if missing.is_some_and(|m| m.install) {
            self.installer.ask(freellm_dialog::repaint(ctx));
        }
        self.refresh_vaults(ctx);
        let open = vault_table::open_names(&self.table_vaults, self.state.running == Some(true));
        if !open.is_empty() {
            let text = tr_args("cockpit.open_vaults", &[("names", &open.join(", "))]);
            ui.add(egui::Label::new(RichText::new(text).small().color(theme::palette::OK_GREEN)).wrap());
        }
        self.claude.draw(ui, &mut self.applog);

        let open = self.detail.is_some();
        let t = ctx.animate_bool_with_time(egui::Id::unique("detail-open"), open, 0.18);
        self.detail_openness = t;
        if open {
            self.detail_shown = self.detail;
        } else if t <= 0.0 {
            self.detail_shown = None;
        }

        let api = self.state.snapshot.as_ref().and_then(|s| s.api.as_ref());
        let api = api_card(self.state.admin_key_stored, self.state.admin_key_undecryptable, api);
        let api_note = cockpit::api_note(&api);
        let mut clicked = None;
        let mut area_out = None;
        match self.state.snapshot.as_ref() {
            None => {
                ui.label(tr("ui.reading_logs"));
            }
            Some(snapshot) => match &snapshot.report {
                None => cockpit::scan_progress(ui, snapshot.scanned_files, snapshot.total_files),
                Some(report) => {
                    let balance = snapshot.balance.as_ref();
                    let balance_view = balance_card(balance, &self.state.settings);
                    let balance_error = balance.filter(|b| b.cost_deducted).and_then(|b| b.error.as_ref());
                    let issue = balance_error.is_some()
                        || matches!(&balance_view, BalanceCard::Estimate { note: Some(_), .. });
                    let now = chrono::Utc::now();
                    let bars = limit_bars::card_bars(self.limits.view(), report.pause.as_ref(), now.timestamp());
                    let pause = report.pause.as_ref().map(|p| {
                        pause_text(p.until.with_timezone(&Local), Local::now(), &p.limit_type)
                    });
                    if cockpit::limits_card(ui, &bars, pause.as_deref(), self.detail == Some(DetailKind::Max)).clicked() {
                        clicked = Some(DetailKind::Max);
                    }
                    let data = DetailData {
                        report,
                        balance: &balance_view,
                        balance_error,
                        api_note: api_note.as_deref(),
                        limits: self.limits.view(),
                        limits_api: self.limits.api_state(),
                    };
                    // The Max details belong to the card above, the others to the tiles below.
                    if self.detail_shown == Some(DetailKind::Max) {
                        let view = &mut self.detail_view;
                        area_out = animated_area(ui, egui::Id::unique("detail-area"), t, |ui| {
                            details::show(ui, DetailKind::Max, &data, view)
                        });
                    }
                    let figures = cockpit::figures(report, &balance_view, issue, Local::now().date_naive());
                    clicked = cockpit::figure_cards(ui, &figures, self.detail).or(clicked);
                    if let Some(kind) = self.detail_shown.filter(|k| *k != DetailKind::Max) {
                        let view = &mut self.detail_view;
                        area_out = animated_area(ui, egui::Id::unique("detail-area"), t, |ui| {
                            details::show(ui, kind, &data, view)
                        });
                    }
                }
            },
        }
        if let Some(kind) = clicked {
            self.set_detail(toggle_detail(self.detail, kind));
        }
        if area_out.is_some_and(|out| out.open_drawer) {
            self.open_drawer(ctx, Some(Section::Balance));
        }

        self.draw_vault_table(ui);

        cockpit::api_line(ui, &api);
        if let Some(snapshot) = self.state.snapshot.as_ref().filter(|s| s.report.is_some()) {
            let text = cockpit::footer_text(snapshot.updated, Local::now());
            ui.vertical_centered(|ui| {
                ui.add(egui::Label::new(RichText::new(text).small().color(MUTED)).wrap())
                    .on_hover_text(tr_args("ui.status_line_tip", &[("prices", &self.prices_as_of)]));
            });
        }
        let launch_running = self.launch_running();
        self.update.draw_hint(ui, launch_running);
    }

    fn draw_vault_table(&mut self, ui: &mut egui::Ui) {
        let Some(report) = self.state.snapshot.as_ref().and_then(|s| s.report.as_ref()) else { return };
        if self.table_vaults.len() < 2 {
            return;
        }
        let folders: Vec<PathBuf> = self.table_vaults.iter().map(|v| v.path.clone()).collect();
        let rows = crate::vault_stats::rows(report, &folders, &self.detected.scan().cli_folders);
        let lines = vault_table::lines(&self.table_vaults, self.state.running == Some(true), rows);
        vault_table::draw(ui, &lines);
    }

    fn draw_confirm(&mut self, ctx: &egui::Context) {
        let Some(pending) = self.state.confirm else { return };
        let (mode, kind, customer_confirmed) = (pending.mode, pending.kind, pending.customer_confirmed);
        let (title, body, yes) = match kind {
            ConfirmKind::Close => ("confirm.close.title", "confirm.close.body", "confirm.close.yes"),
            ConfirmKind::FreeLlmWarning => ("freellm.warning.title", "freellm.warning.body", "freellm.warning.yes"),
            ConfirmKind::CustomerData => ("vault.confirm.title", "vault.confirm.body", "vault.confirm.yes"),
            ConfirmKind::FreeLlmInstall => ("freellm.install.title", "freellm.install.body", "freellm.install.yes"),
        };
        let mut answer: Option<bool> = None;
        egui::Modal::new(egui::Id::unique("confirm-dialog")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading(tr(title));
            ui.label(tr(body));
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button(tr(yes)).clicked() {
                    answer = Some(true);
                }
                if ui.button(tr("button.cancel")).clicked() {
                    answer = Some(false);
                }
            });
        });
        match answer {
            Some(true) => {
                self.state.confirm = None;
                match kind {
                    ConfirmKind::Close => self.start_launch(ctx, mode, true, customer_confirmed),
                    ConfirmKind::FreeLlmWarning => {
                        self.state.freellm_warned = true;
                        self.start_launch(ctx, mode, false, false);
                    }
                    ConfirmKind::CustomerData => self.start_launch(ctx, mode, false, true),
                    ConfirmKind::FreeLlmInstall => self.installer.ask(freellm_dialog::repaint(ctx)),
                }
            }
            Some(false) => self.state.confirm = None,
            None => {}
        }
    }
}

// ---- startup -------------------------------------------------------------------------------------

/// The smallest window, in points.
const MIN_SIZE: egui::Vec2 = egui::vec2(420.0, crate::view::MIN_HEIGHT);

/// Keeps the scale of the last change. The system holds the minimum size in pixels, so it is sent
/// again then; otherwise it would clamp a smaller request, which reads like a resize by the user.
fn note_scale(seen: &mut Option<(f32, Option<Instant>)>, ctx: &egui::Context) {
    let scale = ctx.pixels_per_point();
    match *seen {
        None => *seen = Some((scale, None)),
        Some((old, _)) if old != scale => {
            *seen = Some((scale, Some(Instant::now())));
            ctx.send_viewport_cmd(egui::ViewportCommand::MinInnerSize(MIN_SIZE));
        }
        Some(_) => {}
    }
}

/// The checker for Claude Code. Not part of `new`: it looks into the user's home and asks the network.
fn start_claude(ctx: egui::Context) -> (ClaudeHandle, Receiver<ClaudeEvent>) {
    let cli = Arc::new(WindowsCli { home: crate::paths::abs_env(&real_env, "USERPROFILE") });
    let checker = Checker::new(
        Arc::new(UreqHttp::new()),
        cli,
        crate::settings::default_path().ok(),
        claude_paths(&real_env).map(|p| p.settings),
    );
    spawn_claude(checker, move || ctx.request_repaint())
}

fn data_dir() -> PathBuf {
    crate::data_dir::data_dir_or_temp()
}

/// Opens the window and the tray icon and runs until "Quit".
pub fn run() -> eframe::Result {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon.png"))
        .expect("embedded icon is a valid PNG");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Cerberus Usage")
            .with_inner_size([480.0, START_HEIGHT])
            .with_min_inner_size(MIN_SIZE)
            .with_icon(icon.clone()),
        ..Default::default()
    };
    eframe::run_native(
        "Cerberus Usage",
        options,
        Box::new(move |cc| {
            let mut app = CerberusApp::new(cc, &icon);
            app.start_limits(cc.egui_ctx.clone());
            let (control, ctx) = (app.control.clone(), cc.egui_ctx.clone());
            let asked = app.show_asked.clone();
            crate::single_instance::listen(crate::single_instance::APP_SHOW_EVENT, move || {
                asked.store(true, Ordering::SeqCst);
                control.show(&ctx);
            });
            crate::single_instance::finished_loading(crate::single_instance::APP_LOADING_EVENT);
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cards::{update_settings, with_limits};
    use std::cell::RefCell;

    #[test]
    fn detection_fills_the_unknown_and_only_moves_towards_cost() {
        use ModeDisplay as M;
        let with = |base, d| with_detection(base, d);
        assert_eq!(with(M::Unknown, Some(Detected::Max)), (M::Max, true));
        assert_eq!(with(M::Unknown, Some(Detected::ApiKey)), (M::ApiKey, true));
        assert_eq!(with(M::Unknown, Some(Detected::Unverified)), (M::Unknown, false));
        assert_eq!(with(M::Unknown, None), (M::Unknown, false));
        assert_eq!(with(M::Max, Some(Detected::ApiKey)), (M::ApiKey, true));
        assert_eq!(with(M::Max, Some(Detected::FreeLlm)), (M::FreeLlm, true));
        assert_eq!(with(M::Max, Some(Detected::Unknown)), (M::Unknown, false));
        assert_eq!(with(M::Max, Some(Detected::Unverified)), (M::Max, false));
        assert_eq!(with(M::ApiKey, Some(Detected::Max)), (M::ApiKey, false));
        assert_eq!(with(M::FreeLlm, Some(Detected::Max)), (M::FreeLlm, false));
        assert_eq!(with(M::Closed, Some(Detected::ApiKey)), (M::Closed, false));
    }

    #[test]
    fn max_asks_for_the_limits_by_itself_unless_switched_off() {
        use LimitsChoice::{Always, Auto, Off};
        let mut auto = AutoLimits::default();
        // (saved choice, readable, mode) -> (ask, keep showing)
        assert_eq!(auto.decide(Auto, true, ModeDisplay::ApiKey), (false, false));
        assert_eq!(auto.decide(Auto, false, ModeDisplay::Max), (false, false), "unreadable settings");
        assert_eq!(auto.decide(Off, true, ModeDisplay::Max), (false, false));
        assert_eq!(auto.decide(Auto, true, ModeDisplay::Max), (true, true));
        for mode in [ModeDisplay::Closed, ModeDisplay::ApiKey, ModeDisplay::FreeLlm, ModeDisplay::Unknown] {
            assert_eq!(auto.decide(Auto, true, mode), (false, true), "{mode:?}");
        }
        assert_eq!(auto.decide(Always, true, ModeDisplay::ApiKey), (true, true));
    }

    #[test]
    fn switched_off_wins_while_it_could_not_be_saved() {
        use LimitsChoice::{Always, Auto, Off};
        let mut auto = AutoLimits::default();
        auto.chose(Off);
        // The file still says "always" or nothing, because the save failed.
        for (saved, readable) in [(Always, true), (Always, false), (Auto, true)] {
            assert_eq!(auto.decide(saved, readable, ModeDisplay::Max), (false, false), "{saved:?} {readable}");
        }
        // Choosing something else counts only once it is saved.
        auto.chose(Always);
        assert_eq!(auto.decide(Always, true, ModeDisplay::Max), (false, false));
        auto.saved(Auto);
        assert_eq!(auto.decide(Auto, true, ModeDisplay::Max), (true, true));
    }

    #[test]
    fn a_vanished_settings_file_does_not_count_as_readable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut s = AppState::new();
        s.settings_path = Some(path.clone());
        assert!(!s.settings_readable, "nothing read yet");
        s.reload_settings();
        assert!(s.settings_readable, "a fresh install has no file");
        std::fs::write(&path, "{}").unwrap();
        s.reload_settings();
        assert!(s.settings_readable);
        std::fs::write(&path, "{ broken").unwrap();
        s.reload_settings();
        assert!(!s.settings_readable);
        std::fs::remove_file(&path).unwrap();
        s.reload_settings();
        assert!(!s.settings_readable, "a saved \"off\" may be gone with the file");
    }

    #[test]
    fn remembering_the_vault_keeps_what_was_saved_during_the_launch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let during = Settings { limits_api_off: true, ..Settings::default() };
        crate::settings::save(&path, &during).unwrap();
        remember_vault(&path, "C:/vault".into());
        let now = crate::settings::load(&path).0;
        assert!(now.limits_api_off);
        assert_eq!(now.last_started_vault.as_deref(), Some("C:/vault"));
    }

    #[test]
    fn the_vault_manager_is_not_remembered_as_a_vault() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        remember_vault(&path, "C:/vault".into());
        remember_vault(&path, crate::vaults::CHOOSE_VAULT.into());
        assert_eq!(crate::settings::load(&path).0.last_started_vault.as_deref(), Some("C:/vault"));
    }

    #[test]
    fn the_shown_plan_keeps_the_last_one_unless_plans_differ() {
        use crate::detect::Plan;
        let scan = |plan, plans_differ| crate::detector::Scan { plan, plans_differ, ..Default::default() };
        assert_eq!(shown_plan(&scan(Some(Plan::Pro), false), Some("Max")), Some(Plan::Pro));
        assert_eq!(shown_plan(&scan(None, false), Some("Max")), Some(Plan::Max));
        assert_eq!(shown_plan(&scan(None, false), None), None);
        assert_eq!(shown_plan(&scan(None, true), Some("Max")), None);
    }

    #[test]
    fn a_new_start_drops_the_scan() {
        let found = Found::default();
        let scan = crate::detector::Scan { plan: Some(crate::detect::Plan::Pro), ..Default::default() };
        assert!(found.publish_scan(found.epoch(), scan.clone()));
        assert!(!found.publish_scan(found.epoch(), scan.clone()));
        let before = found.epoch();
        found.started();
        assert_eq!(found.scan(), Default::default());
        assert!(!found.publish_scan(before, scan));
    }

    #[test]
    fn a_new_start_drops_what_was_detected_before() {
        let mut s = AppState::new();
        let now = Instant::now();
        s.apply_running(true, now);
        s.apply_detected(Some((Detected::ApiKey, true)));
        assert_eq!((s.mode, s.mode_detected, s.mode_mixed), (ModeDisplay::ApiKey, true, true));
        s.apply_started(Mode::Max, now);
        assert_eq!((s.mode, s.mode_detected, s.mode_mixed), (ModeDisplay::Max, false, false));
    }

    #[test]
    fn an_answer_from_before_a_start_is_dropped() {
        let found = Found::default();
        let before = found.epoch();
        assert!(found.publish(before, detected_code(Some((Detected::ApiKey, false)))));
        found.started();
        assert_eq!(found.answer(), None);
        assert!(!found.publish(before, detected_code(Some((Detected::ApiKey, false)))));
        assert_eq!(found.answer(), None);
        assert!(found.publish(found.epoch(), detected_code(Some((Detected::Max, false)))));
    }

    #[test]
    fn the_detector_byte_round_trips() {
        assert_eq!(detected_answer(detected_code(None)), None);
        for d in DETECTED {
            for mixed in [false, true] {
                assert_eq!(detected_answer(detected_code(Some((d, mixed)))), Some((d, mixed)));
            }
        }
    }

    #[test]
    fn mode_unknown_if_running_but_not_started_by_app() {
        assert_eq!(mode_display(None, true, false), ModeDisplay::Unknown);
    }

    #[test]
    fn mode_closed_when_not_running() {
        assert_eq!(mode_display(None, false, false), ModeDisplay::Closed);
        assert_eq!(mode_display(Some(Mode::Max), false, false), ModeDisplay::Closed);
    }

    #[test]
    fn mode_matches_when_started_by_app() {
        assert_eq!(mode_display(Some(Mode::Max), true, false), ModeDisplay::Max);
        assert_eq!(mode_display(Some(Mode::ApiKey), true, false), ModeDisplay::ApiKey);
    }

    #[test]
    fn mode_display_shows_freellm_after_restart_while_window_open() {
        // The app restarted (no `started_by_app`) while Obsidian is running and the shared
        // tracker says a FreeLLM window is still open: show FreeLlm, not Unknown.
        assert_eq!(mode_display(None, true, true), ModeDisplay::FreeLlm);
        // Not running at all: Closed wins regardless of the FreeLLM window flag.
        assert_eq!(mode_display(None, false, true), ModeDisplay::Closed);
        // Running, but no FreeLLM window open and never started by this app: Unknown.
        assert_eq!(mode_display(None, true, false), ModeDisplay::Unknown);
        // Started by app always wins, even when free_window_open is also true.
        assert_eq!(mode_display(Some(Mode::Max), true, true), ModeDisplay::Max);
    }

    #[test]
    fn started_mode_is_shown_and_survives_a_missed_process_check() {
        let t0 = Instant::now();
        let mut s = AppState::new();
        s.apply_outcome(Mode::ApiKey, LaunchOutcome::Started, t0);
        assert_eq!(s.mode, ModeDisplay::ApiKey);
        // Obsidian not yet in the process list right after the start: ignored.
        s.apply_running(false, t0 + Duration::from_secs(2));
        assert_eq!(s.mode, ModeDisplay::ApiKey);
        // Later a real close is honoured and the mode is forgotten.
        s.apply_running(false, t0 + START_GRACE + Duration::from_secs(1));
        assert_eq!(s.mode, ModeDisplay::Closed);
        s.apply_running(true, t0 + START_GRACE + Duration::from_secs(10));
        assert_eq!(s.mode, ModeDisplay::Unknown);
    }

    #[test]
    fn running_obsidian_without_app_start_is_unknown() {
        let mut s = AppState::new();
        s.apply_running(true, Instant::now());
        assert_eq!(s.mode, ModeDisplay::Unknown);
    }

    #[test]
    fn needs_confirmation_opens_dialog_and_failures_set_error_notice() {
        let now = Instant::now();
        let mut s = AppState::new();
        s.apply_running(false, now);
        s.launching = Some((Mode::Max, false));
        s.apply_outcome(Mode::Max, LaunchOutcome::NeedsConfirmation, now);
        assert_eq!(s.confirm, Some(PendingConfirm { mode: Mode::Max, kind: ConfirmKind::Close, customer_confirmed: false }));
        assert!(s.launching.is_none() && s.notice.is_none());

        s.apply_outcome(Mode::ApiKey, LaunchOutcome::MissingKey, now);
        assert_eq!(s.notice.as_ref().unwrap().kind, NoticeKind::Error);
        assert_eq!(s.mode, ModeDisplay::Closed);
    }

    #[test]
    fn needs_freellm_warning_once_per_run() {
        assert!(needs_freellm_warning(false));
        assert!(!needs_freellm_warning(true));
    }

    #[test]
    fn apply_outcome_customer_confirmation_sets_pending_with_flag() {
        let now = Instant::now();
        let mut s = AppState::new();
        s.apply_outcome(Mode::FreeLlm, LaunchOutcome::NeedsCustomerConfirmation, now);
        assert_eq!(
            s.confirm,
            Some(PendingConfirm { mode: Mode::FreeLlm, kind: ConfirmKind::CustomerData, customer_confirmed: false })
        );
        assert!(s.launching.is_none() && s.notice.is_none(), "handled by a dialog, not a toast");
    }

    #[test]
    fn apply_outcome_needs_confirmation_keeps_customer_confirmed() {
        let now = Instant::now();
        let mut s = AppState::new();
        // The attempt that just finished had already confirmed the customer-data gate (set by
        // `start_launch`); `NeedsConfirmation` must carry that forward instead of resetting it.
        s.pending_customer_confirmed = true;
        s.apply_outcome(Mode::FreeLlm, LaunchOutcome::NeedsConfirmation, now);
        assert_eq!(
            s.confirm,
            Some(PendingConfirm { mode: Mode::FreeLlm, kind: ConfirmKind::Close, customer_confirmed: true })
        );
    }

    #[test]
    fn apply_outcome_freellm_not_installed_offers_the_website() {
        let now = Instant::now();
        let mut s = AppState::new();
        s.apply_outcome(Mode::FreeLlm, LaunchOutcome::FreeLlmNotInstalled, now);
        assert_eq!(
            s.confirm,
            Some(PendingConfirm { mode: Mode::FreeLlm, kind: ConfirmKind::FreeLlmInstall, customer_confirmed: false })
        );
        assert!(s.notice.is_none(), "handled by a dialog, not a toast");
        for lang in ["de", "en"] {
            crate::i18n::with_language(lang, || {
                for key in ["freellm.install.title", "freellm.install.body", "freellm.install.yes"] {
                    assert_ne!(crate::i18n::tr(key), key, "{lang}: {key}");
                }
            });
        }
    }

    #[test]
    fn apply_outcome_vault_blocked_sets_error_notice() {
        let now = Instant::now();
        let mut s = AppState::new();
        s.apply_outcome(Mode::FreeLlm, LaunchOutcome::VaultBlocked, now);
        assert!(s.confirm.is_none());
        let notice = s.notice.as_ref().unwrap();
        assert_eq!(notice.kind, NoticeKind::Error);
        assert!(!notice.text.is_empty());
    }

    #[test]
    fn esc_cancels_every_confirm_kind() {
        // `handle_escape`'s `EscTarget::Confirm => self.state.confirm = None` arm has no branch on
        // `kind` at all: it clears whatever `PendingConfirm` is open, unconditionally. This drives
        // that through the real `AppState.confirm` field for each kind in turn (not just a bare
        // bool fed into `esc_target`), so a future kind that *should* behave differently on Esc
        // would have to change this test, not just `esc_target`'s signature.
        for kind in [
            ConfirmKind::Close,
            ConfirmKind::FreeLlmWarning,
            ConfirmKind::CustomerData,
            ConfirmKind::FreeLlmInstall,
        ] {
            let mut s = AppState::new();
            s.confirm = Some(PendingConfirm { mode: Mode::FreeLlm, kind, customer_confirmed: false });
            assert_eq!(
                esc_target(false, false, s.confirm.is_some(), false, false),
                EscTarget::Confirm,
                "{kind:?}: an open confirm dialog of this kind must be the Esc target"
            );
            // Mirrors `handle_escape`'s own `EscTarget::Confirm` arm exactly.
            s.confirm = None;
            assert!(s.confirm.is_none(), "{kind:?}: Esc must clear the dialog regardless of its kind");
        }
    }

    #[test]
    fn spawn_inputs_pick_key_slot_per_mode() {
        assert_eq!(key_slot_for(Mode::Max), None);
        assert_eq!(key_slot_for(Mode::ApiKey), Some(Slot::ApiKey));
        assert_eq!(key_slot_for(Mode::FreeLlm), Some(Slot::FreeLlmKey));
    }

    #[test]
    fn failed_process_check_keeps_the_last_answer() {
        assert_eq!(poll_answer(Ok(true), None), Some(true));
        assert_eq!(poll_answer(Ok(false), Some(true)), Some(false));
        let err = || Err(std::io::Error::other("blocked"));
        assert_eq!(poll_answer(err(), Some(true)), Some(true), "no forgetting the mode on one failed check");
        assert_eq!(poll_answer(err(), Some(false)), Some(false));
        assert_eq!(poll_answer(err(), None), None);
    }

    #[test]
    fn no_answer_from_the_process_check_is_unknown_not_closed() {
        let now = Instant::now();
        let err = || Err(std::io::Error::other("blocked"));
        let mut s = AppState::new();
        assert_eq!(s.mode, ModeDisplay::Unknown, "before the first poll");
        // The check keeps failing, or the image name is unknown (nothing was stored at all).
        for _ in 0..3 {
            let answer = poll_answer(err(), None);
            s.apply_answer(proc_answer(proc_code(answer)), now);
            assert_eq!(s.mode, ModeDisplay::Unknown);
        }
        s.apply_answer(proc_answer(PROC_UNKNOWN), now);
        assert_eq!(s.mode, ModeDisplay::Unknown);
        // The first real answer decides.
        let answer = poll_answer(Ok(false), None);
        s.apply_answer(proc_answer(proc_code(answer)), now);
        assert_eq!(s.mode, ModeDisplay::Closed);
        // A later failed check keeps that answer (v1 C2 behaviour).
        let answer = poll_answer(err(), answer);
        s.apply_answer(proc_answer(proc_code(answer)), now);
        assert_eq!(s.mode, ModeDisplay::Closed);
        let running = poll_answer(Ok(true), answer);
        s.apply_answer(proc_answer(proc_code(running)), now);
        assert_eq!(s.mode, ModeDisplay::Unknown, "running, not started by the app");
        let answer = poll_answer(err(), running);
        s.apply_answer(proc_answer(proc_code(answer)), now);
        assert_eq!(s.mode, ModeDisplay::Unknown);
    }

    #[test]
    fn process_state_code_round_trips() {
        for a in [None, Some(true), Some(false)] {
            assert_eq!(proc_answer(proc_code(a)), a);
        }
        assert_eq!(proc_answer(99), None);
    }

    #[test]
    fn started_notice_goes_after_eight_seconds() {
        let t0 = Instant::now();
        let mut s = AppState::new();
        s.apply_outcome(Mode::Max, LaunchOutcome::Started, t0);
        assert!(s.notice.is_some() && s.notice_expires());
        s.tick_notice(t0 + STARTED_NOTICE_TTL - Duration::from_millis(1));
        assert!(s.notice.is_some());
        s.tick_notice(t0 + STARTED_NOTICE_TTL);
        assert!(s.notice.is_none() && !s.notice_expires());
    }

    #[test]
    fn started_notice_goes_when_the_running_state_changes() {
        let t0 = Instant::now();
        let mut s = AppState::new();
        s.apply_outcome(Mode::Max, LaunchOutcome::Started, t0);
        // Same state as the notice describes: it stays.
        s.apply_running(true, t0 + Duration::from_secs(2));
        assert!(s.notice.is_some());
        // Inside the start grace a "closed" answer is ignored, so the notice stays too.
        s.apply_running(false, t0 + Duration::from_secs(3));
        assert!(s.notice.is_some());
        // Obsidian really closed: the notice goes at once, well before the 8 s are up.
        s.apply_running(false, t0 + START_GRACE + Duration::from_secs(1));
        assert!(s.notice.is_none());
    }

    #[test]
    fn other_notices_stay_until_closed_or_the_next_launch() {
        let t0 = Instant::now();
        let mut s = AppState::new();
        s.apply_running(true, t0);
        s.apply_outcome(Mode::ApiKey, LaunchOutcome::MissingKey, t0);
        assert!(s.notice.is_some() && !s.notice_expires());
        // Neither time nor a changed running state removes an error or an info note.
        s.tick_notice(t0 + Duration::from_secs(3600));
        s.apply_running(false, t0 + Duration::from_secs(3600));
        assert!(s.notice.is_some());
        s.dismiss_notice();
        assert!(s.notice.is_none());
        s.show_state_note_once(Some("alte Datei zur Seite gelegt"));
        s.tick_notice(t0 + Duration::from_secs(7200));
        assert!(s.notice.is_some() && !s.notice_expires());
    }

    #[test]
    fn a_new_notice_cancels_the_timer_of_the_old_one() {
        let t0 = Instant::now();
        let mut s = AppState::new();
        s.apply_outcome(Mode::Max, LaunchOutcome::Started, t0);
        s.apply_outcome(Mode::Max, LaunchOutcome::MissingKey, t0 + Duration::from_secs(1));
        s.tick_notice(t0 + STARTED_NOTICE_TTL + Duration::from_secs(1));
        assert!(s.notice.is_some(), "the error must not vanish with the old timer");
    }

    #[test]
    fn lost_launch_thread_releases_the_buttons_with_an_error() {
        let mut s = AppState::new();
        s.launching = Some((Mode::Max, true));
        s.apply_launch_lost();
        assert!(s.launching.is_none());
        let n = s.notice.unwrap();
        assert_eq!(n.kind, NoticeKind::Error);
        assert!(n.text.contains("unerwartet"));
    }

    #[test]
    fn state_note_is_shown_exactly_once() {
        let mut s = AppState::new();
        s.show_state_note_once(None);
        assert!(s.notice.is_none());
        s.show_state_note_once(Some("alte Datei zur Seite gelegt"));
        assert_eq!(s.notice.as_ref().unwrap().text, "alte Datei zur Seite gelegt");
        s.notice = None;
        s.show_state_note_once(Some("alte Datei zur Seite gelegt"));
        assert!(s.notice.is_none(), "dismissed notes do not come back with every snapshot");
    }

    #[test]
    fn an_existing_notice_is_not_replaced_by_the_state_note() {
        let mut s = AppState::new();
        s.set_notice(Some(Notice { kind: NoticeKind::Error, text: "Umzug nicht gelungen, Key geht nicht verloren".to_string() }));
        s.show_state_note_once(Some("alte Datei zur Seite gelegt"));
        assert_eq!(s.notice.as_ref().unwrap().text, "Umzug nicht gelungen, Key geht nicht verloren");
        assert_eq!(s.notice.as_ref().unwrap().kind, NoticeKind::Error);
        // The note was not used up: it shows once the notice is gone.
        s.dismiss_notice();
        s.show_state_note_once(Some("alte Datei zur Seite gelegt"));
        assert_eq!(s.notice.as_ref().unwrap().text, "alte Datei zur Seite gelegt");
    }

    #[test]
    fn key_flags_follow_the_store_after_each_action() {
        use std::cell::RefCell;
        struct Scripted(RefCell<Result<Option<String>, SecretError>>);
        impl SecretStore for Scripted {
            fn get(&self, _s: Slot) -> Result<Option<String>, SecretError> {
                self.0.borrow().clone()
            }
            fn set(&self, _s: Slot, _v: &str) -> Result<(), SecretError> {
                Ok(())
            }
            fn delete(&self, _s: Slot) -> Result<(), SecretError> {
                Ok(())
            }
        }
        let store = Scripted(RefCell::new(Err(SecretError::NotDecryptable)));
        let mut s = AppState::new();
        s.refresh_keys(&store);
        assert!(s.key_undecryptable && s.admin_key_undecryptable);
        assert_eq!(s.key_stored, None);
        // A new key was saved: the amber message must go.
        *store.0.borrow_mut() = Ok(Some("x".to_string()));
        s.refresh_keys(&store);
        assert!(!s.key_undecryptable && !s.admin_key_undecryptable);
        assert_eq!(s.key_stored, Some(true));
        // Deleted.
        *store.0.borrow_mut() = Ok(None);
        s.refresh_keys(&store);
        assert_eq!((s.key_stored, s.admin_key_stored), (Some(false), Some(false)));
    }

    #[test]
    fn key_flags_are_read_again_only_when_the_settings_problem_changes() {
        use std::cell::Cell;
        struct Counting(Cell<u32>, Cell<bool>);
        impl SecretStore for Counting {
            fn get(&self, _s: Slot) -> Result<Option<String>, SecretError> {
                self.0.set(self.0.get() + 1);
                if self.1.get() { Err(SecretError::ConfigUnreadable) } else { Ok(Some("x".to_string())) }
            }
            fn set(&self, _s: Slot, _v: &str) -> Result<(), SecretError> {
                Ok(())
            }
            fn delete(&self, _s: Slot) -> Result<(), SecretError> {
                Ok(())
            }
        }
        let store = Counting(Cell::new(0), Cell::new(false));
        let mut s = AppState::new();
        // Snapshots without a problem: nothing to read, however many arrive.
        for _ in 0..5 {
            assert!(!s.refresh_keys_if_settings_error_changed(None, &store));
        }
        assert_eq!(store.0.get(), 0);
        // The file breaks: one read of all three slots, then quiet while the same problem stays.
        store.1.set(true);
        assert!(s.refresh_keys_if_settings_error_changed(Some("kaputt"), &store));
        assert_eq!((s.key_stored, s.admin_key_stored, s.freellm_key_stored), (None, None, None));
        let reads = store.0.get();
        assert_eq!(reads, 3);
        for _ in 0..5 {
            assert!(!s.refresh_keys_if_settings_error_changed(Some("kaputt"), &store));
        }
        assert_eq!(store.0.get(), reads);
        // The file is repaired: the flags follow at once, without a restart.
        store.1.set(false);
        assert!(s.refresh_keys_if_settings_error_changed(None, &store));
        assert_eq!((s.key_stored, s.admin_key_stored, s.freellm_key_stored), (Some(true), Some(true), Some(true)));
        assert_eq!(store.0.get(), reads + 3);
    }

    #[test]
    fn key_field_says_when_a_key_cannot_be_read() {
        let text = key_status_line(None, true);
        assert!(text.contains("nicht entschlüsselbar") && text.contains("neu eingeben"), "{text}");
        assert_ne!(text, key_status_text(None), "not the generic unreadable-store text");
        assert_eq!(key_status_line(Some(true), false), "gespeichert");
        assert_eq!(key_status_line(None, false), "Speicher nicht lesbar");
    }

    #[test]
    fn a_foreign_key_is_told_apart_from_an_unreadable_store() {
        struct Scripted(SecretError);
        impl SecretStore for Scripted {
            fn get(&self, _s: Slot) -> Result<Option<String>, SecretError> {
                Err(self.0)
            }
            fn set(&self, _s: Slot, _v: &str) -> Result<(), SecretError> {
                Ok(())
            }
            fn delete(&self, _s: Slot) -> Result<(), SecretError> {
                Ok(())
            }
        }
        assert_eq!(key_check(&Scripted(SecretError::NotDecryptable), Slot::ApiKey), (None, true));
        assert_eq!(key_check(&Scripted(SecretError::ConfigUnreadable), Slot::ApiKey), (None, false));
    }

    #[test]
    fn missing_language_file_leaves_the_config_alone() {
        crate::i18n::isolate();
        let dir = std::env::temp_dir().join(format!("cu-startup-lang-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let raw = br#"{"language":"xx","check_updates":false}"#;
        std::fs::write(&path, raw).unwrap();
        let (settings, error) = crate::settings::load(&path);
        assert!(error.is_none());
        assert_eq!(settings.language.as_deref(), Some("xx"));

        // No lang folder next to the test either.
        let problems = crate::i18n::apply_startup(settings.language.as_deref(), Some(&dir.join("lang")));
        assert!(problems.is_empty());
        // Falls back to a shipped language and keeps answering.
        let code = crate::i18n::current_code();
        assert!(code == "de" || code == "en", "{code}");
        assert!(!crate::i18n::tr("format.date").is_empty());
        assert_ne!(crate::i18n::tr("format.date"), "format.date");
        // The choice stays in the file, byte for byte, so it returns with the language file.
        assert_eq!(std::fs::read(&path).unwrap(), raw);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn key_status_distinguishes_unreadable_from_missing() {
        assert_eq!(key_status_text(Some(true)), "gespeichert");
        assert_eq!(key_status_text(Some(false)), "nicht gespeichert");
        assert_eq!(key_status_text(None), "Speicher nicht lesbar");
    }

    #[test]
    fn data_move_notice_names_both_folders_and_stays_quiet_otherwise() {
        use crate::data_dir::{MoveResult, StartupMove};
        let from = PathBuf::from(r"C:\Old\CerberusUsage");
        let to = PathBuf::from(r"C:\App\config");
        let m = |result| StartupMove { result, from: from.clone(), to: to.clone(), warn: None };
        assert_eq!(data_move_notice_text(&m(MoveResult::default())), None);
        assert_eq!(data_move_notice_text(&m(MoveResult { moved: true, ..Default::default() })), None);
        let failed = data_move_notice_text(&m(MoveResult { failed: Some("prices.json: boom".into()), ..Default::default() })).unwrap();
        assert!(failed.contains(r"C:\Old\CerberusUsage") && failed.contains(r"C:\App\config"), "{failed}");
        assert!(failed.contains("läuft weiter aus dem alten Ordner"), "{failed}");
        assert!(!failed.contains("boom"), "file names and errors go to crash.log, not the window");
        let left = data_move_notice_text(&m(MoveResult { moved: true, old_left: Some(from.clone()), ..Default::default() })).unwrap();
        assert!(left.contains(r"C:\Old\CerberusUsage") && left.contains(r"C:\App\config"), "{left}");
        // The old settings file may hold keys: its own text, and it does not claim the data moved.
        let keys = data_move_notice_text(&m(MoveResult { moved: true, old_left: Some(from.clone()), old_settings_left: true, ..Default::default() })).unwrap();
        assert!(keys.contains("settings.json") && keys.contains("Keys") && keys.contains(r"C:\Old\CerberusUsage"), "{keys}");
        assert!(!keys.contains("liegen jetzt"), "{keys}");
        // Warnings about the folder come first and stand alone when the move itself was quiet.
        let warn = |w| StartupMove { result: MoveResult::default(), from: from.clone(), to: to.clone(), warn: Some(w) };
        let nw = data_move_notice_text(&warn(crate::data_dir::Warn::NotWritable)).unwrap();
        assert!(nw.contains(r"C:\App\config") && nw.contains("nicht beschreibbar"), "{nw}");
        let lg = data_move_notice_text(&warn(crate::data_dir::Warn::UsingLegacy)).unwrap();
        assert!(lg.contains(r"C:\Old\CerberusUsage") && lg.contains("nicht beschreibbar"), "{lg}");
        let en = crate::i18n::with_language("en", || data_move_notice_text(&m(MoveResult { failed: Some("x".into()), ..Default::default() })).unwrap());
        assert!(en.contains("keeps running from the old folder") && en.contains(r"C:\App\config"), "{en}");
    }

    #[test]
    fn move_notice_names_the_key_type_only_and_tells_the_two_cases_apart() {
        assert_eq!(move_notice_text(&MigrationResult::default()), None);
        let unmoved = move_notice_text(&MigrationResult { not_moved: vec![Slot::AdminKey], old_entry_left: vec![] }).unwrap();
        assert!(unmoved.contains("Admin-Key") && !unmoved.contains("API-Key") && !unmoved.contains("sk-ant"));
        assert!(unmoved.contains("versucht es erneut") && !unmoved.contains("Deinstallation"));
        let left = move_notice_text(&MigrationResult { not_moved: vec![], old_entry_left: vec![Slot::ApiKey] }).unwrap();
        assert!(left.contains("API-Key") && left.contains("übernommen") && left.contains("Deinstallation"));
        assert!(!left.contains("erneut"), "no retry is promised for a leftover: {left}");
        let both = move_notice_text(&MigrationResult { not_moved: vec![Slot::ApiKey, Slot::AdminKey], old_entry_left: vec![] }).unwrap();
        assert!(both.contains("API-Key und Admin-Key"));
    }

    #[test]
    fn fully_unpriced_rows_show_no_dollar_zero() {
        let row = |cost_nano, requests, unpriced_requests| Bucket { cost_nano, requests, unpriced_requests, ..Bucket::default() };
        assert_eq!(cost_cell_text(&row(0, 3, 3)), "3 Anfragen nicht bewertet");
        assert_eq!(cost_cell_text(&row(0, 1, 1)), "1 Anfrage nicht bewertet");
        assert_eq!(cost_cell_text(&row(1_230_000_000, 5, 2)), "1,23 $ · 2 Anfragen nicht bewertet");
        assert_eq!(cost_cell_text(&row(1_230_000_000, 5, 0)), "1,23 $");
        assert_eq!(cost_cell_text(&row(0, 5, 0)), "0,00 $", "all priced but free stays a number");
    }

    #[test]
    fn unreadable_settings_never_fall_back_to_the_auto_log_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let env = |n: &str| (n == "USERPROFILE").then(|| std::ffi::OsString::from(r"C:\Users\someone"));

        // A broken file: nothing is scanned, the reason is shown (this protects a custom folder's history).
        std::fs::write(&path, "{ broken").unwrap();
        let (root, reason) = logs_target(Some(&path), &env);
        assert!(root.as_os_str().is_empty());
        assert!(reason.unwrap().contains("settings.json"));

        // A missing file is the normal first run: automatic folder.
        std::fs::remove_file(&path).unwrap();
        let (root, reason) = logs_target(Some(&path), &env);
        assert!(reason.is_none());
        assert!(root.ends_with(Path::new(".claude").join("projects")), "{root:?}");

        // A good file with a custom folder uses it.
        std::fs::write(&path, r#"{"logs_root": "D:\\Claude\\projects"}"#).unwrap();
        let (root, reason) = logs_target(Some(&path), &env);
        assert_eq!((root, reason), (PathBuf::from(r"D:\Claude\projects"), None));
    }

    struct FakeStore(RefCell<Option<String>>);

    impl SecretStore for FakeStore {
        fn get(&self, _s: Slot) -> Result<Option<String>, SecretError> {
            Ok(self.0.borrow().clone())
        }
        fn set(&self, _s: Slot, v: &str) -> Result<(), SecretError> {
            *self.0.borrow_mut() = Some(v.to_string());
            Ok(())
        }
        fn delete(&self, _s: Slot) -> Result<(), SecretError> {
            *self.0.borrow_mut() = None;
            Ok(())
        }
    }

    #[test]
    fn invalid_key_is_rejected_with_fixed_message_and_not_stored() {
        let store = FakeStore(RefCell::new(None));
        let err = save_api_key(&store, "not-a-key-xyz").unwrap_err();
        assert_eq!(err, "Ein API-Key beginnt mit sk-ant-.");
        assert!(!err.contains("not-a-key-xyz"));
        assert_eq!(key_stored(&store, Slot::ApiKey), Some(false));
    }

    #[test]
    fn valid_key_is_trimmed_and_stored() {
        let store = FakeStore(RefCell::new(None));
        save_api_key(&store, "  sk-ant-api03-fake-test-value\n").unwrap();
        assert_eq!(key_stored(&store, Slot::ApiKey), Some(true));
        assert_eq!(store.0.borrow().as_deref(), Some("sk-ant-api03-fake-test-value"));
    }

    /// Runs one frame with the key field; the text lives in `text`.
    fn key_field_frame(ctx: &egui::Context, id: egui::Id, text: &mut String, events: Vec<egui::Event>, focus: bool) {
        let input = egui::RawInput { events, ..Default::default() };
        let mut output = ctx.run_ui(input, |ui| {
            let r = ui.add(egui::TextEdit::singleline(text).password(true).id(id));
            if focus {
                r.request_focus();
            }
        });
        output.textures_delta.clear();
    }

    #[test]
    fn wiping_the_key_field_removes_its_undo_history() {
        for slot in [Slot::ApiKey, Slot::AdminKey] {
            let id = key_field_id(slot);
            let ctx = egui::Context::default();
            let mut text = String::new();
            key_field_frame(&ctx, id, &mut text, vec![], true);
            key_field_frame(&ctx, id, &mut text, vec![egui::Event::Text("sk-ant-fake-test-value".into())], true);
            key_field_frame(&ctx, id, &mut text, vec![], true);
            assert_eq!(text, "sk-ant-fake-test-value");
            assert!(
                egui::TextEdit::load_state(&ctx, id).is_some(),
                "egui should hold widget state (undo history) for the typed text"
            );

            wipe_key_field(&ctx, id, &mut text);

            assert!(text.is_empty());
            assert!(
                egui::TextEdit::load_state(&ctx, id).is_none(),
                "widget state must be gone so Ctrl+Z cannot restore the key"
            );
            // A following frame starts from scratch: still empty.
            key_field_frame(&ctx, id, &mut text, vec![], true);
            assert!(text.is_empty());
        }
    }

    #[test]
    fn key_fields_have_distinct_ids_and_admin_keys_are_validated_as_admin_keys() {
        assert_ne!(key_field_id(Slot::ApiKey), key_field_id(Slot::AdminKey));
        let store = FakeStore(RefCell::new(None));
        assert!(save_key(&store, Slot::AdminKey, "sk-ant-api03-fake").is_err());
        assert_eq!(key_stored(&store, Slot::AdminKey), Some(false));
        save_key(&store, Slot::AdminKey, "sk-ant-admin01-fake-test-value").unwrap();
        assert_eq!(key_stored(&store, Slot::AdminKey), Some(true));
    }

    #[test]
    fn limits_from_a_fixed_file_survive_a_save_that_did_not_touch_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, "{ broken").unwrap();
        let mut st = AppState::new();
        st.settings_path = Some(path.clone());
        st.reload_settings();
        assert!(st.budget_input.is_empty() && !st.budget_edited);

        // The file gets repaired outside; untouched fields follow it.
        std::fs::write(&path, r#"{"monthly_budget_nano": 20000000000, "low_balance_nano": 5000000000}"#).unwrap();
        st.reload_settings();
        assert_eq!((st.budget_input.as_str(), st.low_balance_input.as_str()), ("20,00", "5,00"));

        // Saving only the budget field leaves the other limit as in the file.
        st.budget_input = "30".into();
        st.budget_edited = true;
        let saved = update_settings(&path, |s| {
            with_limits(s, st.budget_edited.then_some(st.budget_input.as_str()), st.low_balance_edited.then_some(st.low_balance_input.as_str()))
        })
        .unwrap();
        assert_eq!((saved.monthly_budget_nano, saved.low_balance_nano), (Some(30_000_000_000), Some(5_000_000_000)));

        // An edited field keeps the user text over a reload.
        std::fs::write(&path, r#"{"monthly_budget_nano": 1000000000}"#).unwrap();
        st.reload_settings();
        assert_eq!(st.budget_input, "30");
        assert_eq!(st.low_balance_input, "");
    }

    #[test]
    fn amount_field_text_round_trips_through_the_parser() {
        assert_eq!(amount_input(None), "");
        let typed = amount_input(Some(20_500_000_000));
        assert_eq!(typed, "20,50");
        for nano in [0, 10_000_000, 20_500_000_000, 1_234_500_000_000, 1_234_567_890_000_000] {
            assert_eq!(crate::cards::parse_usd_nano(&amount_input(Some(nano))), Ok(nano), "{nano}");
        }
    }

    #[test]
    fn a_scale_change_sends_the_minimum_size_again() {
        let ctx = egui::Context::default();
        let mut seen = None;
        let mut frame = |zoom: f32| {
            ctx.set_zoom_factor(zoom);
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| note_scale(&mut seen, ui.ctx()));
            out.textures_delta.clear();
            out.viewport_output[&egui::ViewportId::ROOT]
                .commands
                .iter()
                .any(|c| *c == egui::ViewportCommand::MinInnerSize(MIN_SIZE))
        };
        assert!(!frame(1.0), "the window was created with it");
        assert!(!frame(1.0));
        assert!(frame(0.8), "stored in pixels, so it has to follow the scale");
    }

    // ---- Task 10: shared poller state -----------------------------------------------------------

    fn fresh_shared(dir: &Path, now: chrono::DateTime<chrono::Utc>) -> crate::freellm_windows::SharedFree {
        let tracker = crate::freellm_windows::Tracker::load(&dir.join("freellm-windows.json"), now, None);
        std::sync::Arc::new(std::sync::Mutex::new(crate::freellm_windows::FreeShared {
            tracker,
            locked_vault_open: false,
        }))
    }

    fn write_vault_json(path: &Path, open: bool) {
        let body = format!(r#"{{"vaults": {{"cust": {{"path": "C:\\Cust", "ts": 1, "open": {open}}}}}}}"#);
        std::fs::write(path, body).unwrap();
    }

    #[test]
    fn poll_tick_updates_tracker_and_flag() {
        let dir = tempfile::tempdir().unwrap();
        let vault_file = dir.path().join("obsidian.json");
        let settings_path = dir.path().join("settings.json");
        crate::settings::save(&settings_path, &Settings::default()).unwrap();
        let now = chrono::Utc::now();
        let shared = fresh_shared(dir.path(), now);

        // `C:\Cust` is not in `vaults_without_customer_data` -> counts as a customer vault (inverted
        // list, same rule as `vaults::unknown_vault_path_is_customer`). It is open, but no FreeLLM
        // window exists yet: the flag stays false.
        write_vault_json(&vault_file, true);
        poll_step(&shared, Some(true), now, &vault_file, &settings_path);
        assert!(!crate::freellm_windows::lock(&shared).locked_vault_open, "no FreeLLM window open yet");

        // Open a FreeLLM window (observe alone never opens one; only `on_spawn` does).
        crate::freellm_windows::lock(&shared).tracker.on_spawn(Mode::FreeLlm, now).unwrap();

        // Running, with the customer vault currently open: the flag is set, and the change is
        // reported (both `free_running` and `locked_vault_open` flipped this tick).
        let t1 = now + chrono::Duration::seconds(5);
        assert!(poll_step(&shared, Some(true), t1, &vault_file, &settings_path));
        assert!(crate::freellm_windows::lock(&shared).locked_vault_open);

        // The vault closes (its `open` flag in `obsidian.json` goes false): the flag clears, and
        // the change is reported again (`free_running` stays true, only `locked_vault_open` flips).
        write_vault_json(&vault_file, false);
        let t2 = t1 + chrono::Duration::seconds(5);
        assert!(poll_step(&shared, Some(true), t2, &vault_file, &settings_path));
        assert!(!crate::freellm_windows::lock(&shared).locked_vault_open);

        // `answer: None`: the process check itself gave no answer. `Tracker::observe(None, _)` is a
        // documented no-op (Task 7), so the already-open window stays open, and the vault file is
        // unchanged (still closed) -- nothing here changes, and `poll_step` reports that.
        let before_running = crate::freellm_windows::lock(&shared).tracker.free_running();
        let t3 = t2 + chrono::Duration::seconds(5);
        assert!(!poll_step(&shared, None, t3, &vault_file, &settings_path));
        assert_eq!(crate::freellm_windows::lock(&shared).tracker.free_running(), before_running);
        assert!(!crate::freellm_windows::lock(&shared).locked_vault_open);
    }

    #[test]
    fn poll_step_with_unreadable_obsidian_json_does_not_panic_and_recovers_once_readable() {
        // `read_vaults` already returns an empty list for a missing or malformed `obsidian.json`
        // (covered directly by `vaults::missing_file_returns_empty` and
        // `vaults::malformed_json_returns_empty`), so `locked_vault_open(&[])` is trivially `false`
        // by construction -- asserting only "unreadable -> false" here would prove nothing beyond
        // "does not panic" (`poll_step` always returning `false` would pass it too). What this test
        // actually pins down: a malformed file never panics and leaves the flag at its safe
        // default, AND a later tick where the same path becomes readable with an open customer
        // vault flips the flag to `true` -- proving `poll_step` really took the vault-reading
        // branch both times, rather than the first `false` being incidental.
        let dir = tempfile::tempdir().unwrap();
        let vault_file = dir.path().join("obsidian.json");
        std::fs::write(&vault_file, "{ not json").unwrap(); // malformed, not just missing
        let settings_path = dir.path().join("settings.json");
        crate::settings::save(&settings_path, &Settings::default()).unwrap();
        let now = chrono::Utc::now();
        let shared = fresh_shared(dir.path(), now);
        crate::freellm_windows::lock(&shared).tracker.on_spawn(Mode::FreeLlm, now).unwrap();
        // Precondition: without this, the poll would never even reach the vault-reading branch and
        // the test would prove nothing.
        assert!(crate::freellm_windows::lock(&shared).tracker.free_running());

        poll_step(&shared, Some(true), now, &vault_file, &settings_path);
        assert!(
            !crate::freellm_windows::lock(&shared).locked_vault_open,
            "malformed obsidian.json must not panic and must default to false"
        );

        // The file becomes readable, with an open customer vault: the flag must flip to true. If
        // the earlier `false` had been incidental (e.g. a bug that always returns `false`), this
        // assertion is what would catch it.
        write_vault_json(&vault_file, true);
        let t1 = now + chrono::Duration::seconds(5);
        poll_step(&shared, Some(true), t1, &vault_file, &settings_path);
        assert!(
            crate::freellm_windows::lock(&shared).locked_vault_open,
            "once the file is readable again with an open customer vault, the flag must flip true"
        );
    }

    #[test]
    fn poll_step_with_unreadable_settings_is_false_not_a_false_alarm() {
        let dir = tempfile::tempdir().unwrap();
        let vault_file = dir.path().join("obsidian.json");
        // Open, unlisted path -> counts as a customer vault by the inverted-list rule.
        write_vault_json(&vault_file, true);
        let settings_path = dir.path().join("settings.json");
        std::fs::write(&settings_path, "{ not json").unwrap(); // settings::load returns an error
        let now = chrono::Utc::now();
        let shared = fresh_shared(dir.path(), now);
        crate::freellm_windows::lock(&shared).tracker.on_spawn(Mode::FreeLlm, now).unwrap();

        // Naively calling `load()` and ignoring its error would fall back to
        // `Settings::default()`'s EMPTY `vaults_without_customer_data`, which (inverted) makes every
        // vault count as a customer -> a false alarm (`true`). Must stay `false` instead.
        poll_step(&shared, Some(true), now, &vault_file, &settings_path);
        assert!(!crate::freellm_windows::lock(&shared).locked_vault_open);
    }

    #[test]
    fn failed_process_check_reaches_the_tracker_as_unknown() {
        let failed = || Err(std::io::Error::other("tasklist blocked"));
        let open_window = |shared: &crate::freellm_windows::SharedFree| {
            crate::freellm_windows::lock(shared).tracker.windows().last().cloned().expect("a window")
        };

        // 1) Seen running, then the check fails: the display keeps "running", but the tracker must
        //    not extend `last_seen` on a check that never answered.
        let dir = tempfile::tempdir().unwrap();
        let t0 = chrono::Utc::now();
        let shared = fresh_shared(dir.path(), t0);
        crate::freellm_windows::lock(&shared).tracker.on_spawn(Mode::FreeLlm, t0).unwrap();
        let t1 = t0 + chrono::Duration::seconds(5);
        let (shown, _) = poll_tick(&shared, Ok(true), None, t1, None, None);
        assert_eq!(shown, Some(true));
        assert_eq!(open_window(&shared).last_seen, t1);
        let t2 = t1 + chrono::Duration::seconds(30);
        let (shown, changed) = poll_tick(&shared, failed(), Some(true), t2, None, None);
        assert_eq!(shown, Some(true), "display continuity: a failed check keeps the last answer");
        assert!(!changed);
        let w = open_window(&shared);
        assert_eq!(w.last_seen, t1, "a failed check must not extend the window");
        assert_eq!(w.end, None);

        // 2) Spawned, never seen running, last display answer "closed": once the 60 s grace is
        //    over, a failed check must not close the window as if Obsidian were gone.
        let dir = tempfile::tempdir().unwrap();
        let shared = fresh_shared(dir.path(), t0);
        crate::freellm_windows::lock(&shared).tracker.on_spawn(Mode::FreeLlm, t0).unwrap();
        let late = t0 + chrono::Duration::seconds(90);
        let (shown, changed) = poll_tick(&shared, failed(), Some(false), late, None, None);
        assert_eq!(shown, Some(false));
        assert!(!changed);
        assert!(crate::freellm_windows::lock(&shared).tracker.free_running(), "unknown never closes");

        // A real "not running" answer after the grace still closes it.
        let (_, changed) = poll_tick(&shared, Ok(false), Some(false), late, None, None);
        assert!(changed);
        assert!(!crate::freellm_windows::lock(&shared).tracker.free_running());
    }

    #[test]
    fn concurrent_persists_leave_the_file_equal_to_memory() {
        // The launch thread (`on_spawn_and_persist`) and the poller (`observe_and_persist`) may
        // write `freellm-windows.json` at the same time. The last write on disk must always be the
        // newest in-memory state, never an older snapshot, and never a broken file.
        let dir = tempfile::tempdir().unwrap();
        let t0 = chrono::Utc::now();
        let shared = fresh_shared(dir.path(), t0);
        let path = dir.path().join("freellm-windows.json");
        // `on_spawn_and_persist` always saves (no throttle), so after the last one returns the file
        // must match memory exactly.
        let threads: Vec<_> = (0..8)
            .map(|n| {
                let shared = shared.clone();
                std::thread::spawn(move || {
                    for i in 0..20 {
                        let now = t0 + chrono::Duration::milliseconds((n * 1000 + i) as i64);
                        on_spawn_and_persist(&shared, Mode::FreeLlm, now);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        let in_memory = crate::freellm_windows::lock(&shared).tracker.windows().to_vec();
        let on_disk = crate::freellm_windows::Tracker::load(&path, t0 + chrono::Duration::seconds(10), None);
        assert!(!dir.path().join("freellm-windows.json.bad").exists(), "the file was never corrupted");
        assert_eq!(on_disk.windows(), in_memory.as_slice());
    }

    #[test]
    fn poll_step_banner_follows_the_allow_customer_vaults_switch() {
        let dir = tempfile::tempdir().unwrap();
        let vault_file = dir.path().join("obsidian.json");
        write_vault_json(&vault_file, true); // an open customer vault
        let settings_path = dir.path().join("settings.json");
        crate::settings::save(&settings_path, &Settings { freellm_allow_customer_vaults: true, ..Settings::default() })
            .unwrap();
        let now = chrono::Utc::now();
        let shared = fresh_shared(dir.path(), now);
        crate::freellm_windows::lock(&shared).tracker.on_spawn(Mode::FreeLlm, now).unwrap();

        // Switch on: the open customer vault is not locked for FreeLLM, so no banner.
        poll_step(&shared, Some(true), now + chrono::Duration::seconds(5), &vault_file, &settings_path);
        assert!(!crate::freellm_windows::lock(&shared).locked_vault_open, "switch on -> no banner");

        // Switch off again: the banner comes back on the next tick.
        crate::settings::save(&settings_path, &Settings::default()).unwrap();
        poll_step(&shared, Some(true), now + chrono::Duration::seconds(10), &vault_file, &settings_path);
        assert!(crate::freellm_windows::lock(&shared).locked_vault_open, "switch off -> banner");
    }

    /// Records the `LaunchSpec.vault` handed to `spawn`; everything else succeeds.
    struct RecordingSystem {
        spawned_vault: std::cell::RefCell<Option<Option<String>>>,
    }
    impl System for RecordingSystem {
        fn obsidian_running(&self, _image: &str) -> std::io::Result<bool> {
            Ok(false)
        }
        fn request_close(&self, _image: &str) {}
        fn spawn(&self, _exe: &Path, spec: &crate::launcher::LaunchSpec) -> std::io::Result<()> {
            *self.spawned_vault.borrow_mut() = Some(spec.vault.map(str::to_string));
            Ok(())
        }
        fn resolve_obsidian(&self) -> Result<PathBuf, crate::paths::PathError> {
            Ok(PathBuf::from(r"C:\Obsidian\Obsidian.exe"))
        }
        fn sleep(&self, _d: Duration) {}
        fn tcp_reachable(&self, _url: &crate::freellm::LocalUrl) -> bool {
            true
        }
        fn freellm_installed(&self) -> bool {
            true
        }
    }

    #[test]
    fn picked_vault_reaches_spawn_as_its_real_path_not_its_id() {
        let dir = tempfile::tempdir().unwrap();
        let vault_file = dir.path().join("obsidian.json");
        let id = "a1b2c3d4e5f6a7b8";
        let vault_path = r"C:\Vaults\Mine";
        std::fs::write(&vault_file, format!(r#"{{"vaults": {{"{id}": {{"path": "C:\\Vaults\\Mine", "ts": 1}}}}}}"#))
            .unwrap();
        let mut settings = Settings::default();
        settings.set_vault_customer(vault_path, false); // the drawer's checkbox, keyed by path
        let vault_settings = VaultSettings {
            freellm_allow_customer_vaults: settings.freellm_allow_customer_vaults,
            vaults_without_customer_data: settings.vaults_without_customer_data.clone(),
            last_started_vault: None,
        };
        let vaults = read_vaults(&vault_file, &vault_settings);
        assert_eq!(vaults.len(), 1);
        assert!(!vaults[0].is_customer);

        // The startup default and the dialog both produce the path.
        assert_eq!(initial_selected_vault(&vaults, None).as_deref(), Some(vault_path));
        let selected = initial_selected_vault(&vaults, None);

        // Picker -> LaunchInputs -> LaunchRequest -> launch -> spawn.
        let inputs = LaunchInputs { mode: Mode::FreeLlm, confirmed_close: false, confirmed_customer_data: false, vault: selected };
        let req = launch_request(&inputs, Some("freellm-key-test-NICHTECHT"), &settings, &[]);
        assert!(!req.vault_is_customer, "the gate sees the same (path) key the drawer wrote");
        let open = ["C:/customer".to_string()];
        let with_open = launch_request(&inputs, Some("freellm-key-test-NICHTECHT"), &settings, &open);
        assert!(with_open.vault_is_customer, "an open customer vault comes back with the restart");
        let sys = RecordingSystem { spawned_vault: std::cell::RefCell::new(None) };
        assert_eq!(launch(&sys, &req), LaunchOutcome::Started);
        let spawned = sys.spawned_vault.borrow().clone().expect("spawn was called");
        assert_eq!(spawned.as_deref(), Some(vault_path));
        assert_ne!(spawned.as_deref(), Some(id));
    }

    #[test]
    fn initial_selection_prefers_the_last_started_path() {
        let v = |id: &str, p: &str| Vault { id: id.into(), path: p.into(), last_opened: None, is_customer: true, open: false };
        let list = vec![v("id-a", r"C:\A"), v("id-b", r"C:\B")];
        assert_eq!(initial_selected_vault(&list, Some(r"C:\B")).as_deref(), Some(r"C:\B"));
        assert_eq!(initial_selected_vault(&list, None).as_deref(), Some(r"C:\A"));
        assert_eq!(initial_selected_vault(&[], None), None);
    }

    #[test]
    fn close_action_uses_close_obsidian() {
        use std::cell::Cell;
        use crate::freellm::LocalUrl;
        use crate::launcher::LaunchSpec;
        use crate::paths::PathError;

        /// Reports `running` until `request_close` is called, then reports closed -- a normal,
        /// successful close.
        struct FakeClose {
            running: Cell<bool>,
        }
        impl System for FakeClose {
            fn obsidian_running(&self, _image: &str) -> std::io::Result<bool> {
                Ok(self.running.get())
            }
            fn request_close(&self, _image: &str) {
                self.running.set(false);
            }
            fn spawn(&self, _exe: &Path, _spec: &LaunchSpec) -> std::io::Result<()> {
                unreachable!("close_obsidian never spawns")
            }
            fn resolve_obsidian(&self) -> Result<PathBuf, PathError> {
                Ok(PathBuf::from(r"C:\Obsidian\Obsidian.exe"))
            }
            fn sleep(&self, _d: Duration) {}
            fn tcp_reachable(&self, _url: &LocalUrl) -> bool {
                true
            }
            fn freellm_installed(&self) -> bool {
                true
            }
        }
        let closes = FakeClose { running: Cell::new(true) };
        let outcome = close_obsidian(&closes);
        assert_eq!(outcome, LaunchOutcome::Closed);
        // A normal close is silent: no forcing happened, nothing to report.
        assert_eq!(close_outcome_notice(outcome), None);

        /// Never reports closed: `close_obsidian` must time out, never force.
        struct NeverCloses;
        impl System for NeverCloses {
            fn obsidian_running(&self, _image: &str) -> std::io::Result<bool> {
                Ok(true)
            }
            fn request_close(&self, _image: &str) {}
            fn spawn(&self, _exe: &Path, _spec: &LaunchSpec) -> std::io::Result<()> {
                unreachable!("close_obsidian never spawns")
            }
            fn resolve_obsidian(&self) -> Result<PathBuf, PathError> {
                Ok(PathBuf::from(r"C:\Obsidian\Obsidian.exe"))
            }
            fn sleep(&self, _d: Duration) {}
            fn tcp_reachable(&self, _url: &LocalUrl) -> bool {
                true
            }
            fn freellm_installed(&self) -> bool {
                true
            }
        }
        let outcome = close_obsidian(&NeverCloses);
        assert_eq!(outcome, LaunchOutcome::CloseTimedOut);
        let notice = close_outcome_notice(outcome).expect("a timeout is reported, not swallowed");
        assert_eq!(notice.kind, NoticeKind::Error);
        assert_eq!(notice.text, outcome_message(Mode::Max, LaunchOutcome::CloseTimedOut).unwrap());

        // `AppState` wires the outcome into its notice the same way.
        let mut s = AppState::new();
        s.apply_close_outcome(LaunchOutcome::CloseTimedOut);
        assert_eq!(s.notice.as_ref().unwrap().kind, NoticeKind::Error);
        s.apply_close_outcome(LaunchOutcome::Closed);
        assert!(s.notice.is_none(), "a silent outcome clears any previous notice, same as apply_outcome");
    }

    #[test]
    fn dismiss_event_persists_week_key() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        crate::settings::save(&path, &Settings::default()).unwrap();
        let mut state = AppState::new();
        state.settings_path = Some(path.clone());
        let mut limits = LimitsState::default();
        let mut dismissed = HashSet::new();

        dismiss_banner(&mut state, &mut limits, &mut dismissed, "limits.week:500010".into());
        assert_eq!(limits.dismissed, Some(500_010));
        assert_eq!(crate::settings::load(&path).0.limits_banner_dismissed, Some(500_010));
        assert_eq!(state.settings.limits_banner_dismissed, Some(500_010));
        assert!(dismissed.contains("limits.week:500010"));
        assert!(state.notice.is_none());

        // Other banners do not touch it.
        dismiss_banner(&mut state, &mut limits, &mut dismissed, "notice".into());
        assert_eq!(limits.dismissed, Some(500_010));

        // A broken settings file: hidden for this run, and the user is told.
        std::fs::write(&path, "{ broken").unwrap();
        dismiss_banner(&mut state, &mut limits, &mut dismissed, "limits.week:500200".into());
        assert_eq!(limits.dismissed, Some(500_200));
        assert_eq!(state.notice.as_ref().map(|n| n.kind), Some(NoticeKind::Error));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ broken");
    }

    #[test]
    fn limits_poller_needs_claude_paths_and_starts_with_the_setting() {
        use crate::analytics::{Http, NetError};
        struct NoNetwork;
        impl Http for NoNetwork {
            fn get(&self, _url: &str, _headers: &[(&str, &str)]) -> Result<(u16, String), NetError> {
                Err(NetError("no network in tests".into()))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let start = |paths, on| start_limits_poller(paths, on, dir.path().to_path_buf(), Arc::new(NoNetwork), egui::Context::default());

        let (flag, rx) = start(None, true);
        assert!(flag.load(Ordering::SeqCst) && rx.is_none());

        let paths = || Some(ClaudePaths { settings: dir.path().join("settings.json"), credentials: dir.path().join("none.json") });
        let (flag, rx) = start(paths(), false);
        assert!(!flag.load(Ordering::SeqCst) && rx.is_some(), "spawned, but idle while off");
    }

    #[derive(Default)]
    struct CountingStore(std::cell::Cell<u32>);

    impl SecretStore for CountingStore {
        fn get(&self, _s: Slot) -> Result<Option<String>, SecretError> {
            self.0.set(self.0.get() + 1);
            Ok(None)
        }
        fn set(&self, _s: Slot, _v: &str) -> Result<(), SecretError> {
            Ok(())
        }
        fn delete(&self, _s: Slot) -> Result<(), SecretError> {
            Ok(())
        }
    }

    #[test]
    fn all_three_keys_are_read_at_start() {
        let store = CountingStore::default();
        let s = AppState::with_keys(&store);
        assert_eq!(store.0.get(), 3);
        assert!(s.freellm_key_stored.is_some(), "FreeLLM was left unread: {:?}", s.freellm_key_stored);
    }

    #[test]
    fn an_amount_field_uses_the_decimal_mark_of_the_language() {
        assert_eq!(amount_input(Some(65_030_000_000)), "65,03");
        assert_eq!(amount_input(Some(1_234_500_000_000)), "1234,50", "no grouping: the parser rejects it");
        assert_eq!(amount_input(None), "");
    }
}
