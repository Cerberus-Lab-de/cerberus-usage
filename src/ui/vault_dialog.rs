//! The dialog that asks which vault to open when a start button is clicked.

use std::path::PathBuf;
use std::sync::mpsc::Receiver;

use eframe::egui::{self, RichText};

use super::theme::palette::{AMBER, MUTED, OK_GREEN};
use crate::detect::Detected;
use crate::i18n::{tr, tr_args};
use crate::launcher::Mode;
use crate::view::ModeDisplay;
use crate::vaults::{CHOOSE_VAULT, Vault, default_vault, vault_key};

/// What follows a vault choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The vault bills differently than the clicked subscription button says.
    AskOtherBilling,
    /// Obsidian already runs on the subscription: open one more window, close nothing.
    AddWindow,
    /// The normal start, with its own questions.
    Launch,
}

/// What is known about the Obsidian that would get one more window.
#[derive(Debug, Clone, Copy)]
pub struct Running {
    pub running: bool,
    /// The mode the window shows, which also knows how this app started Obsidian.
    pub shown: ModeDisplay,
    /// How the Claude processes are billed and whether they differ.
    pub detected: Option<(Detected, bool)>,
    /// What Obsidian's own environment points to (`detector::Scan::own_route`).
    pub own_route: Option<Detected>,
}

fn subscribed(obsidian: &Running) -> bool {
    obsidian.running
        && obsidian.shown == ModeDisplay::Max
        && obsidian.detected == Some((Detected::Max, false))
        && obsidian.own_route.is_none()
}

/// Whether `mode` closes the running Obsidian and starts it anew; open vaults come back with it.
pub fn restarts(mode: Mode, obsidian: &Running) -> bool {
    obsidian.running && !(mode == Mode::Max && subscribed(obsidian))
}

/// `target`: the chosen vault or the vault manager. `route`: what that vault's settings point to.
pub fn next_step(mode: Mode, target: Option<&str>, route: Option<Detected>, obsidian: &Running) -> Step {
    if mode != Mode::Max {
        return Step::Launch;
    }
    if route.is_some() {
        Step::AskOtherBilling
    } else if subscribed(obsidian) && target.is_some() {
        Step::AddWindow
    } else {
        Step::Launch
    }
}

/// What a vault's folder says, read away from the UI thread.
#[derive(Debug, Clone, Copy)]
pub struct Check {
    /// What its settings point to (`detector::vault_route`).
    pub billing: Option<Detected>,
    pub missing: bool,
}

/// One known vault as the dialog shows it.
pub struct Entry {
    path: String,
    name: String,
    open: bool,
    /// `None` until the folder was read; the vault cannot be opened before.
    check: Option<Check>,
}

impl Entry {
    fn billing(&self) -> Option<Detected> {
        self.check.and_then(|c| c.billing)
    }

    fn missing(&self) -> bool {
        self.check.is_some_and(|c| c.missing)
    }
}

/// The open dialog. Built from a fresh read of Obsidian's vault list.
pub struct VaultDialog {
    pub mode: Mode,
    entries: Vec<Entry>,
    selected: Option<usize>,
    /// Whether choosing this mode restarts Obsidian; set by the caller (`restarts`).
    pub restart: bool,
    chooser_locked: bool,
    /// The start whose different billing is being asked about; `Some(None)` names no vault.
    pub ask: Option<Option<String>>,
    checks: Option<Receiver<(usize, Check)>>,
}

impl VaultDialog {
    /// Reads nothing from the vaults themselves; their checks follow through `watch`.
    pub fn new(mode: Mode, vaults: &[Vault], last_started: Option<&str>, running: bool, allow_customer_vaults: bool) -> Self {
        let entries: Vec<Entry> = vaults
            .iter()
            .zip(super::vault_table::labels(vaults))
            .map(|(v, name)| Entry {
                path: vault_key(v),
                name,
                open: running && v.open,
                check: None,
            })
            .collect();
        let last = default_vault(vaults, last_started).map(vault_key);
        let selected = entries.iter().position(|e| Some(&e.path) == last.as_ref());
        // The vault manager can open any folder, so it counts as a customer vault.
        let chooser_locked = mode == Mode::FreeLlm && !allow_customer_vaults;
        let mut dialog = Self { mode, entries, selected, restart: false, chooser_locked, ask: None, checks: None };
        dialog.reselect();
        dialog
    }

    /// The listed vaults with their index: open ones are left out, they already run.
    fn visible(&self) -> impl Iterator<Item = (usize, &Entry)> {
        self.entries.iter().enumerate().filter(|(_, e)| !e.open)
    }

    fn hidden_names(&self) -> Vec<&str> {
        self.entries.iter().filter(|e| e.open).map(|e| e.name.as_str()).collect()
    }

    /// The folder of every known vault, in the order the checks refer to.
    pub fn folders(&self) -> Vec<PathBuf> {
        self.entries.iter().map(|e| PathBuf::from(&e.path)).collect()
    }

    /// Takes over what is open now, so a closed vault returns while the dialog is up.
    pub fn set_open(&mut self, vaults: &[Vault], running: bool) {
        for entry in &mut self.entries {
            entry.open = running && vaults.iter().any(|v| v.open && vault_key(v) == entry.path);
        }
        self.reselect();
    }

    /// Keeps the selection on a vault that is listed and whose folder exists.
    fn reselect(&mut self) {
        let usable = |e: &Entry| !e.open && !e.missing();
        if !self.selected.is_some_and(|i| usable(&self.entries[i])) {
            self.selected = self.entries.iter().position(usable);
        }
    }

    /// Takes the results from `checks` as they arrive.
    pub fn watch(&mut self, checks: Receiver<(usize, Check)>) {
        self.checks = Some(checks);
    }

    pub fn poll(&mut self) {
        let arrived: Vec<_> = self.checks.iter().flat_map(|rx| rx.try_iter()).collect();
        for (index, check) in arrived {
            self.checked(index, check);
        }
    }

    fn checked(&mut self, index: usize, check: Check) {
        let Some(entry) = self.entries.get_mut(index) else { return };
        entry.check = Some(check);
        // A vault whose folder is gone never stays selected.
        self.reselect();
    }

    /// Whether the selected vault may be opened.
    fn ready(&self) -> bool {
        (!self.restart || self.open_checked())
            && self.selected.is_some_and(|i| self.entries[i].check.is_some_and(|c| !c.missing))
    }

    /// Whether every open vault was read; a restart brings them back, so it waits for them.
    fn open_checked(&self) -> bool {
        self.entries.iter().all(|e| !e.open || e.check.is_some())
    }

    /// The open vaults that bill differently.
    fn billed_open_names(&self) -> Vec<&str> {
        self.entries.iter().filter(|e| e.open && e.billing().is_some()).map(|e| e.name.as_str()).collect()
    }

    /// What speaks against the subscription for this start: the target's settings and, when
    /// Obsidian restarts, those of the open vaults that come back with it.
    pub fn route_for(&self, target: Option<&str>) -> Option<Detected> {
        let open = self.entries.iter().filter(|e| self.restart && e.open).find_map(Entry::billing);
        self.route_of(target).or(open)
    }

    fn selected_target(&self) -> Option<String> {
        self.selected.map(|i| self.entries[i].path.clone())
    }

    /// What the settings of the vault at `target` point to; `None` for the vault manager.
    fn route_of(&self, target: Option<&str>) -> Option<Detected> {
        self.entries.iter().find(|e| Some(e.path.as_str()) == target).and_then(Entry::billing)
    }
}

pub enum Answer {
    /// Open this target; `None` starts Obsidian without naming a vault (none is known).
    Choose(Option<String>),
    /// Open it although it bills differently.
    OpenAnyway(Option<String>),
    Cancel,
}

pub fn draw(ctx: &egui::Context, dialog: &mut VaultDialog) -> Option<Answer> {
    dialog.poll();
    let mut answer = None;
    let modal = egui::Modal::new(egui::Id::unique("vault-dialog")).show(ctx, |ui| {
        ui.set_width(380.0);
        if let Some(target) = &dialog.ask {
            ui.heading(tr("vault.billing.title"));
            ui.label(tr("vault.billing.body"));
            let billed = dialog.billed_open_names().join(", ");
            if dialog.restart && !billed.is_empty() {
                ui.label(RichText::new(tr_args("vault.billing.open", &[("names", &billed)])).color(AMBER));
            }
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button(tr("vault.billing.yes")).clicked() {
                    answer = Some(Answer::OpenAnyway(target.clone()));
                }
                if ui.button(tr("button.cancel")).clicked() {
                    answer = Some(Answer::Cancel);
                }
            });
            return;
        }
        ui.heading(tr("vault.dialog.title"));
        egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
            let listed: Vec<usize> = dialog.visible().map(|(i, _)| i).collect();
            for i in listed {
                let entry = &dialog.entries[i];
                ui.horizontal_wrapped(|ui| {
                    let row = egui::RadioButton::new(dialog.selected == Some(i), entry.name.as_str());
                    if ui.add_enabled(!entry.missing(), row).on_hover_text(&entry.path).clicked() {
                        dialog.selected = Some(i);
                    }
                    let mut tag = |key: &str, color| ui.label(RichText::new(tr(key)).small().color(color));
                    if entry.billing().is_some() {
                        tag("vault.dialog.other_billing", AMBER);
                    }
                    if entry.missing() {
                        tag("vault.dialog.missing", MUTED);
                    }
                });
            }
        });
        let hidden = dialog.hidden_names().join(", ");
        if !hidden.is_empty() {
            ui.label(RichText::new(tr_args("vault.dialog.hidden_open", &[("names", &hidden)])).small().color(OK_GREEN));
            // The only way to move the open vaults to another route.
            if dialog.restart {
                let restart = egui::Button::new(tr("vault.dialog.restart_open"));
                if ui
                    .add_enabled(!dialog.chooser_locked && dialog.open_checked(), restart)
                    .on_disabled_hover_text(tr("vault.dialog.other_locked"))
                    .clicked()
                {
                    answer = Some(Answer::Choose(None));
                }
            }
        }
        ui.add_space(4.0);
        let other = egui::Button::new(tr("vault.dialog.other"));
        if ui
            .add_enabled(!dialog.chooser_locked, other)
            .on_disabled_hover_text(tr("vault.dialog.other_locked"))
            .clicked()
        {
            answer = Some(Answer::Choose(Some(CHOOSE_VAULT.to_string())));
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if dialog.entries.is_empty() {
                if ui.button(tr("vault.dialog.without")).clicked() {
                    answer = Some(Answer::Choose(None));
                }
            } else if ui.add_enabled(dialog.ready(), egui::Button::new(tr("vault.dialog.start"))).clicked() {
                answer = Some(Answer::Choose(dialog.selected_target()));
            }
            if ui.button(tr("button.cancel")).clicked() {
                answer = Some(Answer::Cancel);
            }
        });
    });
    // Escape and a click beside the dialog.
    if answer.is_none() && modal.should_close() {
        answer = Some(Answer::Cancel);
    }
    answer
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn vault(path: &str, open: bool) -> Vault {
        Vault { id: path.to_string(), path: PathBuf::from(path), last_opened: None, is_customer: false, open }
    }

    fn unchecked(mode: Mode, last: Option<&str>, running: bool) -> VaultDialog {
        let vaults = [vault(r"C:\v\Shop", true), vault(r"C:\v\Shop-EU", false)];
        VaultDialog::new(mode, &vaults, last, running, false)
    }

    fn dialog(mode: Mode, last: Option<&str>, running: bool, gone: &str) -> VaultDialog {
        let mut d = unchecked(mode, last, running);
        for (i, name) in ["Shop", "Shop-EU"].into_iter().enumerate() {
            d.checked(i, Check { billing: (name == "Shop-EU").then_some(Detected::ApiKey), missing: name == gone });
        }
        d
    }

    const TARGET: Option<&str> = Some(r"C:\v\Shop");

    fn subscribed() -> Running {
        Running { running: true, shown: ModeDisplay::Max, detected: Some((Detected::Max, false)), own_route: None }
    }

    #[test]
    fn a_vault_with_its_own_billing_is_asked_about_on_the_subscription() {
        assert_eq!(next_step(Mode::Max, TARGET, Some(Detected::ApiKey), &subscribed()), Step::AskOtherBilling);
        let closed = Running { running: false, detected: None, ..subscribed() };
        assert_eq!(next_step(Mode::Max, TARGET, Some(Detected::Unknown), &closed), Step::AskOtherBilling);
    }

    #[test]
    fn a_window_is_added_only_to_a_clearly_subscribed_obsidian() {
        assert_eq!(next_step(Mode::Max, TARGET, None, &subscribed()), Step::AddWindow);
        for other in [
            Running { detected: Some((Detected::Max, true)), ..subscribed() },
            Running { detected: Some((Detected::Unverified, false)), ..subscribed() },
            Running { detected: Some((Detected::ApiKey, false)), ..subscribed() },
            Running { detected: None, ..subscribed() },
            Running { running: false, ..subscribed() },
            // The app knows it started Obsidian with another route.
            Running { shown: ModeDisplay::ApiKey, ..subscribed() },
            Running { shown: ModeDisplay::FreeLlm, ..subscribed() },
            // Obsidian itself holds a key: a new window would inherit it.
            Running { own_route: Some(Detected::ApiKey), ..subscribed() },
        ] {
            assert_eq!(next_step(Mode::Max, TARGET, None, &other), Step::Launch);
        }
    }

    #[test]
    fn starting_without_a_vault_never_ends_in_nothing() {
        assert_eq!(next_step(Mode::Max, None, None, &subscribed()), Step::Launch);
    }

    #[test]
    fn other_modes_always_launch() {
        for mode in [Mode::ApiKey, Mode::FreeLlm] {
            for route in [None, Some(Detected::ApiKey)] {
                assert_eq!(next_step(mode, TARGET, route, &subscribed()), Step::Launch);
            }
        }
    }

    #[test]
    fn a_vault_can_be_opened_only_after_its_check() {
        let mut d = unchecked(Mode::Max, None, false);
        assert!(!d.ready());
        d.checked(0, Check { billing: None, missing: false });
        assert!(d.ready());
    }

    #[test]
    fn the_checks_arrive_from_the_background() {
        let mut d = unchecked(Mode::Max, None, false);
        let (tx, rx) = std::sync::mpsc::channel();
        d.watch(rx);
        d.poll();
        assert!(!d.ready());
        tx.send((0, Check { billing: Some(Detected::ApiKey), missing: false })).unwrap();
        d.poll();
        assert!(d.ready());
        assert_eq!(d.route_of(Some(r"C:\v\Shop")), Some(Detected::ApiKey));
    }

    #[test]
    fn the_last_started_vault_is_preselected_unless_its_folder_is_gone() {
        let chosen = dialog(Mode::Max, Some(r"C:\v\Shop-EU"), false, "nothing");
        assert_eq!(chosen.selected_target().as_deref(), Some(r"C:\v\Shop-EU"));
        let gone = dialog(Mode::Max, Some(r"C:\v\Shop-EU"), false, "Shop-EU");
        assert_eq!(gone.selected_target().as_deref(), Some(r"C:\v\Shop"));
    }

    fn listed(d: &VaultDialog) -> Vec<String> {
        d.visible().map(|(_, e)| e.name.clone()).collect()
    }

    #[test]
    fn open_vaults_are_left_out_only_while_obsidian_runs() {
        let running = dialog(Mode::Max, Some(r"C:\v\Shop"), true, "nothing");
        assert_eq!(listed(&running), ["Shop-EU"]);
        assert_eq!(running.selected_target().as_deref(), Some(r"C:\v\Shop-EU"));
        assert_eq!(running.hidden_names(), ["Shop"]);
        let closed = dialog(Mode::Max, None, false, "nothing");
        assert_eq!(listed(&closed), ["Shop", "Shop-EU"]);
        assert!(closed.hidden_names().is_empty());
    }

    #[test]
    fn a_closed_vault_returns_and_an_opened_one_leaves() {
        let mut d = dialog(Mode::Max, None, true, "nothing");
        d.set_open(&[vault(r"C:\v\Shop", false), vault(r"C:\v\Shop-EU", true)], true);
        assert_eq!(listed(&d), ["Shop"]);
        // The selection never stays on a vault that is not listed.
        assert_eq!(d.selected_target().as_deref(), Some(r"C:\v\Shop"));
        assert!(d.ready());
    }

    #[test]
    fn with_every_vault_open_nothing_can_be_opened() {
        let mut d = dialog(Mode::Max, None, true, "nothing");
        d.set_open(&[vault(r"C:\v\Shop", true), vault(r"C:\v\Shop-EU", true)], true);
        assert!(listed(&d).is_empty());
        assert_eq!(d.selected_target(), None);
        assert!(!d.ready());
    }

    #[test]
    fn open_vaults_can_still_be_restarted_with_another_route() {
        assert!(!restarts(Mode::Max, &subscribed()));
        assert!(restarts(Mode::ApiKey, &subscribed()));
        assert!(restarts(Mode::FreeLlm, &subscribed()));
        assert!(restarts(Mode::Max, &Running { shown: ModeDisplay::ApiKey, ..subscribed() }));
        assert!(!restarts(Mode::ApiKey, &Running { running: false, ..subscribed() }));
    }

    #[test]
    fn a_restart_asks_about_the_billing_of_open_vaults_too() {
        let mut d = dialog(Mode::Max, None, true, "nothing");
        // Shop-EU has its own key and is open; Shop is the listed one.
        d.set_open(&[vault(r"C:\v\Shop-EU", true)], true);
        d.restart = true;
        assert_eq!(d.route_for(None), Some(Detected::ApiKey));
        assert_eq!(d.route_for(Some(r"C:\v\Shop")), Some(Detected::ApiKey));
        assert_eq!(d.billed_open_names(), ["Shop-EU"]);
        // Without a restart the open vault stays as it is.
        d.restart = false;
        assert_eq!(d.route_for(Some(r"C:\v\Shop")), None);
    }

    #[test]
    fn a_restart_waits_until_the_open_vaults_were_read() {
        let mut d = unchecked(Mode::Max, None, true);
        d.checked(1, Check { billing: None, missing: false });
        assert!(d.ready());
        d.restart = true;
        assert!(!d.open_checked());
        assert!(!d.ready());
        d.checked(0, Check { billing: None, missing: false });
        assert!(d.open_checked() && d.ready());
    }

    #[test]
    fn the_billing_of_each_vault_is_kept() {
        let d = dialog(Mode::Max, None, false, "nothing");
        assert_eq!(d.route_of(Some(r"C:\v\Shop-EU")), Some(Detected::ApiKey));
        assert_eq!(d.route_of(Some(r"C:\v\Shop")), None);
        assert_eq!(d.route_of(Some(CHOOSE_VAULT)), None);
    }

    #[test]
    fn the_vault_manager_is_locked_for_freellm_without_customer_vaults() {
        assert!(dialog(Mode::FreeLlm, None, false, "nothing").chooser_locked);
        assert!(!dialog(Mode::Max, None, false, "nothing").chooser_locked);
        let allowed = VaultDialog::new(Mode::FreeLlm, &[], None, false, true);
        assert!(!allowed.chooser_locked);
    }

    #[test]
    fn the_dialog_draws_in_every_state_and_answers_nothing_by_itself() {
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut asking = dialog(Mode::Max, None, true, "Shop");
        asking.ask = Some(None);
        let empty = VaultDialog::new(Mode::Max, &[], None, false, false);
        let pending = unchecked(Mode::Max, None, true);
        for mut state in [dialog(Mode::Max, None, true, "Shop"), asking, empty, pending] {
            let mut answer = None;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| answer = draw(ui.ctx(), &mut state));
            out.textures_delta.clear();
            assert!(answer.is_none());
        }
    }
}
