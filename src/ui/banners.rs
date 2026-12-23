//! The banner strip under the top bar: every warning and message of v1, coloured by severity.

use std::path::Path;

use eframe::egui::{self, Color32, CornerRadius, RichText, Stroke};

use super::theme::palette::{AMBER, BG, CYAN, CYAN_DARK, PANEL, PANEL2, RED, TEXT};
use super::{Notice, NoticeKind};
use crate::balance::Alert;
use crate::cards::alert_banner_text;
use crate::format::{local_time, routing_warning, when_text};
use crate::i18n::{tr, tr_args};
use crate::limits::LimitsView;
use crate::view::Tone;

/// What a banner's action button, if any, triggers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BannerAction {
    CloseObsidian,
}

/// One rendered banner. `id` is fixed per source (stable across frames, unique within one strip);
/// `dismiss_key`, when set, gets a close button and lands in `BannerEvent::Dismiss` when clicked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BannerItem {
    pub id: &'static str,
    pub tone: Tone,
    pub text: String,
    pub action: Option<BannerAction>,
    pub dismiss_key: Option<String>,
}

/// What the strip reports back after a frame: a close button or an action button was clicked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BannerEvent {
    Dismiss(String),
    Action(BannerAction),
}

/// Everything that can raise a banner. Texts that need the clock (the pause) arrive already formatted.
pub struct BannerInput<'a> {
    pub quit_waiting: bool,
    pub routing_names: &'a [&'static str],
    /// A vault with customer data is open while a FreeLLM Obsidian runs (Task 10 wires the real value).
    pub locked_vault_open: bool,
    pub worker_gone: bool,
    pub pause_text: Option<String>,
    /// See [`week_banner`].
    pub week_banner: Option<BannerItem>,
    pub scan_error: Option<&'a str>,
    pub settings_error: Option<&'a str>,
    pub settings_path: Option<&'a Path>,
    pub alerts: &'a [Alert],
    pub notice: Option<&'a Notice>,
    /// The current notice removes itself (the "started" notice): it gets no close button.
    pub notice_expires: bool,
}

/// Fixed, stable id per alert kind, so two simultaneous alerts (budget + low balance) still get
/// unique ids. `MaxPaused` never reaches a banner (see `alert_banner_text`) but keeps a stable id too.
fn alert_id(alert: &Alert) -> &'static str {
    match alert {
        Alert::BudgetExceeded => "alert_budget_exceeded",
        Alert::LowBalance => "alert_low_balance",
        Alert::MaxPaused(_) => "alert_max_paused",
    }
}

/// "Weekly limit almost reached" for the window `view` names, unless that window's banner was
/// closed (`dismissed`, a `limits::window_key`).
pub fn week_banner(view: &LimitsView, dismissed: Option<i64>, now: i64) -> Option<BannerItem> {
    let key = view.week_banner_key.filter(|key| dismissed != Some(*key))?;
    let resets_at = view.week.and_then(|w| w.resets_at).and_then(local_time)?;
    let when = when_text(resets_at, local_time(now)?);
    Some(BannerItem {
        id: "limits.week",
        tone: Tone::Amber,
        text: tr_args("limits.banner.week", &[("when", &when)]),
        action: None,
        dismiss_key: Some(format!("limits.week:{key}")),
    })
}

/// Banners in v1 order. Severity as a tone: `Neutral` is information, `AmberOutline` a warning,
/// `Amber` (solid) an error or a stop, `Red` the locked-vault stop. Green never appears here.
pub fn banner_items(input: &BannerInput) -> Vec<BannerItem> {
    let mut items = Vec::new();
    if input.quit_waiting {
        items.push(BannerItem {
            id: "quit_waiting",
            tone: Tone::Neutral,
            text: tr("banner.quit_waiting"),
            action: None,
            dismiss_key: None,
        });
    }
    if let Some(text) = routing_warning(input.routing_names) {
        items.push(BannerItem { id: "routing", tone: Tone::AmberOutline, text, action: None, dismiss_key: None });
    }
    if input.locked_vault_open {
        items.push(BannerItem {
            id: "locked_vault",
            tone: Tone::Red,
            text: tr("vault.locked_open.banner"),
            action: Some(BannerAction::CloseObsidian),
            dismiss_key: None,
        });
    }
    if input.worker_gone {
        items.push(BannerItem {
            id: "worker_gone",
            tone: Tone::Amber,
            text: tr("banner.worker_gone"),
            action: None,
            dismiss_key: None,
        });
    }
    if let Some(text) = &input.pause_text {
        items.push(BannerItem { id: "pause", tone: Tone::Amber, text: text.clone(), action: None, dismiss_key: None });
    }
    items.extend(input.week_banner.clone());
    if let Some(err) = input.scan_error {
        items.push(BannerItem {
            id: "scan_error",
            tone: Tone::Amber,
            text: scan_error_text(err),
            action: None,
            dismiss_key: None,
        });
    }
    if let Some(err) = input.settings_error {
        let err = err.trim_end_matches('.');
        let text = match input.settings_path {
            Some(p) => tr_args("cards.file_error", &[("error", err), ("path", &p.display().to_string())]),
            None => err.to_string(),
        };
        items.push(BannerItem { id: "settings_error", tone: Tone::Amber, text, action: None, dismiss_key: None });
    }
    for alert in input.alerts {
        if let Some(text) = alert_banner_text(alert) {
            items.push(BannerItem { id: alert_id(alert), tone: Tone::AmberOutline, text, action: None, dismiss_key: None });
        }
    }
    if let Some(notice) = input.notice {
        let tone = match notice.kind {
            NoticeKind::Info => Tone::Neutral,
            NoticeKind::Error => Tone::Amber,
        };
        let dismiss_key = (!input.notice_expires).then(|| "notice".to_string());
        items.push(BannerItem { id: "notice", tone, text: notice.text.clone(), action: None, dismiss_key });
    }
    items
}

/// Banner text for the worker's error. Reading problems get the reading prefix; a failed save
/// already says what failed and must not be called a reading error.
fn scan_error_text(err: &str) -> String {
    // The start of the save-failure text in the language in use (everything before its placeholder).
    let template = tr("worker.save_failed");
    let save_prefix = template.split("{error}").next().unwrap_or_default();
    if !save_prefix.is_empty() && err.starts_with(save_prefix) {
        err.to_string()
    } else {
        tr_args("banner.scan_error", &[("error", err)])
    }
}

/// Fill, stroke and text colour of a banner; the text has at least 4.5:1 against its fill.
fn banner_colors(tone: Tone) -> (Color32, Stroke, Color32) {
    match tone {
        Tone::Amber => (AMBER, Stroke::new(1.0, AMBER), BG),
        Tone::AmberOutline => (PANEL.lerp_to_gamma(AMBER, 0.12), Stroke::new(1.0, AMBER), TEXT),
        Tone::Neutral | Tone::Green => (PANEL2, Stroke::new(1.0, CYAN_DARK), TEXT),
        Tone::Cyan => (PANEL2, Stroke::new(1.0, CYAN_DARK), TEXT),
        Tone::CyanOutline => (PANEL.lerp_to_gamma(CYAN, 0.12), Stroke::new(1.0, CYAN), TEXT),
        Tone::Red => (RED, Stroke::new(1.0, RED), BG),
    }
}

/// Localised label of a banner's action button.
fn action_label(action: BannerAction) -> String {
    match action {
        BannerAction::CloseObsidian => tr("button.close_obsidian"),
    }
}

/// Width reserved for the close "✕" column.
const CLOSE_COLUMN: f32 = 28.0;
/// Width reserved for the action button column.
const ACTION_COLUMN: f32 = 150.0;

/// Banners one under the other, each in its severity colour. A tall stack scrolls inside the strip.
/// Any item with a `dismiss_key` gets a close button; any item with an `action` gets a labelled
/// button. Returns the one event a user triggered this frame, if any.
pub fn banner_strip(ui: &mut egui::Ui, items: &[BannerItem]) -> Option<BannerEvent> {
    if items.is_empty() {
        return None;
    }
    let mut event = None;
    egui::ScrollArea::vertical().id_salt("banner-strip").max_height(150.0).auto_shrink([false, true]).show(ui, |ui| {
        for item in items {
            let (fill, stroke, text_color) = banner_colors(item.tone);
            egui::Frame::new()
                .fill(fill)
                .stroke(stroke)
                .corner_radius(CornerRadius::same(8))
                .inner_margin(egui::Margin::symmetric(10, 7))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    // Long text wraps, also inside a path without spaces; buttons keep their own column.
                    let label = |ui: &mut egui::Ui| {
                        ui.add(
                            egui::Label::new(RichText::new(&item.text).color(text_color))
                                .wrap_mode(egui::TextWrapMode::Wrap),
                        );
                    };
                    let has_close = item.dismiss_key.is_some();
                    let has_action = item.action.is_some();
                    if has_close || has_action {
                        ui.horizontal_top(|ui| {
                            let reserved = if has_action { ACTION_COLUMN } else { 0.0 }
                                + if has_close { CLOSE_COLUMN } else { 0.0 };
                            let text_width = (ui.available_width() - reserved).max(40.0);
                            ui.allocate_ui_with_layout(
                                egui::vec2(text_width, 0.0),
                                egui::Layout::top_down(egui::Align::Min),
                                |ui| {
                                    ui.set_width(text_width);
                                    label(ui);
                                },
                            );
                            if let Some(action) = item.action {
                                let btn = egui::Button::new(RichText::new(action_label(action)).color(text_color))
                                    .stroke(Stroke::new(1.0, text_color));
                                if ui.add(btn).clicked() {
                                    event = Some(BannerEvent::Action(action));
                                }
                            }
                            if let Some(key) = &item.dismiss_key {
                                let close = egui::Button::new(RichText::new("✕").size(13.0).color(text_color)).frame(false);
                                if ui.add(close).on_hover_text(tr("button.close")).clicked() {
                                    event = Some(BannerEvent::Dismiss(key.clone()));
                                }
                            }
                        });
                    } else {
                        label(ui);
                    }
                });
        }
    });
    event
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::theme::contrast_ratio;
    use chrono::Utc;

    fn empty() -> BannerInput<'static> {
        BannerInput {
            quit_waiting: false,
            routing_names: &[],
            locked_vault_open: false,
            worker_gone: false,
            pause_text: None,
            week_banner: None,
            scan_error: None,
            settings_error: None,
            settings_path: None,
            alerts: &[],
            notice: None,
            notice_expires: false,
        }
    }

    const NOW: i64 = 1_800_000_000;
    /// A full hour, as real windows reset.
    const RESET: i64 = 500_010 * 3600;

    fn week_view(percent: f32, resets_at: i64, updated_at: i64) -> LimitsView {
        use crate::limits::{LimitSeverity, LimitSnapshot, LimitSource, LimitWindow, merge};
        let snapshot = LimitSnapshot {
            source: LimitSource::Statusline,
            session: None,
            week: Some(LimitWindow { percent, resets_at, severity: LimitSeverity::Normal, updated_at }),
            scoped: Vec::new(),
        };
        merge(Some(&snapshot), None, NOW, None)
    }

    #[test]
    fn week_banner_at_90_and_not_after_dismiss() {
        assert_eq!(week_banner(&week_view(89.0, RESET, NOW), None, NOW), None);
        let item = week_banner(&week_view(90.0, RESET, NOW), None, NOW).expect("a banner at 90 %");
        assert_eq!((item.id, item.tone, item.action), ("limits.week", Tone::Amber, None));
        assert_eq!(item.dismiss_key.as_deref(), Some("limits.week:500010"));
        assert!(item.text.starts_with("Wochenlimit fast erreicht, Reset "), "{}", item.text);
        assert!(!item.text.contains("bis"), "{}", item.text);
        assert_eq!(week_banner(&week_view(95.0, RESET, NOW), Some(500_010), NOW), None);
    }

    #[test]
    fn dismiss_survives_slightly_different_reset_time() {
        for resets_at in [RESET - 1, RESET, RESET + 1] {
            assert_eq!(week_banner(&week_view(92.0, resets_at, NOW), Some(500_010), NOW), None, "{resets_at}");
        }
    }

    #[test]
    fn new_window_shows_banner_again() {
        let next = week_view(92.0, RESET + 7 * 24 * 3600, NOW);
        assert!(week_banner(&next, Some(500_010), NOW).is_some());
    }

    #[test]
    fn banner_hidden_when_stale() {
        let stale = week_view(95.0, RESET, NOW - crate::limits::STALE_AFTER_S - 1);
        assert_eq!(week_banner(&stale, None, NOW), None);
    }

    #[test]
    fn the_week_banner_sits_after_the_pause() {
        let week = week_banner(&week_view(95.0, RESET, NOW), None, NOW);
        let items = banner_items(&BannerInput { pause_text: Some("p".into()), week_banner: week, ..empty() });
        assert_eq!(items.iter().map(|i| i.id).collect::<Vec<_>>(), ["pause", "limits.week"]);
    }

    #[test]
    fn nothing_to_say_means_no_banner() {
        assert!(banner_items(&empty()).is_empty());
    }

    #[test]
    fn every_v1_banner_is_reachable_in_v1_order() {
        let notice = Notice { kind: NoticeKind::Info, text: "gestartet".into() };
        let alerts = [Alert::BudgetExceeded, Alert::LowBalance, Alert::MaxPaused(Utc::now())];
        let path = Path::new(r"C:\x\settings.json");
        let input = BannerInput {
            quit_waiting: true,
            routing_names: &["ANTHROPIC_BASE_URL"],
            worker_gone: true,
            pause_text: Some("Max pausiert bis 17:42 (5-Stunden-Limit)".into()),
            scan_error: Some("Ordner nicht gefunden"),
            settings_error: Some("Einstellungsdatei kaputt."),
            settings_path: Some(path),
            alerts: &alerts,
            notice: Some(&notice),
            ..empty()
        };
        let texts: Vec<String> = banner_items(&input).into_iter().map(|i| i.text).collect();
        assert_eq!(texts.len(), 9, "{texts:#?}");
        assert!(texts[0].starts_with("Der Start läuft noch"));
        assert!(texts[1].contains("ANTHROPIC_BASE_URL"));
        assert!(texts[2].contains("Hintergrunddienst"));
        assert!(texts[3].starts_with("Max pausiert bis"));
        assert_eq!(texts[4], "Fehler beim Lesen der Protokolle: Ordner nicht gefunden");
        assert_eq!(texts[5], r"Einstellungsdatei kaputt. Datei: C:\x\settings.json");
        assert!(texts[6].starts_with("Monatsbudget erreicht"));
        assert!(texts[7].starts_with("Guthaben (geschätzt) unter"));
        assert_eq!(texts[8], "gestartet");
    }

    #[test]
    fn a_failed_save_is_not_called_a_reading_error() {
        let save = "Zustand konnte nicht gespeichert werden: Zugriff verweigert (os error 5)";
        let items = banner_items(&BannerInput { scan_error: Some(save), ..empty() });
        assert_eq!(items[0].text, save);
        let read = banner_items(&BannerInput { scan_error: Some("Ordner fehlt"), ..empty() });
        assert_eq!(read[0].text, "Fehler beim Lesen der Protokolle: Ordner fehlt");
    }

    #[test]
    fn severity_maps_to_tone_and_green_never_appears() {
        let info = Notice { kind: NoticeKind::Info, text: "i".into() };
        let err = Notice { kind: NoticeKind::Error, text: "e".into() };
        let tone_of = |n: &Notice| banner_items(&BannerInput { notice: Some(n), ..empty() })[0].tone;
        assert_eq!(tone_of(&info), Tone::Neutral);
        assert_eq!(tone_of(&err), Tone::Amber);
        let alerts = [Alert::LowBalance];
        let warn = banner_items(&BannerInput { alerts: &alerts, routing_names: &["X"], ..empty() });
        assert!(warn.iter().all(|i| i.tone == Tone::AmberOutline));
        let all = banner_items(&BannerInput { worker_gone: true, quit_waiting: true, ..empty() });
        assert!(all.iter().all(|i| i.tone != Tone::Green));
    }

    #[test]
    fn a_max_pause_alert_has_no_second_banner() {
        let alerts = [Alert::MaxPaused(Utc::now())];
        assert!(banner_items(&BannerInput { alerts: &alerts, ..empty() }).is_empty());
    }

    #[test]
    fn locked_vault_item_is_red_with_close_action_and_no_dismiss() {
        let items = banner_items(&BannerInput { locked_vault_open: true, ..empty() });
        let item = items.iter().find(|i| i.id == "locked_vault").expect("locked_vault item present");
        assert_eq!(item.tone, Tone::Red);
        assert_eq!(item.action, Some(BannerAction::CloseObsidian));
        assert_eq!(item.dismiss_key, None);
    }

    #[test]
    fn no_locked_vault_item_when_flag_false() {
        let items = banner_items(&BannerInput { locked_vault_open: false, ..empty() });
        assert!(!items.iter().any(|i| i.id == "locked_vault"));
    }

    #[test]
    fn notice_is_the_only_dismissible_item_and_only_when_it_stays() {
        // The notice has a close button unless it removes itself (the self-expiring "started" notice).
        let notice = Notice { kind: NoticeKind::Info, text: "i".into() };
        let alerts = [Alert::LowBalance];
        let lasting = banner_items(&BannerInput {
            quit_waiting: true,
            alerts: &alerts,
            notice: Some(&notice),
            notice_expires: false,
            ..empty()
        });
        assert_eq!(lasting.iter().filter(|i| i.dismiss_key.is_some()).count(), 1);
        let notice_item = lasting.iter().find(|i| i.id == "notice").unwrap();
        assert_eq!(notice_item.dismiss_key, Some("notice".to_string()));

        let expiring = banner_items(&BannerInput {
            quit_waiting: true,
            alerts: &alerts,
            notice: Some(&notice),
            notice_expires: true,
            ..empty()
        });
        assert!(expiring.iter().all(|i| i.dismiss_key.is_none()));

        // No notice at all: nothing is dismissible, even with other banners present.
        let none = banner_items(&BannerInput { quit_waiting: true, alerts: &alerts, ..empty() });
        assert!(none.iter().all(|i| i.dismiss_key.is_none()));
    }

    #[test]
    fn item_ids_are_unique_and_stable() {
        let notice = Notice { kind: NoticeKind::Info, text: "i".into() };
        let alerts = [Alert::BudgetExceeded, Alert::LowBalance];
        let path = Path::new(r"C:\x\settings.json");
        let input = BannerInput {
            quit_waiting: true,
            routing_names: &["X"],
            locked_vault_open: true,
            worker_gone: true,
            pause_text: Some("p".into()),
            week_banner: None,
            scan_error: Some("e"),
            settings_error: Some("s"),
            settings_path: Some(path),
            alerts: &alerts,
            notice: Some(&notice),
            notice_expires: false,
        };
        let ids: Vec<&str> = banner_items(&input).iter().map(|i| i.id).collect();
        let unique: std::collections::BTreeSet<_> = ids.iter().collect();
        assert_eq!(ids.len(), unique.len(), "ids must be unique: {ids:?}");
        // Same input, same ids in the same order: ids are stable, not freshly generated per call.
        assert_eq!(banner_items(&input).iter().map(|i| i.id).collect::<Vec<_>>(), ids);
    }

    #[test]
    fn banner_text_has_aa_contrast_on_every_fill() {
        for tone in [Tone::Amber, Tone::AmberOutline, Tone::Neutral, Tone::Cyan, Tone::CyanOutline, Tone::Red] {
            let (fill, _, text) = banner_colors(tone);
            let r = contrast_ratio(text, fill);
            assert!(r >= 4.5, "{tone:?}: {r}");
        }
    }

    #[test]
    fn red_banner_text_contrast_at_least_4_5() {
        let (fill, _, text) = banner_colors(Tone::Red);
        let r = contrast_ratio(text, fill);
        assert!(r >= 4.5, "Red banner text contrast was only {r}");
    }
}
