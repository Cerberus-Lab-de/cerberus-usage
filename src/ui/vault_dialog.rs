//! The dialog that asks which vault to open when a start button is clicked.

use std::path::Path;

use eframe::egui::{self, RichText};

use super::theme::palette::{AMBER, MUTED, OK_GREEN};
use crate::detect::Detected;
use crate::i18n::tr;
use crate::launcher::Mode;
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

/// `route`: what the chosen vault's own settings point to. `detected`: how the running Obsidian is
/// billed and whether its processes differ.
pub fn next_step(mode: Mode, route: Option<Detected>, detected: Option<(Detected, bool)>, running: bool) -> Step {
    if mode != Mode::Max {
        return Step::Launch;
    }
    if route.is_some() {
        Step::AskOtherBilling
    } else if running && detected == Some((Detected::Max, false)) {
        Step::AddWindow
    } else {
        Step::Launch
    }
}

/// One known vault as the dialog shows it.
pub struct Entry {
    path: String,
    name: String,
    open: bool,
    billing: Option<Detected>,
    missing: bool,
}

/// The open dialog. Built from a fresh read of Obsidian's vault list.
pub struct VaultDialog {
    pub mode: Mode,
    entries: Vec<Entry>,
    selected: Option<usize>,
    chooser_locked: bool,
    /// The target whose different billing is being asked about.
    pub ask: Option<String>,
}

impl VaultDialog {
    /// `route` reads a vault's own settings, `exists` says whether its folder is still there.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        mode: Mode,
        vaults: &[Vault],
        last_started: Option<&str>,
        running: bool,
        route: impl Fn(&Path) -> Option<Detected>,
        exists: impl Fn(&Path) -> bool,
        allow_customer_vaults: bool,
    ) -> Self {
        let entries: Vec<Entry> = vaults
            .iter()
            .map(|v| Entry {
                path: vault_key(v),
                name: v.path.file_name().map_or_else(|| v.id.clone(), |n| n.to_string_lossy().into_owned()),
                open: running && v.open,
                billing: route(&v.path),
                missing: !exists(&v.path),
            })
            .collect();
        let last = default_vault(vaults, last_started).map(vault_key);
        let selected = entries
            .iter()
            .position(|e| !e.missing && Some(&e.path) == last.as_ref())
            .or_else(|| entries.iter().position(|e| !e.missing));
        // The vault manager can open any folder, so it counts as a customer vault.
        let chooser_locked = mode == Mode::FreeLlm && !allow_customer_vaults;
        Self { mode, entries, selected, chooser_locked, ask: None }
    }

    fn selected_target(&self) -> Option<String> {
        self.selected.map(|i| self.entries[i].path.clone())
    }

    /// What the settings of the vault at `target` point to; `None` for the vault manager.
    pub fn route_of(&self, target: Option<&str>) -> Option<Detected> {
        self.entries.iter().find(|e| Some(e.path.as_str()) == target).and_then(|e| e.billing)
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
                    if ui.add_enabled(!entry.missing, row).on_hover_text(&entry.path).clicked() {
                        dialog.selected = Some(i);
                    }
                    let mut tag = |key: &str, color| ui.label(RichText::new(tr(key)).small().color(color));
                    if entry.open {
                        tag("vault.dialog.open", OK_GREEN);
                    }
                    if entry.billing.is_some() {
                        tag("vault.dialog.other_billing", AMBER);
                    }
                    if entry.missing {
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
            } else if ui.add_enabled(dialog.selected.is_some(), egui::Button::new(tr("vault.dialog.start"))).clicked() {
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

    fn dialog(mode: Mode, last: Option<&str>, running: bool, gone: &str) -> VaultDialog {
        let vaults = [vault(r"C:\v\Shop", true), vault(r"C:\v\Shop-EU", false)];
        let route = |p: &Path| p.ends_with("Shop-EU").then_some(Detected::ApiKey);
        VaultDialog::new(mode, &vaults, last, running, route, |p| !p.ends_with(gone), false)
    }

    #[test]
    fn a_vault_with_its_own_billing_is_asked_about_on_the_subscription() {
        let found = Some((Detected::Max, false));
        assert_eq!(next_step(Mode::Max, Some(Detected::ApiKey), found, true), Step::AskOtherBilling);
        assert_eq!(next_step(Mode::Max, Some(Detected::Unknown), None, false), Step::AskOtherBilling);
    }

    #[test]
    fn a_window_is_added_only_to_a_clearly_subscribed_obsidian() {
        assert_eq!(next_step(Mode::Max, None, Some((Detected::Max, false)), true), Step::AddWindow);
        assert_eq!(next_step(Mode::Max, None, Some((Detected::Max, true)), true), Step::Launch);
        assert_eq!(next_step(Mode::Max, None, Some((Detected::Unverified, false)), true), Step::Launch);
        assert_eq!(next_step(Mode::Max, None, Some((Detected::ApiKey, false)), true), Step::Launch);
        assert_eq!(next_step(Mode::Max, None, None, true), Step::Launch);
        assert_eq!(next_step(Mode::Max, None, Some((Detected::Max, false)), false), Step::Launch);
    }

    #[test]
    fn other_modes_always_launch() {
        for mode in [Mode::ApiKey, Mode::FreeLlm] {
            for route in [None, Some(Detected::ApiKey)] {
                assert_eq!(next_step(mode, route, Some((Detected::Max, false)), true), Step::Launch);
            }
        }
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
        let allowed = VaultDialog::new(Mode::FreeLlm, &[], None, false, |_| None, |_| true, true);
        assert!(!allowed.chooser_locked);
    }

    #[test]
    fn the_dialog_draws_in_every_state_and_answers_nothing_by_itself() {
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut asking = dialog(Mode::Max, None, true, "Shop");
        asking.ask = Some(r"C:\v\Shop-EU".to_string());
        let empty = VaultDialog::new(Mode::Max, &[], None, false, |_| None, |_| true, false);
        for mut state in [dialog(Mode::Max, None, true, "Shop"), asking, empty] {
            let mut answer = None;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| answer = draw(ui.ctx(), &mut state));
            out.textures_delta.clear();
            assert!(answer.is_none());
        }
    }
}
