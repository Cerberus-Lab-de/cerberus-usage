//! The settings drawer: slides in from the right over the cockpit, one column of sections.
//!
//! Behaviour is the v1 settings code (re-read and broken-file protection through `update_settings`, key
//! handling with the undo-history wipe, explicit key and path buttons); only the presentation changed.
//! Text fields commit on Enter or blur, and only when edited and changed (`should_commit`), so
//! half-typed input never reaches `settings.json`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{Local, Utc};
use eframe::egui::{
    self, Align, CornerRadius, Layout, Margin, Order, RichText, Sense, Shadow, Stroke, StrokeKind, vec2,
};

use super::theme::palette::{AMBER, BG, CYAN, LINE, MUTED, PANEL, TEXT};
use super::details::api_state_text;
use super::{CerberusApp, Notice, NoticeKind, amount_input, data_dir, key_field_id, key_status_line, wipe_key_field};
use crate::settings::LimitsChoice;
use crate::format::{format_time_by, money};
use crate::freellm;
use crate::i18n::{tr, tr_args};
use crate::limits_api::ApiState;
use crate::cards::{
    inert_limits_hint, should_commit, update_settings, with_baseline, with_chosen_language, with_limits, with_topup,
    without_topup,
};
use crate::paths::{self, real_env};
use crate::paths_ui::{PathsAction, RowNote};
use crate::secrets::Slot;
use crate::settings::{Settings, TopUp};
use crate::statusline_setup::{self, BRIDGE_EXE, InstallOutcome, RemoveOutcome, SetupError, StatusLineState};
use crate::vaults::{self, Vault};
use crate::view::drawer_width;

/// Fill of the drawer panel (a shade lighter than the cockpit behind the backdrop).
const DRAWER_FILL: egui::Color32 = egui::Color32::from_rgb(0x0C, 0x18, 0x29);
/// Border between cockpit and drawer.
const DRAWER_EDGE: egui::Color32 = egui::Color32::from_rgb(0x1F, 0x5A, 0x72);
const SLIDE_SECONDS: f32 = 0.18;
const PAD: i8 = 14;

/// Where the drawer can be opened to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Section {
    Balance,
}

/// Which field a result message belongs to. Messages are drawn directly under that field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoteKey {
    ApiKey,
    AdminKey,
    FreeLlmKey,
    FreeLlmUrl,
    FreeLlmAllow,
    Vaults,
    Baseline,
    TopUp,
    TopUps,
    Budget,
    LowBalance,
    Obsidian,
    Logs,
    Updates,
    Language,
    Plaintext,
    LimitsApi,
    StatusLine,
}

pub type Notes = HashMap<NoteKey, Notice>;

fn slot_note(slot: Slot) -> NoteKey {
    match slot {
        Slot::ApiKey => NoteKey::ApiKey,
        Slot::AdminKey => NoteKey::AdminKey,
        Slot::FreeLlmKey => NoteKey::FreeLlmKey,
    }
}

pub(super) enum SettingsAction {
    Baseline,
    TopUp,
    Remove(TopUp),
    Budget,
    LowBalance,
}

impl SettingsAction {
    fn note_key(&self) -> NoteKey {
        match self {
            Self::Baseline => NoteKey::Baseline,
            Self::TopUp => NoteKey::TopUp,
            Self::Remove(_) => NoteKey::TopUps,
            Self::Budget => NoteKey::Budget,
            Self::LowBalance => NoteKey::LowBalance,
        }
    }
}

/// "Settings: <path> · Keys: in this file, …". Never contains a key; says why when there is no path.
pub fn footer_text(settings_path: Option<&Path>, keys_plaintext: bool) -> String {
    let place = match settings_path {
        Some(p) => p.display().to_string(),
        None => tr("drawer.footer.no_path"),
    };
    let form = tr(if keys_plaintext { "drawer.footer.plain" } else { "drawer.footer.encrypted" });
    tr_args("drawer.footer", &[("place", &place), ("form", &form)])
}

/// Warning shown before keys are written as plain text. Says what changes and what the default protects against.
pub fn plaintext_warning() -> String {
    tr("drawer.plaintext.warning")
}

/// Under the switch: the default and its honest limit.
pub fn plaintext_hint() -> String {
    tr("drawer.plaintext.hint")
}

/// Applies a language choice: the language changes at once for this session; saving it into the
/// settings file is a second step that may fail (broken file, no path). On failure the text says that
/// the choice applies only until the app is closed.
pub fn choose_language(settings_path: Option<&Path>, code: &str) -> Result<Settings, String> {
    crate::i18n::set_language(Some(code));
    let Some(path) = settings_path else {
        return Err(tr("drawer.lang.session_only"));
    };
    update_settings(path, |s| Ok(with_chosen_language(s, code)))
        .map_err(|e| tr_args("drawer.lang.session_only_failed", &[("error", e.as_str())]))
}

/// The command that opens a folder in Explorer. The program is `explorer.exe` in the Windows folder
/// (never found through the app directory or PATH); the folder is one plain argument, never a shell
/// string. `None` when the Windows folder is not known.
pub fn explorer_command(system_root: Option<&Path>, dir: &Path) -> Option<Command> {
    let mut cmd = Command::new(system_root?.join("explorer.exe"));
    cmd.arg(dir);
    Some(cmd)
}

/// Creates the folder if it is missing and returns the command that opens it. Without a known Windows
/// folder nothing is created or started.
pub fn open_folder_command(system_root: Option<&Path>, dir: &Path) -> Result<Command, String> {
    if system_root.is_none() {
        return Err(tr("drawer.err.no_system_root"));
    }
    std::fs::create_dir_all(dir)
        .map_err(|e| tr_args("drawer.err.lang_dir_create", &[("kind", &e.kind().to_string())]))?;
    explorer_command(system_root, dir).ok_or_else(|| tr("drawer.err.explorer_skipped"))
}

/// A pick in the language list changes nothing when it is both the saved choice and the language in
/// use. A saved choice that did not take effect (or the other way round) must still be applied.
pub fn language_pick_is_noop(saved: Option<&str>, current: &str, pick: &str) -> bool {
    saved.is_some_and(|s| s.eq_ignore_ascii_case(pick)) && current.eq_ignore_ascii_case(pick)
}

/// "Delete" is offered for a stored key, and also for one that is stored but cannot be decrypted
/// here, so a foreign key can be removed. An unreadable store or file keeps it disabled.
pub fn delete_enabled(stored: Option<bool>, undecryptable: bool) -> bool {
    stored == Some(true) || undecryptable
}

/// The files behind the two status line buttons. Passed in, so tests stay in temp folders.
#[derive(Debug, Clone)]
pub struct StatusLinePaths {
    settings: PathBuf,
    bridge: PathBuf,
    data_dir: PathBuf,
}

impl StatusLinePaths {
    fn inspect(&self) -> StatusLineState {
        statusline_setup::inspect(&self.settings, &self.bridge)
    }
}

/// What the status line part of the drawer shows, read when the drawer opens and after a click.
#[derive(Debug, Clone)]
pub struct StatusLineView {
    paths: StatusLinePaths,
    pub(super) state: StatusLineState,
    /// Our entry with an old command.
    outdated: bool,
    /// The command to add by hand; `None` when it would not work.
    call: Option<String>,
}

impl StatusLineView {
    fn read(paths: StatusLinePaths) -> Self {
        let state = paths.inspect();
        let outdated = state == StatusLineState::Ours
            && statusline_setup::is_outdated(&paths.settings, &paths.bridge, &paths.data_dir);
        let call = statusline_setup::manual_call(&paths.bridge, &paths.data_dir);
        Self { paths, state, outdated, call }
    }
}

/// Claude's `settings.json`, the bridge beside the running exe and the app's data folder. `None`
/// when Claude's folder or the exe path is unknown.
fn status_line_paths(env: paths::Env, exe: Option<&Path>, data_dir: PathBuf) -> Option<StatusLinePaths> {
    let settings = statusline_setup::claude_paths(env)?.settings;
    let bridge = exe?.parent()?.join(BRIDGE_EXE);
    Some(StatusLinePaths { settings, bridge, data_dir })
}

fn real_status_line_paths() -> Option<StatusLinePaths> {
    status_line_paths(&real_env, std::env::current_exe().ok().as_deref(), data_dir())
}

/// Which of the two buttons can be pressed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StatusLineButtons {
    setup: bool,
    remove: bool,
}

fn status_line_buttons(state: &StatusLineState) -> StatusLineButtons {
    let setup = matches!(state, StatusLineState::Free | StatusLineState::NoSettingsFile);
    StatusLineButtons { setup, remove: *state == StatusLineState::Ours }
}

/// The explanation for someone else's entry. An entry that runs a bridge exe other than the one
/// beside this app is left over from another app folder; a command that names this app's bridge
/// (the user's own combination) is not. An entry without any command text is neither.
fn foreign_hint_key(command: &str, bridge: &Path) -> &'static str {
    if command.trim().is_empty() {
        return "limits.drawer.sl_empty";
    }
    let command = command.replace('\\', "/").to_lowercase();
    let current = bridge.to_string_lossy().replace('\\', "/").to_lowercase();
    if command.contains(BRIDGE_EXE) && !command.contains(&current) {
        "limits.drawer.sl_other_folder"
    } else {
        "limits.drawer.sl_foreign"
    }
}

fn setup_error_note(error: SetupError) -> Notice {
    let io = |key: &str, kind: std::io::ErrorKind| tr_args(key, &[("kind", &kind.to_string())]);
    let reason = match error {
        SetupError::Read(kind) => io("limits.drawer.sl_err.read", kind),
        SetupError::Invalid => tr("limits.drawer.sl_err.invalid"),
        SetupError::Duplicate => tr("limits.drawer.sl_err.duplicate"),
        SetupError::Link => tr("limits.drawer.sl_err.link"),
        SetupError::UnsafePath => tr("limits.drawer.sl_err.unsafe_path"),
        SetupError::Changed => tr("limits.drawer.sl_err.changed"),
        SetupError::Backup(kind) => io("limits.drawer.sl_err.backup", kind),
        SetupError::Write(kind) => io("limits.drawer.sl_err.write", kind),
    };
    Notice { kind: NoticeKind::Error, text: tr_args("limits.drawer.sl_error", &[("reason", &reason)]) }
}

fn info(key: &str) -> Notice {
    Notice { kind: NoticeKind::Info, text: tr(key) }
}

/// The "set up" button. Without the bridge exe nothing is written: the entry would point nowhere.
fn setup_click(paths: &StatusLinePaths, now: i64) -> Notice {
    if !paths.bridge.is_file() {
        return Notice { kind: NoticeKind::Error, text: tr_args("limits.drawer.sl_no_bridge", &[("file", BRIDGE_EXE)]) };
    }
    match statusline_setup::install(&paths.settings, &paths.bridge, &paths.data_dir, now) {
        Ok(InstallOutcome::Installed) => info("limits.drawer.sl_done"),
        Ok(InstallOutcome::AlreadyOurs) => info("limits.drawer.sl_already"),
        Ok(InstallOutcome::Foreign { .. }) => info("limits.drawer.sl_unchanged"),
        Err(e) => setup_error_note(e),
    }
}

/// The "remove" button.
fn remove_click(paths: &StatusLinePaths, now: i64) -> Notice {
    match statusline_setup::remove(&paths.settings, &paths.bridge, now) {
        Ok(RemoveOutcome::Removed) => info("limits.drawer.sl_removed"),
        Ok(RemoveOutcome::NothingToRemove | RemoveOutcome::NotOurs) => info("limits.drawer.sl_unchanged"),
        Ok(RemoveOutcome::Edited) => info("limits.drawer.sl_edited"),
        Err(e) => setup_error_note(e),
    }
}

/// The usage request choice. `flag` is what the poller reads. Anything but "always" clears it first,
/// so no token is read even when the choice cannot be saved; "always" sets it only after saving.
fn apply_api_choice(settings_path: Option<&Path>, flag: &AtomicBool, choice: LimitsChoice) -> Result<Settings, String> {
    if choice != LimitsChoice::Always {
        flag.store(false, Ordering::SeqCst);
    }
    let Some(path) = settings_path else {
        return Err(tr("drawer.settings_unavailable"));
    };
    let saved = update_settings(path, |s| {
        Ok(Settings {
            limits_api_enabled: choice == LimitsChoice::Always,
            limits_api_off: choice == LimitsChoice::Off,
            ..s.clone()
        })
    })?;
    if choice == LimitsChoice::Always {
        flag.store(true, Ordering::SeqCst);
    }
    Ok(saved)
}

/// The line under the choice. It says what the last attempt did, never a value.
fn api_state_line(choice: LimitsChoice, on: bool, last: Option<ApiState>) -> String {
    let text = if on {
        api_state_text(last.unwrap_or(ApiState::Ok))
    } else if choice == LimitsChoice::Auto {
        tr("limits.api.waiting")
    } else {
        api_state_text(ApiState::Off)
    };
    tr_args("limits.drawer.api_state", &[("state", &text)])
}

fn open_lang_folder() -> Result<(), String> {
    let dir = crate::i18n::app_lang_dir().ok_or_else(|| tr("drawer.err.lang_dir_unknown"))?;
    let root = crate::proc_env::windows_dir();
    open_folder_command(root.as_deref(), &dir)?
        .spawn()
        .map(drop)
        .map_err(|e| tr_args("drawer.err.explorer_failed", &[("kind", &e.kind().to_string())]))
}

/// Cubic ease-out of the slide.
fn ease(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(3)
}

/// Validates the FreeLLM address field. Empty input clears the stored address (`Ok(None)`, so the
/// default `freellm::DEFAULT_URL` is used); valid input comes back canonicalised (`Ok(Some(..))`);
/// anything else is the reason the field was not saved.
pub fn validate_freellm_input(s: &str) -> Result<Option<String>, freellm::UrlError> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    freellm::parse_local_url(trimmed).map(|u| Some(u.to_base_url()))
}

/// Text for a `validate_freellm_input` error.
fn freellm_url_error_text(e: freellm::UrlError) -> String {
    tr(match e {
        freellm::UrlError::Empty => "drawer.freellm_url.err.empty",
        freellm::UrlError::Scheme => "drawer.freellm_url.err.scheme",
        freellm::UrlError::Host => "drawer.freellm_url.err.host",
        freellm::UrlError::Port => "drawer.freellm_url.err.port",
        freellm::UrlError::Userinfo => "drawer.freellm_url.err.userinfo",
        freellm::UrlError::Path => "drawer.freellm_url.err.path",
    })
}

/// A vault checkbox toggle, applied through `Settings::set_vault_customer` (never reimplementing
/// its inverted-list logic here).
pub fn toggle_vault_customer(settings: &Settings, path: &str, customer: bool) -> Settings {
    let mut out = settings.clone();
    out.set_vault_customer(path, customer);
    out
}

/// Short label for a vault row: its folder name, or the vault id when the path has none.
/// Equivalent to `cockpit::vault_label` (private there; duplicated here rather than sharing a
/// module for one small function).
fn vault_label(v: &Vault) -> String {
    v.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| v.id.clone())
}

/// Egui memory id of the FreeLLM address field's in-progress text. There is no settings-backed
/// buffer for this field (unlike the amount fields in `AppState`); it survives frames the same way
/// `details::animated_area`'s measured height does, through egui's own per-id temp storage.
fn freellm_url_field_id() -> egui::Id {
    egui::Id::unique("drawer-freellm-url")
}

/// One collapsible card of the drawer. `force_open` opens it for this frame. Returns the card and how
/// far it is open (0 to 1).
fn section(
    ui: &mut egui::Ui,
    key: &str,
    title: &str,
    force_open: bool,
    body: impl FnOnce(&mut egui::Ui),
) -> (egui::Response, f32) {
    let mut openness = 0.0;
    let card = egui::Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let response = egui::CollapsingHeader::new(RichText::new(title.to_uppercase()).size(11.0).strong().color(CYAN))
                .id_salt(("drawer-section", key))
                .open(force_open.then_some(true))
                .show_unindented(ui, |ui| {
                    ui.add_space(2.0);
                    body(ui);
                });
            openness = response.openness;
            let header = response.header_response;
            if header.hovered() || header.has_focus() {
                let ring = header.rect.expand2(vec2(4.0, 2.0));
                ui.painter().rect_stroke(ring, CornerRadius::same(6), Stroke::new(1.5, CYAN), StrokeKind::Inside);
            }
        })
        .response;
    (card, openness)
}

/// The end of a long path: its folder and file name.
fn short_path(path: &Path) -> PathBuf {
    let parts: Vec<_> = path.components().collect();
    match parts.len() {
        0..=3 => path.to_path_buf(),
        n => std::iter::once(std::ffi::OsStr::new("…")).chain(parts[n - 2..].iter().map(|c| c.as_os_str())).collect(),
    }
}

fn hint(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).size(12.0).color(MUTED)));
}

fn warn(ui: &mut egui::Ui, text: &str) {
    ui.add(egui::Label::new(RichText::new(text).color(AMBER)));
}

/// The result message of one field, directly under it. Errors amber, confirmations cyan (green is
/// reserved for "Max, started by the app").
fn field_note(ui: &mut egui::Ui, note: Option<&Notice>) {
    if let Some(note) = note {
        let color = if note.kind == NoticeKind::Error { AMBER } else { CYAN };
        ui.add(egui::Label::new(RichText::new(&note.text).color(color)));
    }
}

/// A one-line amount field that commits on Enter or blur, only when edited and changed. Esc reverts it.
/// Returns true when the caller should save now.
fn amount_field(ui: &mut egui::Ui, input: &mut String, edited: &mut bool, current: &str, hint_text: &str) -> bool {
    let r = ui.add(egui::TextEdit::singleline(input).hint_text(hint_text).desired_width(120.0));
    if r.changed() {
        *edited = true;
    }
    if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
        *input = current.to_string();
        *edited = false;
        return false;
    }
    let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
    should_commit(*edited, r.lost_focus(), enter, input, current)
}

impl CerberusApp {
    /// Opens the drawer, optionally scrolled to a section, and makes sure a frame is drawn for it.
    pub(super) fn open_drawer(&mut self, ctx: &egui::Context, at: Option<Section>) {
        self.drawer_open = true;
        if at.is_some() {
            self.drawer_scroll = at;
        }
        ctx.request_repaint();
    }

    fn note(&self, key: NoteKey) -> Option<&Notice> {
        self.notes.get(&key)
    }

    fn set_note(&mut self, key: NoteKey, kind: NoticeKind, text: impl Into<String>) {
        self.notes.insert(key, Notice { kind, text: text.into() });
    }

    // ---- state changes (unchanged behaviour) -----------------------------------------------------

    fn save_key(&mut self, ctx: &egui::Context, slot: Slot) {
        // Take the text out of the field while saving; on failure it goes back so the user can fix it.
        let input = std::mem::take(self.input_mut(slot));
        match super::save_key(&*self.store, slot, &input) {
            Ok(()) => {
                wipe_key_field(ctx, key_field_id(slot), self.input_mut(slot));
                self.state.refresh_keys(&*self.store);
                let key = match slot {
                    Slot::ApiKey => "drawer.key_saved.api",
                    Slot::AdminKey => "drawer.key_saved.admin",
                    Slot::FreeLlmKey => "drawer.key_saved.freellm",
                };
                self.set_note(slot_note(slot), NoticeKind::Info, tr(key));
            }
            Err(msg) => {
                *self.input_mut(slot) = input;
                self.set_note(slot_note(slot), NoticeKind::Error, msg);
            }
        }
    }

    fn delete_key(&mut self, ctx: &egui::Context, slot: Slot) {
        wipe_key_field(ctx, key_field_id(slot), self.input_mut(slot));
        match self.store.delete(slot) {
            Ok(()) => {
                self.state.refresh_keys(&*self.store);
                let key = match slot {
                    Slot::ApiKey => "drawer.key_deleted.api",
                    Slot::AdminKey => "drawer.key_deleted.admin",
                    Slot::FreeLlmKey => "drawer.key_deleted.freellm",
                };
                self.set_note(slot_note(slot), NoticeKind::Info, tr(key));
            }
            Err(e) => self.set_note(slot_note(slot), NoticeKind::Error, e.to_string()),
        }
    }

    pub(super) fn apply_paths_action(&mut self, ctx: &egui::Context, action: PathsAction) {
        let key = match action {
            PathsAction::Browse(f) | PathsAction::Save(f) | PathsAction::Reset(f) => match f {
                crate::paths_ui::Field::Obsidian => NoteKey::Obsidian,
                crate::paths_ui::Field::Logs => NoteKey::Logs,
            },
        };
        if let PathsAction::Browse(field) = action {
            self.paths.browse(field, ctx);
            return;
        }
        let Some(path) = self.state.settings_path.clone() else {
            self.set_note(key, NoticeKind::Error, tr("drawer.settings_unavailable"));
            return;
        };
        match self.paths.apply(action, &path) {
            Ok(settings) => {
                self.state.settings = settings;
                let text = match key {
                    NoteKey::Obsidian => tr("drawer.saved.obsidian"),
                    _ => tr("drawer.saved.logs"),
                };
                self.set_note(key, NoticeKind::Info, text);
            }
            Err(text) => self.set_note(key, NoticeKind::Error, text),
        }
    }

    /// Reads `obsidian.json` for the "Vaults" section. Only when the drawer opens, never per frame.
    /// Only paths and labels are used from it: each checkbox state comes from the in-memory
    /// `Settings::vault_is_customer`, so a toggle needs no re-read.
    fn reload_drawer_vaults(&mut self) {
        let vault_settings = vaults::VaultSettings {
            freellm_allow_customer_vaults: self.state.settings.freellm_allow_customer_vaults,
            vaults_without_customer_data: self.state.settings.vaults_without_customer_data.clone(),
            last_started_vault: self.state.settings.last_started_vault.clone(),
        };
        self.drawer_vaults =
            vaults::obsidian_json_path().map(|p| vaults::read_vaults(&p, &vault_settings)).unwrap_or_default();
    }

    /// Reads Claude's `settings.json` again. Only when the drawer opens and after a click, never per
    /// frame.
    fn reload_status_line(&mut self) {
        self.drawer_status_line = real_status_line_paths().map(StatusLineView::read);
    }

    fn choose_limits_api(&mut self, ctx: &egui::Context, choice: LimitsChoice) {
        self.auto_limits.chose(choice);
        match apply_api_choice(self.state.settings_path.as_deref(), &self.limits_api, choice) {
            Ok(settings) => {
                self.auto_limits.saved(choice);
                self.state.settings = settings;
                self.notes.remove(&NoteKey::LimitsApi);
            }
            Err(text) => self.set_note(NoteKey::LimitsApi, NoticeKind::Error, text),
        }
        self.sync_limits_switch();
        ctx.request_repaint();
    }

    /// The two optional sources of the Max limits: the usage request and the status line.
    fn draw_max_limits_section(&mut self, ui: &mut egui::Ui, can_save: bool) {
        let found = self.drawer_status_line.clone();
        if found.is_none() {
            warn(ui, &tr("limits.drawer.no_claude"));
        }

        // The buttons show the choice, not what the poller does right now. "Off" stays clickable
        // whatever else is broken.
        let chosen = self.auto_limits.effective(self.state.settings.limits_choice());
        ui.label(tr("limits.drawer.api_switch"));
        for (choice, label) in [
            (LimitsChoice::Auto, "limits.drawer.api_auto"),
            (LimitsChoice::Always, "limits.drawer.api_always"),
            (LimitsChoice::Off, "limits.drawer.api_never"),
        ] {
            let usable = choice == LimitsChoice::Off || (can_save && found.is_some());
            let button = egui::RadioButton::new(chosen == choice, tr(label));
            // Clicking the selected button again saves it, after a save that failed.
            let unsaved = self.state.settings.limits_choice() != choice;
            if ui.add_enabled(usable, button).clicked() && (chosen != choice || unsaved) {
                self.choose_limits_api(ui.ctx(), choice);
            }
        }
        hint(ui, &tr("limits.drawer.api_explain"));
        hint(ui, &api_state_line(chosen, self.limits_api.load(Ordering::SeqCst), self.limits.api_state()));
        field_note(ui, self.note(NoteKey::LimitsApi));

        ui.add_space(6.0);
        hint(ui, &tr("limits.drawer.sl_explain"));
        let Some(StatusLineView { paths, state, outdated, call }) = found else { return };
        match &state {
            StatusLineState::Foreign { command } => {
                let key = foreign_hint_key(command, &paths.bridge);
                let by_hand = key == "limits.drawer.sl_foreign";
                let mono = |text: &str, color| {
                    egui::Label::new(RichText::new(text).monospace().size(11.0).color(color)).selectable(true)
                };
                warn(ui, &tr(key));
                if !command.trim().is_empty() {
                    if by_hand {
                        hint(ui, &tr("limits.drawer.sl_yours"));
                    }
                    ui.add(mono(command, MUTED));
                }
                if let Some(call) = call.filter(|_| by_hand) {
                    hint(ui, &tr("limits.drawer.sl_call"));
                    ui.add(mono(&call, TEXT));
                }
            }
            StatusLineState::Ours if outdated => warn(ui, &tr("limits.drawer.sl_outdated")),
            StatusLineState::Edited => warn(ui, &tr("limits.drawer.sl_edited")),
            StatusLineState::Unreadable => warn(ui, &tr("limits.drawer.sl_unreadable")),
            _ => {}
        }
        let buttons = status_line_buttons(&state);
        let (mut setup, mut remove) = (false, false);
        ui.horizontal_wrapped(|ui| {
            setup = ui.add_enabled(buttons.setup, egui::Button::new(tr("limits.drawer.sl_setup"))).clicked();
            remove = ui.add_enabled(buttons.remove, egui::Button::new(tr("limits.drawer.sl_remove"))).clicked();
        });
        if setup || remove {
            let now = Utc::now().timestamp();
            let note = if setup { setup_click(&paths, now) } else { remove_click(&paths, now) };
            self.notes.insert(NoteKey::StatusLine, note);
            self.reload_status_line();
            ui.ctx().request_repaint();
        }
        field_note(ui, self.note(NoteKey::StatusLine));
    }

    /// Reads the language folder again. Only when the drawer opens, never per frame.
    fn rescan_languages(&mut self) {
        self.lang_problems = crate::i18n::app_lang_dir().as_deref().map(crate::i18n::scan_folder).unwrap_or_default();
        self.languages = crate::i18n::available();
    }

    fn apply_language(&mut self, code: &str) {
        match choose_language(self.state.settings_path.as_deref(), code) {
            Ok(settings) => {
                self.state.settings = settings;
                self.notes.remove(&NoteKey::Language);
            }
            Err(text) => self.set_note(NoteKey::Language, NoticeKind::Error, text),
        }
        // The language changed for this session either way: the tray menu follows at once (the tooltip
        // is rebuilt on the next poll) and the reasons of skipped files are worded again.
        if let Some(tray) = self.tray.as_mut() {
            tray.set_language_texts();
        }
        self.rescan_languages();
    }

    /// Switches how keys are stored, at once, in both directions. On error nothing changed.
    fn apply_plaintext(&mut self, on: bool) {
        let Some(path) = self.state.settings_path.clone() else {
            self.set_note(NoteKey::Plaintext, NoticeKind::Error, tr("drawer.settings_unavailable"));
            return;
        };
        match crate::config_store::set_plaintext(&path, on) {
            Ok(settings) => {
                self.state.settings = settings;
                self.state.refresh_keys(&*self.store);
                let text = tr(if on { "drawer.plaintext.on" } else { "drawer.plaintext.off" });
                self.set_note(NoteKey::Plaintext, NoticeKind::Info, text);
            }
            Err(text) => self.set_note(NoteKey::Plaintext, NoticeKind::Error, text),
        }
    }

    /// The warning before plain text is switched on, in the style of the update confirmation.
    pub(super) fn draw_plaintext_confirm(&mut self, ctx: &egui::Context) {
        if !self.plaintext_confirm_open {
            return;
        }
        let mut answer = None;
        egui::Modal::new(egui::Id::unique("confirm-plaintext")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.heading(tr("drawer.plaintext.title"));
            ui.label(plaintext_warning());
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button(tr("drawer.plaintext.confirm")).clicked() {
                    answer = Some(true);
                }
                if ui.button(tr("button.cancel")).clicked() {
                    answer = Some(false);
                }
            });
        });
        match answer {
            Some(true) => {
                self.plaintext_confirm_open = false;
                self.apply_plaintext(true);
            }
            Some(false) => self.plaintext_confirm_open = false,
            None => {}
        }
    }

    /// Applies a validated FreeLLM address (`None` clears it, falling back to `freellm::DEFAULT_URL`).
    fn apply_freellm_url(&mut self, value: Option<String>) {
        let Some(path) = self.state.settings_path.clone() else {
            self.set_note(NoteKey::FreeLlmUrl, NoticeKind::Error, tr("drawer.settings_unavailable"));
            return;
        };
        match update_settings(&path, |s| Ok(Settings { freellm_url: value.clone(), ..s.clone() })) {
            Ok(settings) => {
                self.state.settings = settings;
                self.notes.remove(&NoteKey::FreeLlmUrl);
            }
            Err(text) => self.set_note(NoteKey::FreeLlmUrl, NoticeKind::Error, text),
        }
    }

    /// The "FreeLLM darf Vaults mit Kundendaten öffnen" switch, applies at once.
    fn apply_freellm_allow_customer_vaults(&mut self, on: bool) {
        let Some(path) = self.state.settings_path.clone() else {
            self.set_note(NoteKey::FreeLlmAllow, NoticeKind::Error, tr("drawer.settings_unavailable"));
            return;
        };
        match update_settings(&path, |s| Ok(Settings { freellm_allow_customer_vaults: on, ..s.clone() })) {
            Ok(settings) => {
                self.state.settings = settings;
                self.notes.remove(&NoteKey::FreeLlmAllow);
            }
            Err(text) => self.set_note(NoteKey::FreeLlmAllow, NoticeKind::Error, text),
        }
    }

    /// A vault's "enthält Kundendaten" checkbox, through `toggle_vault_customer` (which itself only
    /// calls `Settings::set_vault_customer`, never reimplementing the inverted-list logic).
    fn apply_vault_customer_toggle(&mut self, path: String, customer: bool) {
        let Some(settings_path) = self.state.settings_path.clone() else {
            self.set_note(NoteKey::Vaults, NoticeKind::Error, tr("drawer.settings_unavailable"));
            return;
        };
        match update_settings(&settings_path, |s| Ok(toggle_vault_customer(s, &path, customer))) {
            Ok(settings) => {
                self.state.settings = settings;
                self.notes.remove(&NoteKey::Vaults);
            }
            Err(text) => self.set_note(NoteKey::Vaults, NoticeKind::Error, text),
        }
    }

    /// "Check for updates" applies at once, through the same safe save as every other setting.
    fn apply_check_updates(&mut self, on: bool) {
        let Some(path) = self.state.settings_path.clone() else {
            self.set_note(NoteKey::Updates, NoticeKind::Error, tr("drawer.settings_unavailable"));
            return;
        };
        match update_settings(&path, |s| Ok(crate::settings::Settings { check_updates: on, ..s.clone() })) {
            Ok(settings) => {
                self.state.settings = settings;
                self.notes.remove(&NoteKey::Updates);
                self.update.settings_changed();
            }
            Err(text) => self.set_note(NoteKey::Updates, NoticeKind::Error, text),
        }
    }

    fn apply_check_claude_updates(&mut self, on: bool) {
        let Some(path) = self.state.settings_path.clone() else {
            self.set_note(NoteKey::Updates, NoticeKind::Error, tr("drawer.settings_unavailable"));
            return;
        };
        match update_settings(&path, |s| Ok(crate::settings::Settings { check_claude_updates: on, ..s.clone() })) {
            Ok(settings) => {
                self.state.settings = settings;
                self.notes.remove(&NoteKey::Updates);
                self.claude.settings_changed();
            }
            Err(text) => self.set_note(NoteKey::Updates, NoticeKind::Error, text),
        }
    }

    pub(super) fn apply_settings_action(&mut self, action: SettingsAction) {
        let key = action.note_key();
        let Some(path) = self.state.settings_path.clone() else {
            self.set_note(key, NoticeKind::Error, tr("drawer.settings_unavailable"));
            return;
        };
        let now = Utc::now();
        let st = &self.state;
        let result = update_settings(&path, |s| match &action {
            SettingsAction::Baseline => with_baseline(s, &st.baseline_input, now),
            SettingsAction::TopUp => with_topup(s, &st.topup_input, now),
            SettingsAction::Remove(entry) => without_topup(s, entry).ok_or_else(|| tr("drawer.topup_gone")),
            SettingsAction::Budget => with_limits(s, Some(st.budget_input.as_str()), None),
            SettingsAction::LowBalance => with_limits(s, None, Some(st.low_balance_input.as_str())),
        });
        match result {
            Ok(settings) => {
                self.state.settings = settings;
                let s = &self.state.settings;
                match action {
                    SettingsAction::Baseline => {
                        self.state.baseline_input = amount_input(s.baseline.as_ref().map(|b| b.amount_nano));
                        self.state.baseline_edited = false;
                    }
                    SettingsAction::TopUp => self.state.topup_input.clear(),
                    SettingsAction::Budget => {
                        self.state.budget_input = amount_input(s.monthly_budget_nano);
                        self.state.budget_edited = false;
                    }
                    SettingsAction::LowBalance => {
                        self.state.low_balance_input = amount_input(s.low_balance_nano);
                        self.state.low_balance_edited = false;
                    }
                    SettingsAction::Remove(_) => {}
                }
                self.set_note(key, NoticeKind::Info, tr("drawer.saved.cards"));
            }
            Err(text) => self.set_note(key, NoticeKind::Error, text),
        }
    }

    // ---- drawing ---------------------------------------------------------------------------------

    /// Backdrop and panel. `body` is the area below the top bar and the banner strip.
    pub(super) fn draw_drawer(&mut self, ctx: &egui::Context, body: egui::Rect) {
        if self.drawer_open && !self.drawer_was_open {
            self.rescan_languages();
            self.reload_drawer_vaults();
            self.reload_status_line();
        }
        self.drawer_was_open = self.drawer_open;
        let t = ctx.animate_bool_with_time(egui::Id::unique("settings-drawer"), self.drawer_open, SLIDE_SECONDS);
        if t <= 0.0 {
            return;
        }
        let width = drawer_width(body.width());
        let x = body.right() - width * ease(t);

        // Backdrop: dims the cockpit and swallows every click on it.
        egui::Area::new(egui::Id::unique("drawer-backdrop"))
            .order(Order::Middle)
            .fixed_pos(body.min)
            .constrain(false)
            .show(ctx, |ui| {
                let (rect, response) = ui.allocate_exact_size(body.size(), Sense::click());
                ui.painter().rect_filled(rect, 0.0, BG.gamma_multiply(0.55 * t));
                if response.clicked() {
                    self.drawer_open = false;
                }
            });

        egui::Area::new(egui::Id::unique("drawer-panel"))
            .order(Order::Foreground)
            .fixed_pos(egui::pos2(x, body.top()))
            .constrain(false)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(DRAWER_FILL)
                    .inner_margin(Margin::same(PAD))
                    .shadow(Shadow { offset: [-6, 0], blur: 20, spread: 0, color: egui::Color32::from_black_alpha(110) })
                    .show(ui, |ui| {
                        let inner = vec2(width - 2.0 * f32::from(PAD), body.height() - 2.0 * f32::from(PAD));
                        ui.set_min_size(inner);
                        ui.set_max_size(inner);
                        let edge = ui.max_rect().expand(f32::from(PAD));
                        ui.painter().vline(edge.left(), edge.y_range(), Stroke::new(1.0, DRAWER_EDGE));
                        self.drawer_contents(ui);
                    });
            });
    }

    fn drawer_contents(&mut self, ui: &mut egui::Ui) {
        ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
        // Footer first (bottom-up), so the scroll area takes the rest.
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            let full = self.state.settings_path.as_deref();
            let plain = self.state.settings.keys_plaintext;
            let shown = footer_text(full.map(short_path).as_deref(), plain);
            ui.add(egui::Label::new(RichText::new(shown).size(11.0).color(MUTED)))
                .on_hover_text(footer_text(full, plain));
            ui.add(egui::Separator::default().spacing(4.0));
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr("ui.settings")).size(14.0).strong().color(TEXT));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let close = egui::Button::new(RichText::new("✕").size(13.0).color(MUTED)).frame(false);
                        if ui.add(close).on_hover_text(tr("button.close")).clicked() {
                            self.drawer_open = false;
                        }
                    });
                });
                ui.add_space(2.0);
                egui::ScrollArea::vertical().id_salt("drawer-scroll").auto_shrink([false, false]).show(ui, |ui| {
                    // Leave room for the scrollbar so no row runs under it.
                    ui.set_width(ui.available_width() - 10.0);
                    self.drawer_sections(ui);
                });
            });
        });
    }

    fn drawer_sections(&mut self, ui: &mut egui::Ui) {
        let broken = self.state.snapshot.as_ref().is_some_and(|s| s.settings_error.is_some());
        let can_save = !broken && self.state.settings_path.is_some();
        if broken {
            let text = match &self.state.settings_path {
                Some(p) => tr_args("drawer.broken_settings", &[("path", &p.display().to_string())]),
                None => tr("drawer.broken_settings_nopath"),
            };
            warn(ui, &text);
        } else if self.state.settings_path.is_none() {
            warn(ui, &tr("drawer.no_localappdata"));
        }

        section(ui, "language", &tr("drawer.section.language"), false, |ui| self.draw_language_section(ui));

        section(ui, "keys", &tr("drawer.section.keys"), false, |ui| {
            ui.label(tr("drawer.api_key"));
            self.draw_key_row(ui, Slot::ApiKey, "sk-ant-…");
            hint(ui, &tr_args("drawer.api_key.hint", &[("button", &tr("tile.api.title"))]));
            ui.add_space(6.0);
            ui.label(tr("drawer.admin_key"));
            self.draw_key_row(ui, Slot::AdminKey, "sk-ant-admin01-…");
            hint(ui, &tr("drawer.admin_key.hint"));
            ui.add_space(6.0);
            ui.add_enabled_ui(can_save, |ui| {
                let mut on = self.state.settings.keys_plaintext;
                if ui.checkbox(&mut on, tr("drawer.plaintext.checkbox")).changed() {
                    if on {
                        self.plaintext_confirm_open = true;
                    } else {
                        self.apply_plaintext(false);
                    }
                }
            });
            hint(ui, &plaintext_hint());
            field_note(ui, self.note(NoteKey::Plaintext));
        });

        section(ui, "freellm", &tr("drawer.section.freellm"), false, |ui| self.draw_freellm_section(ui, can_save));

        section(ui, "vaults", &tr("drawer.section.vaults"), false, |ui| self.draw_vaults_section(ui, can_save));

        let to_balance = self.drawer_scroll == Some(Section::Balance);
        let (balance, openness) = section(ui, "balance", &tr("drawer.section.balance"), to_balance, |ui| {
            ui.add_enabled_ui(can_save, |ui| self.draw_balance_section(ui));
        });
        if to_balance {
            // Scroll along while the card opens: before that there is little to scroll.
            balance.scroll_to_me(Some(Align::TOP));
            if openness >= 1.0 {
                self.drawer_scroll = None;
            }
        }

        section(ui, "limits", &tr("drawer.section.limits"), false, |ui| {
            ui.add_enabled_ui(can_save, |ui| self.draw_limits_section(ui));
            let api = self.state.snapshot.as_ref().and_then(|s| s.api.as_ref());
            if let Some(text) = inert_limits_hint(api) {
                warn(ui, &text);
            }
        });

        section(ui, "max-limits", &tr("drawer.section.max_limits"), false, |ui| {
            self.draw_max_limits_section(ui, can_save)
        });

        section(ui, "paths", &tr("ui.paths"), false, |ui| {
            let notes = [self.notes.get(&NoteKey::Obsidian), self.notes.get(&NoteKey::Logs)]
                .map(|n| n.map(|n| RowNote { error: n.kind == NoticeKind::Error, text: n.text.as_str() }));
            // `notes` borrows `self.notes`; the action is applied after the borrow ends.
            let action = self.paths.draw(ui, can_save, notes);
            if let Some(action) = action {
                self.apply_paths_action(ui.ctx(), action);
            }
        });

        section(ui, "about", &tr("drawer.section.about"), false, |ui| {
            let launch_running = self.launch_running();
            let check_updates = self.state.settings.check_updates;
            if let Some(on) = self.update.draw_about(ui, check_updates, can_save, !broken, launch_running) {
                self.apply_check_updates(on);
            }
            if !broken {
                ui.add_space(4.0);
                ui.add_enabled_ui(can_save, |ui| {
                    let mut on = self.state.settings.check_claude_updates;
                    if ui.checkbox(&mut on, tr("toggle.check_claude_updates")).changed() {
                        self.apply_check_claude_updates(on);
                    }
                });
            }
            field_note(ui, self.note(NoteKey::Updates));
        });
        ui.add_space(8.0);
    }

    fn draw_language_section(&mut self, ui: &mut egui::Ui) {
        let current = crate::i18n::current_code();
        let shown = self
            .languages
            .iter()
            .find(|l| l.code.eq_ignore_ascii_case(&current))
            .map_or_else(|| current.clone(), |l| l.name.clone());
        let saved = self.state.settings.language.clone();
        let mut chosen = None;
        let mut open_folder = false;
        ui.horizontal_wrapped(|ui| {
            egui::ComboBox::from_id_salt("language-choice").selected_text(shown).width(170.0).show_ui(ui, |ui| {
                for lang in &self.languages {
                    let is_current = lang.code.eq_ignore_ascii_case(&current);
                    if ui.selectable_label(is_current, &lang.name).clicked() {
                        // Only a pick that is both saved and in use is a no-op; a failed save or the
                        // system default in use is applied (and pinned) by the pick.
                        if !language_pick_is_noop(saved.as_deref(), &current, &lang.code) {
                            chosen = Some(lang.code.clone());
                        }
                    }
                }
            });
            open_folder = ui.button(tr("drawer.lang.open_folder")).clicked();
        });
        if let Some(code) = chosen {
            self.apply_language(&code);
        }
        if open_folder {
            match open_lang_folder() {
                Ok(()) => {
                    self.notes.remove(&NoteKey::Language);
                }
                Err(text) => self.set_note(NoteKey::Language, NoticeKind::Error, text),
            }
        }
        field_note(ui, self.note(NoteKey::Language));
        for problem in &self.lang_problems {
            ui.add(egui::Label::new(RichText::new(format!("{}: {}", problem.file, problem.reason)).size(12.0).color(AMBER)));
        }
        hint(ui, &tr("drawer.lang.hint"));
    }

    fn draw_key_row(&mut self, ui: &mut egui::Ui, slot: Slot, hint_text: &str) {
        let (stored, undecryptable) = match slot {
            Slot::ApiKey => (self.state.key_stored, self.state.key_undecryptable),
            Slot::AdminKey => (self.state.admin_key_stored, self.state.admin_key_undecryptable),
            Slot::FreeLlmKey => (self.state.freellm_key_stored, self.state.freellm_key_undecryptable),
        };
        let id = key_field_id(slot);
        let status_color = if undecryptable {
            AMBER
        } else if stored == Some(true) {
            CYAN
        } else {
            MUTED
        };
        ui.add(egui::Label::new(RichText::new(key_status_line(stored, undecryptable)).color(status_color)));
        let mut save = false;
        let mut delete = false;
        let input = self.input_mut(slot);
        ui.add(
            egui::TextEdit::singleline(input)
                .id(id)
                .password(true)
                .hint_text(hint_text)
                .desired_width(ui.available_width()),
        );
        let empty = input.is_empty();
        ui.horizontal_wrapped(|ui| {
            save = ui.add_enabled(!empty, egui::Button::new(tr("button.save"))).clicked();
            delete = ui
                .add_enabled(delete_enabled(stored, undecryptable), egui::Button::new(tr("button.delete")))
                .clicked();
        });
        field_note(ui, self.note(slot_note(slot)));
        if save {
            self.save_key(ui.ctx(), slot);
        }
        if delete {
            self.delete_key(ui.ctx(), slot);
        }
    }

    /// Address field (validated, invalid values are shown but never stored), key row and the
    /// "allow customer vaults" switch.
    fn draw_freellm_section(&mut self, ui: &mut egui::Ui, can_save: bool) {
        ui.label(tr("drawer.freellm_url.label"));
        let id = freellm_url_field_id();
        let current = self.state.settings.freellm_url.clone();
        let mut input: String = ui.data(|d| d.get_temp(id)).unwrap_or_else(|| current.clone().unwrap_or_default());
        let r = ui.add_enabled(
            can_save,
            egui::TextEdit::singleline(&mut input).hint_text(freellm::DEFAULT_URL).desired_width(ui.available_width()),
        );
        if r.changed() {
            ui.data_mut(|d| d.insert_temp(id, input.clone()));
        }
        let edited = ui.data(|d| d.get_temp::<String>(id)).is_some();
        if r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            ui.data_mut(|d| d.remove::<String>(id));
        } else {
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if edited && (r.lost_focus() || enter) {
                match validate_freellm_input(&input) {
                    Ok(value) => {
                        ui.data_mut(|d| d.remove::<String>(id));
                        if value != current {
                            self.apply_freellm_url(value);
                        } else {
                            self.notes.remove(&NoteKey::FreeLlmUrl);
                        }
                    }
                    Err(e) => self.set_note(NoteKey::FreeLlmUrl, NoticeKind::Error, freellm_url_error_text(e)),
                }
            }
        }
        hint(ui, &tr_args("drawer.freellm_url.hint", &[("default", freellm::DEFAULT_URL)]));
        field_note(ui, self.note(NoteKey::FreeLlmUrl));

        ui.add_space(6.0);
        ui.label(tr("drawer.freellm_key"));
        self.draw_key_row(ui, Slot::FreeLlmKey, "freellm-…");
        hint(ui, &tr("drawer.freellm_key.hint"));

        ui.add_space(6.0);
        let mut allow = self.state.settings.freellm_allow_customer_vaults;
        if ui.add_enabled(can_save, egui::Checkbox::new(&mut allow, tr("drawer.freellm.allow_customer_vaults"))).changed()
        {
            self.apply_freellm_allow_customer_vaults(allow);
        }
        hint(ui, &tr("drawer.freellm.allow_customer_vaults.hint"));
        field_note(ui, self.note(NoteKey::FreeLlmAllow));
    }

    /// One checkbox per vault from `obsidian.json`, "enthält Kundendaten", checked unless the
    /// vault's path is in `vaults_without_customer_data` (`Settings::vault_is_customer`). An empty
    /// list shows a hint instead of an empty section.
    fn draw_vaults_section(&mut self, ui: &mut egui::Ui, can_save: bool) {
        if self.drawer_vaults.is_empty() {
            hint(ui, &tr("vault.drawer.empty"));
            return;
        }
        let mut toggled: Option<(String, bool)> = None;
        for v in &self.drawer_vaults {
            let path = vaults::vault_key(v);
            let mut customer = self.state.settings.vault_is_customer(&path);
            ui.horizontal_wrapped(|ui| {
                ui.label(vault_label(v));
                let changed = ui
                    .add_enabled(can_save, egui::Checkbox::new(&mut customer, tr("vault.drawer.customer_checkbox")))
                    .changed();
                if changed {
                    toggled = Some((path.clone(), customer));
                }
            });
        }
        if let Some((path, customer)) = toggled {
            self.apply_vault_customer_toggle(path, customer);
        }
        field_note(ui, self.note(NoteKey::Vaults));
    }

    fn draw_balance_section(&mut self, ui: &mut egui::Ui) {
        let mut action: Option<SettingsAction> = None;

        ui.label(tr("drawer.baseline.label"));
        let baseline = self.state.settings.baseline.clone();
        let current = amount_input(baseline.as_ref().map(|b| b.amount_nano));
        ui.horizontal_wrapped(|ui| {
            let st = &mut self.state;
            if amount_field(ui, &mut st.baseline_input, &mut st.baseline_edited, &current, &tr("drawer.baseline.example")) {
                action = Some(SettingsAction::Baseline);
            }
            match &baseline {
                Some(b) => {
                    let date = format_time_by(&b.at.with_timezone(&Local), "format.date", "%Y-%m-%d");
                    hint(ui, &tr_args("drawer.baseline.since", &[("date", &date)]));
                }
                None => hint(ui, &tr("drawer.baseline.unset")),
            }
        });
        hint(ui, &tr("drawer.baseline.hint"));
        field_note(ui, self.note(NoteKey::Baseline));

        ui.add_space(6.0);
        ui.label(tr("drawer.topups.label"));
        let topups = self.state.settings.topups.clone();
        if topups.is_empty() {
            hint(ui, &tr("drawer.topups.none"));
        }
        for topup in &topups {
            ui.horizontal_wrapped(|ui| {
                let date = format_time_by(&topup.at.with_timezone(&Local), "format.date", "%Y-%m-%d");
                ui.label(format!("{date} · {}", money(topup.amount_nano)));
                if ui.small_button(tr("button.remove")).clicked() {
                    action = Some(SettingsAction::Remove(topup.clone()));
                }
            });
        }
        field_note(ui, self.note(NoteKey::TopUps));
        ui.horizontal_wrapped(|ui| {
            let r = ui.add(egui::TextEdit::singleline(&mut self.state.topup_input).hint_text(tr_args("drawer.example", &[("value", "10")])).desired_width(120.0));
            // A top-up is added on Enter or the button, never on blur: half-typed text must not become money.
            let enter = r.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let add = ui.button(tr("button.add")).clicked();
            if (enter || add) && !self.state.topup_input.trim().is_empty() {
                action = Some(SettingsAction::TopUp);
            }
        });
        field_note(ui, self.note(NoteKey::TopUp));

        if let Some(action) = action {
            self.apply_settings_action(action);
        }
    }

    fn draw_limits_section(&mut self, ui: &mut egui::Ui) {
        let mut action: Option<SettingsAction> = None;
        let budget_now = amount_input(self.state.settings.monthly_budget_nano);
        let low_now = amount_input(self.state.settings.low_balance_nano);

        ui.label(tr("drawer.budget.label"));
        let st = &mut self.state;
        if amount_field(ui, &mut st.budget_input, &mut st.budget_edited, &budget_now, &tr_args("drawer.example", &[("value", "20")])) {
            action = Some(SettingsAction::Budget);
        }
        field_note(ui, self.notes.get(&NoteKey::Budget));

        ui.add_space(4.0);
        ui.label(tr("drawer.low_balance.label"));
        let st = &mut self.state;
        if amount_field(ui, &mut st.low_balance_input, &mut st.low_balance_edited, &low_now, &tr_args("drawer.example", &[("value", "10")])) {
            action = Some(SettingsAction::LowBalance);
        }
        field_note(ui, self.notes.get(&NoteKey::LowBalance));
        hint(ui, &tr("drawer.limits.hint"));

        if let Some(action) = action {
            self.apply_settings_action(action);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn drawer_slot_note_maps_every_slot() {
        assert_eq!(slot_note(Slot::ApiKey), NoteKey::ApiKey);
        assert_eq!(slot_note(Slot::AdminKey), NoteKey::AdminKey);
        assert_eq!(slot_note(Slot::FreeLlmKey), NoteKey::FreeLlmKey);
    }

    #[test]
    fn footer_names_the_config_not_the_credential_store() {
        let p = PathBuf::from(r"C:\Users\x\AppData\Local\CerberusUsage\settings.json");
        let text = footer_text(Some(&p), false);
        assert!(text.starts_with("Einstellungen: C:\\Users\\x"), "{text}");
        assert!(text.contains("settings.json") && text.ends_with("Keys: in dieser Datei, verschlüsselt"), "{text}");
        assert!(!text.contains("sk-ant") && !text.contains("Anmeldeinformationsspeicher"));
        assert!(footer_text(Some(&p), true).ends_with("Keys: in dieser Datei, im Klartext"));
        let none = footer_text(None, false);
        assert!(none.contains("LOCALAPPDATA") && none.contains("Keys: in dieser Datei"), "{none}");
        assert!(!none.contains("Anmeldeinformationsspeicher"), "{none}");
    }

    #[test]
    fn plaintext_texts_are_honest_about_what_encryption_protects_against() {
        // The warning names what becomes readable and where the copies end up.
        assert!(plaintext_warning().contains("lesbar") && plaintext_warning().contains("Backups"));
        // The default does not claim protection from other programs of the same Windows user.
        assert!(plaintext_hint().contains("mitgenommen") && plaintext_hint().contains("trotzdem lesen"));
        assert!(!plaintext_hint().contains('\u{2014}') && !plaintext_warning().contains('\u{2014}'));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("cu-drawer-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_language_choice_applies_at_once_and_is_saved() {
        crate::i18n::isolate();
        let dir = temp_dir("choice-ok");
        let path = dir.join("settings.json");
        let saved = choose_language(Some(&path), "en").unwrap();
        assert_eq!(saved.language.as_deref(), Some("en"));
        assert_eq!(crate::i18n::current_code(), "en");
        assert_eq!(crate::settings::load(&path).0.language.as_deref(), Some("en"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_save_still_changes_the_language_for_the_session_and_says_so() {
        crate::i18n::isolate();
        let dir = temp_dir("choice-broken");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{ not json").unwrap();
        // The text is worded in the language that was just chosen (here English).
        let err = choose_language(Some(&path), "en").unwrap_err();
        assert!(err.contains("applies only until the app is closed"), "{err}");
        assert_eq!(crate::i18n::current_code(), "en");
        assert_eq!(std::fs::read(&path).unwrap(), b"{ not json", "a broken file is never overwritten");
        let none = choose_language(None, "en").unwrap_err();
        assert!(none.contains("applies only until the app is closed"), "{none}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_language_error_is_worded_in_the_german_choice_too() {
        crate::i18n::isolate();
        let dir = temp_dir("choice-broken-de");
        let path = dir.join("settings.json");
        std::fs::write(&path, "{ not json").unwrap();
        let err = choose_language(Some(&path), "de").unwrap_err();
        assert!(err.contains("nur bis zum Beenden"), "{err}");
        let none = choose_language(None, "de").unwrap_err();
        assert!(none.contains("nur bis zum Beenden"), "{none}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn explorer_gets_the_folder_as_one_plain_argument() {
        let weird = PathBuf::from(r"C:\Users\a b\x & calc.exe\lang");
        let root = PathBuf::from(r"C:\Windows");
        let cmd = explorer_command(Some(&root), &weird).unwrap();
        // Absolute path in the Windows folder, not a bare name resolved from the app directory.
        assert_eq!(Path::new(cmd.get_program()), root.join("explorer.exe"));
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(args, [weird.as_os_str()]);
    }

    #[test]
    fn without_a_windows_folder_nothing_is_created_or_started() {
        assert!(explorer_command(None, Path::new("x")).is_none());
        let dir = temp_dir("noroot").join("lang");
        let err = open_folder_command(None, &dir).unwrap_err();
        assert!(err.contains("SystemRoot"), "{err}");
        assert!(!dir.exists());
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn a_pick_is_a_noop_only_when_saved_and_in_use() {
        assert!(language_pick_is_noop(Some("en"), "en", "en"));
        assert!(language_pick_is_noop(Some("EN"), "en", "en"));
        // Saved en, the save failed, session switched to de, user picks en again: must apply.
        assert!(!language_pick_is_noop(Some("en"), "de", "en"));
        // System default in use, nothing saved: the pick pins it.
        assert!(!language_pick_is_noop(None, "de", "de"));
        assert!(!language_pick_is_noop(Some("de"), "de", "en"));
    }

    #[test]
    fn a_foreign_key_can_be_deleted_but_a_broken_store_cannot() {
        assert!(delete_enabled(Some(true), false));
        assert!(delete_enabled(None, true));
        assert!(!delete_enabled(Some(false), false));
        assert!(!delete_enabled(None, false));
    }

    #[test]
    fn opening_the_language_folder_creates_it_when_missing() {
        let dir = temp_dir("open").join("lang");
        assert!(!dir.exists());
        let cmd = open_folder_command(Some(Path::new(r"C:\Windows")), &dir).unwrap();
        assert!(dir.is_dir());
        assert_eq!(cmd.get_args().count(), 1);
        let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    }

    #[test]
    fn a_long_path_is_shown_by_its_end() {
        let long = Path::new(r"C:\Users\x\AppData\Local\App\config\settings.json");
        assert_eq!(short_path(long), PathBuf::from("…").join("config").join("settings.json"));
        assert_eq!(short_path(Path::new(r"D:\s.json")), PathBuf::from(r"D:\s.json"));
    }

    #[test]
    fn ease_runs_from_zero_to_one() {
        assert_eq!(ease(0.0), 0.0);
        assert_eq!(ease(1.0), 1.0);
        assert!(ease(0.5) > 0.5);
        assert_eq!(ease(2.0), 1.0);
    }

    #[test]
    fn validate_freellm_input_cases() {
        assert_eq!(validate_freellm_input(""), Ok(None));
        assert_eq!(validate_freellm_input("   "), Ok(None));
        assert_eq!(validate_freellm_input(crate::freellm::DEFAULT_URL), Ok(Some(crate::freellm::DEFAULT_URL.to_string())));
        assert_eq!(validate_freellm_input("http://evil.test"), Err(crate::freellm::UrlError::Host));
        // Canonicalised: a non-default port on localhost still parses, scheme lowercase, no trailing slash.
        assert_eq!(validate_freellm_input(" http://localhost:9999/ "), Ok(Some("http://localhost:9999".to_string())));
    }

    #[test]
    fn freellm_url_error_texts_are_worded_per_reason() {
        use crate::freellm::UrlError;
        let scheme = freellm_url_error_text(UrlError::Scheme);
        let host = freellm_url_error_text(UrlError::Host);
        assert_ne!(scheme, host);
        assert!(!scheme.is_empty() && !host.is_empty());
    }

    /// Toggling off (not customer data) adds the path; toggling on (customer data) removes it;
    /// toggling off twice never duplicates the entry. Exercised entirely through
    /// `Settings::vault_is_customer`/`set_vault_customer` via `toggle_vault_customer`.
    #[test]
    fn vault_checkbox_toggle_updates_settings_list() {
        let path = r"C:\Vaults\Alpha";
        let s = Settings::default();
        assert!(s.vault_is_customer(path), "unknown path counts as customer by default");

        let off = toggle_vault_customer(&s, path, false);
        assert_eq!(off.vaults_without_customer_data, vec![path.to_string()]);
        assert!(!off.vault_is_customer(path));

        let off_again = toggle_vault_customer(&off, path, false);
        assert_eq!(off_again.vaults_without_customer_data.len(), 1, "no duplicates");

        let on = toggle_vault_customer(&off, path, true);
        assert!(on.vaults_without_customer_data.is_empty());
        assert!(on.vault_is_customer(path));
    }

    // ---- Max limits ------------------------------------------------------------------------------

    fn sl_paths(dir: &Path) -> StatusLinePaths {
        StatusLinePaths {
            settings: dir.join("claude").join("settings.json"),
            bridge: dir.join(BRIDGE_EXE),
            data_dir: dir.join("config"),
        }
    }

    #[test]
    fn drawer_state_buttons() {
        let buttons = |s: StatusLineState| {
            let b = status_line_buttons(&s);
            (b.setup, b.remove)
        };
        assert_eq!(buttons(StatusLineState::Free), (true, false));
        assert_eq!(buttons(StatusLineState::NoSettingsFile), (true, false));
        assert_eq!(buttons(StatusLineState::Ours), (false, true));
        assert_eq!(buttons(StatusLineState::Edited), (false, false));
        assert_eq!(buttons(StatusLineState::Foreign { command: "x".into() }), (false, false));
        assert_eq!(buttons(StatusLineState::Unreadable), (false, false));
    }

    #[test]
    fn a_bridge_from_another_app_folder_is_named_as_such() {
        let bridge = Path::new(r"C:\New\cerberus-usage-statusline.exe");
        for old in [r#""C:/Old/cerberus-usage-statusline.exe" --data-dir "C:/Old/config""#, r"C:\Old\CERBERUS-Usage-Statusline.EXE"] {
            assert_eq!(foreign_hint_key(old, bridge), "limits.drawer.sl_other_folder", "{old}");
        }
        // Someone else's line, and the user's own wrapper around the current bridge.
        for other in ["~/.claude/line.sh", r#"wrap "C:/New/cerberus-usage-statusline.exe""#] {
            assert_eq!(foreign_hint_key(other, bridge), "limits.drawer.sl_foreign", "{other}");
        }
    }

    #[test]
    fn an_empty_entry_is_not_called_another_status_line() {
        let dir = tempfile::tempdir().unwrap();
        let paths = sl_paths(dir.path());
        std::fs::create_dir_all(paths.settings.parent().unwrap()).unwrap();
        for text in [r#"{"statusLine":null}"#, r#"{"statusLine":{}}"#] {
            std::fs::write(&paths.settings, text).unwrap();
            let view = StatusLineView::read(paths.clone());
            let StatusLineState::Foreign { command } = &view.state else { panic!("{text}: {:?}", view.state) };
            assert_eq!(foreign_hint_key(command, &paths.bridge), "limits.drawer.sl_empty", "{text}");
        }
    }

    #[test]
    fn the_view_flags_an_old_command_and_offers_the_call_only_with_a_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let paths = sl_paths(dir.path());
        std::fs::create_dir_all(paths.settings.parent().unwrap()).unwrap();
        assert_eq!(StatusLineView::read(paths.clone()).call, None, "bridge exe missing");

        std::fs::write(&paths.bridge, b"exe").unwrap();
        setup_click(&paths, 1);
        let view = StatusLineView::read(paths.clone());
        assert!(!view.outdated && view.call.is_some());

        let moved = StatusLinePaths { data_dir: dir.path().join("other"), ..paths };
        let view = StatusLineView::read(moved);
        assert_eq!((view.state, view.outdated), (StatusLineState::Ours, true));
    }

    #[test]
    fn enabling_switch_sets_flag_and_wakes_poller() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let flag = AtomicBool::new(false);
        let saved = apply_api_choice(Some(&path), &flag, LimitsChoice::Always).unwrap();
        assert!(saved.limits_choice() == LimitsChoice::Always && flag.load(Ordering::SeqCst));
        assert_eq!(crate::settings::load(&path).0.limits_choice(), LimitsChoice::Always);

        // Without a saved choice the token is not read.
        let flag = AtomicBool::new(false);
        std::fs::write(&path, "{ broken").unwrap();
        assert!(apply_api_choice(Some(&path), &flag, LimitsChoice::Always).is_err());
        assert!(apply_api_choice(None, &flag, LimitsChoice::Always).is_err());
        assert!(!flag.load(Ordering::SeqCst));
    }

    #[test]
    fn disabling_switch_clears_flag() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let flag = AtomicBool::new(false);
        apply_api_choice(Some(&path), &flag, LimitsChoice::Always).unwrap();
        for choice in [LimitsChoice::Off, LimitsChoice::Auto] {
            let saved = apply_api_choice(Some(&path), &flag, choice).unwrap();
            assert!(!flag.load(Ordering::SeqCst), "{choice:?}");
            assert_eq!(saved.limits_choice(), choice);
            assert_eq!(crate::settings::load(&path).0.limits_choice(), choice);
        }

        // Off takes effect even when it cannot be saved.
        std::fs::write(&path, "{ broken").unwrap();
        for target in [Some(path.as_path()), None] {
            flag.store(true, Ordering::SeqCst);
            assert!(apply_api_choice(target, &flag, LimitsChoice::Off).is_err());
            assert!(!flag.load(Ordering::SeqCst));
        }
    }

    #[test]
    fn setup_click_uses_injected_paths() {
        let dir = tempfile::tempdir().unwrap();
        let paths = sl_paths(dir.path());
        std::fs::write(&paths.bridge, b"exe").unwrap();

        let note = setup_click(&paths, 1_794_000_000);
        assert_eq!((note.kind, note.text), (NoticeKind::Info, tr("limits.drawer.sl_done")));
        let written = std::fs::read_to_string(&paths.settings).unwrap();
        let json: serde_json::Value = serde_json::from_str(&written).unwrap();
        let expected = statusline_setup::command_line(&paths.bridge, &paths.data_dir);
        assert_eq!(json["statusLine"]["command"], expected.as_str());
        assert_eq!(paths.inspect(), StatusLineState::Ours);
        assert_eq!(setup_click(&paths, 1_794_000_001).text, tr("limits.drawer.sl_already"));

        let note = remove_click(&paths, 1_794_000_002);
        assert_eq!((note.kind, note.text), (NoticeKind::Info, tr("limits.drawer.sl_removed")));
        assert_eq!(paths.inspect(), StatusLineState::Free);
        assert_eq!(remove_click(&paths, 1_794_000_003).text, tr("limits.drawer.sl_unchanged"));
    }

    #[test]
    fn a_foreign_or_broken_claude_file_is_left_alone_and_the_note_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let paths = sl_paths(dir.path());
        std::fs::write(&paths.bridge, b"exe").unwrap();
        std::fs::create_dir_all(paths.settings.parent().unwrap()).unwrap();

        let foreign = r#"{"statusLine":{"type":"command","command":"line.sh"}}"#;
        std::fs::write(&paths.settings, foreign).unwrap();
        assert_eq!(setup_click(&paths, 1).text, tr("limits.drawer.sl_unchanged"));
        assert_eq!(remove_click(&paths, 2).text, tr("limits.drawer.sl_unchanged"));
        assert_eq!(std::fs::read_to_string(&paths.settings).unwrap(), foreign);

        std::fs::write(&paths.settings, "{ broken").unwrap();
        for note in [setup_click(&paths, 3), remove_click(&paths, 4)] {
            assert_eq!(note.kind, NoticeKind::Error);
            assert_eq!(note.text, tr_args("limits.drawer.sl_error", &[("reason", &tr("limits.drawer.sl_err.invalid"))]));
        }
        assert_eq!(std::fs::read_to_string(&paths.settings).unwrap(), "{ broken");
    }

    #[test]
    fn setup_refused_when_bridge_exe_missing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = sl_paths(dir.path());
        let note = setup_click(&paths, 1);
        assert_eq!(note.kind, NoticeKind::Error);
        assert_eq!(note.text, tr_args("limits.drawer.sl_no_bridge", &[("file", BRIDGE_EXE)]));
        assert!(!paths.settings.exists());
    }

    #[test]
    fn status_line_paths_come_from_claude_folder_and_app_folder() {
        let env = |name: &str| (name == "CLAUDE_CONFIG_DIR").then(|| std::ffi::OsString::from(r"D:\claude"));
        let exe = Path::new(r"C:\App\cerberus-usage.exe");
        let data = PathBuf::from(r"C:\App\config");
        let paths = status_line_paths(&env, Some(exe), data.clone()).unwrap();
        assert_eq!(paths.settings, PathBuf::from(r"D:\claude\settings.json"));
        assert_eq!(paths.bridge, PathBuf::from(r"C:\App\cerberus-usage-statusline.exe"));
        assert_eq!(paths.data_dir, data);
        assert!(status_line_paths(&|_| None, Some(exe), data.clone()).is_none());
        assert!(status_line_paths(&env, None, data).is_none());
    }

    #[test]
    fn drawer_texts_exist_in_both_languages() {
        const KEYS: [&str; 28] = [
            "drawer.section.max_limits",
            "limits.drawer.api_switch",
            "limits.drawer.api_explain",
            "limits.drawer.api_state",
            "limits.drawer.no_claude",
            "limits.drawer.sl_explain",
            "limits.drawer.sl_setup",
            "limits.drawer.sl_remove",
            "limits.drawer.sl_foreign",
            "limits.drawer.sl_other_folder",
            "limits.drawer.sl_empty",
            "limits.drawer.sl_outdated",
            "limits.drawer.sl_yours",
            "limits.drawer.sl_call",
            "limits.drawer.sl_unreadable",
            "limits.drawer.sl_done",
            "limits.drawer.sl_already",
            "limits.drawer.sl_removed",
            "limits.drawer.sl_unchanged",
            "limits.drawer.sl_no_bridge",
            "limits.drawer.sl_error",
            "limits.drawer.sl_err.read",
            "limits.drawer.sl_err.invalid",
            "limits.drawer.sl_err.duplicate",
            "limits.drawer.sl_err.link",
            "limits.drawer.sl_err.unsafe_path",
            "limits.drawer.sl_err.changed",
            "limits.drawer.sl_err.backup",
        ];
        for json in [include_str!("../../lang/de.json"), include_str!("../../lang/en.json")] {
            let map: serde_json::Value = serde_json::from_str(json).unwrap();
            for key in KEYS.into_iter().chain(["limits.drawer.sl_err.write"]) {
                assert!(map[key].as_str().is_some_and(|t| !t.is_empty()), "{key}");
            }
            // The explanation names what is read, where it goes and that the interface is unofficial.
            let explain = map["limits.drawer.api_explain"].as_str().unwrap();
            assert!(explain.contains(".credentials.json"), "{explain}");
            assert!(explain.contains("api.anthropic.com/api/oauth/usage"), "{explain}");
        }
    }

    #[test]
    fn api_state_text_never_contains_token() {
        const TOKEN: &str = "sk-ant-oat01-SECRET-TOKEN";
        struct Echo;
        impl crate::analytics::Http for Echo {
            fn get(&self, _url: &str, headers: &[(&str, &str)]) -> Result<(u16, String), crate::analytics::NetError> {
                Err(crate::analytics::NetError(format!("failed: {headers:?}")))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let creds = dir.path().join(".credentials.json");
        std::fs::write(&creds, format!(r#"{{"claudeAiOauth":{{"accessToken":"{TOKEN}"}}}}"#)).unwrap();
        let (state, _) = crate::limits_api::fetch_once(&creds, &Echo, 0, 0);
        assert_eq!(state, ApiState::Offline);
        let line = api_state_line(LimitsChoice::Always, true, Some(state));
        assert!(line.contains(&tr("limits.api.offline")) && !line.contains("SECRET"), "{line}");
    }

    #[test]
    fn api_state_line_follows_switch_and_last_attempt() {
        let line = |key: &str| tr_args("limits.drawer.api_state", &[("state", &tr(key))]);
        assert_eq!(api_state_line(LimitsChoice::Off, false, Some(ApiState::Ok)), line("limits.api.off"));
        // Switched on, no answer yet: no value is promised, only that the request is on.
        assert_eq!(api_state_line(LimitsChoice::Always, true, None), line("limits.api.ok"));
        assert_eq!(api_state_line(LimitsChoice::Auto, true, Some(ApiState::Expired)), line("limits.api.expired"));
        assert_eq!(api_state_line(LimitsChoice::Auto, false, None), line("limits.api.waiting"));
    }
}
