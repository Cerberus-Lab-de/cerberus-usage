//! The dialog that asks which vault to open when a start button is clicked.

use std::sync::mpsc::Receiver;

use eframe::egui::{self, RichText};

use super::theme::palette::{AMBER, MUTED, OK_GREEN};
use crate::detect::Detected;
use crate::i18n::tr;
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

/// `target`: the chosen vault or the vault manager. `route`: what that vault's settings point to.
pub fn next_step(mode: Mode, target: Option<&str>, route: Option<Detected>, obsidian: &Running) -> Step {
    if mode != Mode::Max {
        return Step::Launch;
    }
    let subscribed = obsidian.running
        && obsidian.shown == ModeDisplay::Max
        && obsidian.detected == Some((Detected::Max, false))
        && obsidian.own_route.is_none();
    if route.is_some() {
        Step::AskOtherBilling
    } else if subscribed && target.is_some() {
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
    chooser_locked: bool,
    /// The target whose different billing is being asked about.
    pub ask: Option<String>,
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
        let selected = entries.iter().position(|e| Some(&e.path) == last.as_ref()).or((!entries.is_empty()).then_some(0));
        // The vault manager can open any folder, so it counts as a customer vault.
        let chooser_locked = mode == Mode::FreeLlm && !allow_customer_vaults;
        Self { mode, entries, selected, chooser_locked, ask: None, checks: None }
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
        if check.missing && self.selected == Some(index) {
            self.selected = self.entries.iter().position(|e| !e.missing());
        }
    }

    /// Whether the selected vault may be opened.
    fn ready(&self) -> bool {
        self.selected.is_some_and(|i| self.entries[i].check.is_some_and(|c| !c.missing))
    }

    fn selected_target(&self) -> Option<String> {
        self.selected.map(|i| self.entries[i].path.clone())
    }

    /// What the settings of the vault at `target` point to; `None` for the vault manager.
    pub fn route_of(&self, target: Option<&str>) -> Option<Detected> {
        self.entries.iter().find(|e| Some(e.path.as_str()) == target).and_then(Entry::billing)
    }
}

pub enum Answer {
    /// Open this target; `None` starts Obsidian without naming a vault (none is known).
    Choose(Option<String>),
    /// Open it although it bills differently.
    OpenAnyway(String),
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
            for (i, entry) in dialog.entries.iter().enumerate() {
                ui.horizontal_wrapped(|ui| {
                    let row = egui::RadioButton::new(dialog.selected == Some(i), entry.name.as_str());
                    if ui.add_enabled(!entry.missing(), row).on_hover_text(&entry.path).clicked() {
                        dialog.selected = Some(i);
                    }
                    let mut tag = |key: &str, color| ui.label(RichText::new(tr(key)).small().color(color));
                    if entry.open {
                        tag("vault.dialog.open", OK_GREEN);
                    }
                    if entry.billing().is_some() {
                        tag("vault.dialog.other_billing", AMBER);
                    }
                    if entry.missing() {
                        tag("vault.dialog.missing", MUTED);
                    }
                });
            }
        });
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

    #[test]
    fn open_marks_count_only_while_obsidian_runs() {
        assert!(dialog(Mode::Max, None, true, "nothing").entries[0].open);
        assert!(!dialog(Mode::Max, None, false, "nothing").entries[0].open);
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
        asking.ask = Some(r"C:\v\Shop-EU".to_string());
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
