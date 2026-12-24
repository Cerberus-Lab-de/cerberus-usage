//! The cockpit pieces: top bar, mode card with the start buttons, figure cards, API line, progress.

use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, Margin, RichText, Sense, Shadow, Stroke, StrokeKind, vec2,
};

use super::chart::{bar_tooltip, sparkline};
use super::details::figure_value;
use super::limit_bars::{CardBar, is_card_note, limit_bar};
use super::theme::palette::*;
use crate::analytics::ApiError;
use crate::cards::{ApiCard, BalanceCard};
use crate::format::{format_time_by, progress_text, requests_text, unpriced_text};
use crate::i18n::{tr, tr_args};
use crate::launcher::Mode;
use crate::report::{Bucket, Report};
use crate::vaults::{Vault, same_path, vault_key};
use crate::view::{DayBar, DetailKind, ModeCard, ModeDisplay, Tone, day_bars};
use chrono::{DateTime, Datelike, NaiveDate};

const CARD_RADIUS: u8 = 10;
const TILE_MARGIN: i8 = 10;
/// Amount text size in a tile.
const VALUE_SIZE: f32 = 24.0;
/// Height of the mini history and of the balance bar's row.
const SPARK_HEIGHT: f32 = 26.0;

/// Top bar: logo and name left, gear right. The gear toggles the settings drawer flag.
pub fn top_bar(ui: &mut egui::Ui, logo: &egui::TextureHandle, drawer_open: &mut bool) {
    ui.horizontal(|ui| {
        ui.add(egui::Image::new(logo).fit_to_exact_size(vec2(22.0, 22.0)));
        ui.label(RichText::new("Cerberus Usage").size(14.0).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let color = if *drawer_open { CYAN } else { MUTED };
            let gear = egui::Button::new(RichText::new("⚙").size(15.0).color(color))
                .min_size(vec2(28.0, 28.0))
                .stroke(Stroke::new(1.0, if *drawer_open { CYAN_DARK } else { LINE }));
            if ui.add(gear).on_hover_text(tr("ui.settings")).on_hover_cursor(CursorIcon::PointingHand).clicked() {
                *drawer_open = !*drawer_open;
            }
        });
    });
}

/// Fill, stroke and title colour of the mode card. Green only for `Tone::Green`.
fn mode_colors(tone: Tone) -> (Color32, Stroke, Color32) {
    match tone {
        Tone::Green => (PANEL.lerp_to_gamma(OK_GREEN, 0.10), Stroke::new(1.0, OK_GREEN.gamma_multiply(0.6)), OK_GREEN),
        Tone::Amber => (PANEL.lerp_to_gamma(AMBER, 0.10), Stroke::new(1.0, AMBER.gamma_multiply(0.7)), AMBER),
        Tone::AmberOutline => (PANEL, Stroke::new(1.5, AMBER), AMBER),
        Tone::Neutral => (PANEL, Stroke::new(1.0, NEUTRAL.gamma_multiply(0.6)), TEXT),
        Tone::Cyan => (PANEL.lerp_to_gamma(CYAN, 0.10), Stroke::new(1.0, CYAN.gamma_multiply(0.6)), CYAN),
        Tone::CyanOutline => (PANEL, Stroke::new(1.5, CYAN), CYAN),
        // Never a real mode; kept solid (like the red banner) only so the match stays exhaustive.
        Tone::Red => (RED, Stroke::new(1.0, RED), BG),
    }
}

/// Which start tile is marked: the running mode, Max while nothing runs, never Max during a pause.
pub fn highlighted(mode: ModeDisplay, paused: bool) -> Option<Mode> {
    let mark = match mode {
        ModeDisplay::Max | ModeDisplay::Closed => Mode::Max,
        ModeDisplay::ApiKey => Mode::ApiKey,
        ModeDisplay::FreeLlm => Mode::FreeLlm,
        ModeDisplay::Unknown => return None,
    };
    (!(paused && mark == Mode::Max)).then_some(mark)
}

/// Screen-reader name of a start tile: the full action, not just its two short words.
fn start_tile_name(mode: Mode) -> String {
    tr(match mode {
        Mode::Max => "button.start_max",
        Mode::ApiKey => "button.start_api",
        Mode::FreeLlm => "button.freellm",
    })
}

/// Hover and keyboard ring of a start tile: stroke and how far inside the tile it runs.
fn focus_ring(marked: bool) -> (Stroke, f32) {
    // The marked tile has a cyan border already, so its ring is light and runs inside.
    if marked { (Stroke::new(2.0, TEXT), 3.0) } else { (Stroke::new(1.5, CYAN), 0.0) }
}

/// Height of a start tile: two lines while nothing runs, one line once Obsidian is open.
fn tile_height(compact: bool) -> f32 {
    if compact { 30.0 } else { 54.0 }
}

/// The FreeLLM tile while FreeLLMAPI is not installed: it offers the installation instead of a start.
fn install_tile(ui: &mut egui::Ui, width: f32, compact: bool, enabled: bool, blocked: Option<&str>) -> bool {
    let button = egui::Button::new("").fill(PANEL2).stroke(Stroke::new(1.0, CYAN)).min_size(vec2(width, tile_height(compact)));
    let response = ui.add_enabled(enabled, button);
    let name = tr("button.freellm_install");
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, name.clone()));
    let dim = |c: Color32| if enabled { c } else { c.gamma_multiply(0.5) };
    let center = response.rect.center();
    let font = |size: f32| egui::FontId::proportional(size);
    if compact {
        ui.painter().text(center, egui::Align2::CENTER_CENTER, tr("button.freellm_install"), font(13.0), dim(CYAN));
    } else {
        ui.painter().text(center - vec2(0.0, 8.0), egui::Align2::CENTER_CENTER, tr("tile.free.title"), font(14.0), dim(CYAN));
        ui.painter().text(center + vec2(0.0, 10.0), egui::Align2::CENTER_CENTER, tr("tile.free.install"), font(11.0), dim(TEXT));
    }
    if response.hovered() || response.has_focus() {
        ui.painter().rect_stroke(response.rect, CornerRadius::same(8), Stroke::new(1.5, CYAN), StrokeKind::Inside);
    }
    let response = match blocked {
        Some(text) => response.on_disabled_hover_text(text),
        None => response,
    };
    response.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

/// One start button. `compact` drops the second line to a hover text. Returns true when clicked.
fn start_tile(ui: &mut egui::Ui, mode: Mode, width: f32, compact: bool, marked: bool, enabled: bool, blocked: Option<&str>) -> bool {
    let (title, sub, color, edge) = match mode {
        Mode::Max => ("tile.max.title", "tile.max.sub", TEXT, LINE),
        Mode::ApiKey => ("tile.api.title", "tile.api.sub", AMBER, AMBER.gamma_multiply(0.5)),
        Mode::FreeLlm => ("tile.free.title", "tile.free.sub", CYAN, LINE),
    };
    let (fill, stroke) = if marked {
        (highlight_fill(), Stroke::new(1.5, CYAN))
    } else {
        (PANEL2, Stroke::new(1.0, edge))
    };
    let button = egui::Button::new("").fill(fill).stroke(stroke).min_size(vec2(width, tile_height(compact)));
    let response = ui.add_enabled(enabled, button);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, start_tile_name(mode)));
    // The texts are painted, so a disabled tile has to be dimmed by hand.
    let dim = |c: Color32| if enabled { c } else { c.gamma_multiply(0.5) };
    let center = response.rect.center();
    let font = |size: f32| egui::FontId::proportional(size);
    if compact {
        ui.painter().text(center, egui::Align2::CENTER_CENTER, tr(title), font(13.0), dim(color));
    } else {
        ui.painter().text(center - vec2(0.0, 8.0), egui::Align2::CENTER_CENTER, tr(title), font(14.0), dim(color));
        ui.painter().text(center + vec2(0.0, 10.0), egui::Align2::CENTER_CENTER, tr(sub), font(11.0), dim(MUTED));
    }
    if response.hovered() || response.has_focus() {
        let (ring, inset) = focus_ring(marked);
        let radius = CornerRadius::same(8 - inset as u8);
        ui.painter().rect_stroke(response.rect.shrink(inset), radius, ring, StrokeKind::Inside);
    }
    let response = match blocked {
        Some(text) => response.on_disabled_hover_text(text),
        None if compact => response.on_hover_text(tr(sub)),
        None => response,
    };
    response.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

/// Fill of the marked start tile.
fn highlight_fill() -> Color32 {
    PANEL.lerp_to_gamma(CYAN, 0.12)
}

/// The vault list and where to write the user's choice, for the picker row of the mode card.
/// Hidden entirely when the list is empty (see `mode_card_ui`).
pub struct VaultPick<'a> {
    pub list: &'a [Vault],
    /// The picked vault's path (`vaults::vault_key`), never its `obsidian.json` id.
    pub selected: &'a mut Option<String>,
}

/// Short, user-facing label for a vault: its folder name, or the vault id if the path has none
/// (e.g. a bare drive root).
fn vault_label(v: &Vault) -> String {
    v.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| v.id.clone())
}

/// What the FreeLLM tile offers while FreeLLMAPI is not installed.
#[derive(Debug, Default)]
pub struct FreeLlmMissing {
    /// Set when "install" was clicked.
    pub install: bool,
}

/// The mode card with the three start buttons and, above them, the vault picker. `compact`: Obsidian
/// is running, so the buttons are a small switch row. Returns the
/// mode whose button was clicked. While a launch runs every button is off and a spinner shows what
/// happens. `blocked`: why no button may be used now (an update is running). `vaults`: the vault
/// list for the picker row; `None` or an empty list hides the row entirely.
#[allow(clippy::too_many_arguments)]
pub fn mode_card_ui(
    ui: &mut egui::Ui,
    card: ModeCard,
    highlight: Option<Mode>,
    compact: bool,
    launching: Option<(Mode, bool)>,
    blocked: Option<&str>,
    vaults: Option<VaultPick>,
    mut freellm_missing: Option<&mut FreeLlmMissing>,
) -> Option<Mode> {
    let (fill, stroke, title_color) = mode_colors(card.tone);
    let mut start = None;
    egui::Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::same(if compact { 12 } else { 14 }))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let (dot, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
                let dot_color = if card.tone == Tone::Neutral { NEUTRAL } else { title_color };
                ui.painter().circle_filled(dot.center(), 4.0, dot_color);
                ui.label(RichText::new(card.title).size(17.0).strong().color(title_color));
            });
            wrapped(ui, RichText::new(card.hint).small().color(MUTED));
            ui.add_space(4.0);
            if let Some(pick) = vaults
                && !pick.list.is_empty()
            {
                if let [only] = pick.list {
                    // A single vault: nothing to pick, so no combo — a plain label, per the brief
                    // ("label only for one vault"). Still seeds `selected` so the launch request
                    // carries a vault even if nothing was ever clicked.
                    // The selection key is the vault path (`vaults::vault_key`), never the id.
                    let key = vault_key(only);
                    if pick.selected.as_deref() != Some(key.as_str()) {
                        *pick.selected = Some(key);
                    }
                    ui.label(RichText::new(vault_label(only)).color(MUTED));
                } else {
                    let is_selected = |v: &Vault| pick.selected.as_deref().is_some_and(|s| same_path(s, &vault_key(v)));
                    let shown = pick
                        .list
                        .iter()
                        .find(|v| is_selected(v))
                        .map(vault_label)
                        .unwrap_or_else(|| tr("vault.picker.label"));
                    let mut clicked = None;
                    egui::ComboBox::from_id_salt("freellm-vault-picker").selected_text(shown).show_ui(ui, |ui| {
                        for v in pick.list {
                            if ui.selectable_label(is_selected(v), vault_label(v)).clicked() {
                                clicked = Some(vault_key(v));
                            }
                        }
                    });
                    if clicked.is_some() {
                        *pick.selected = clicked;
                    }
                }
                ui.add_space(4.0);
            }
            let heading = if compact { "cockpit.restart_heading" } else { "cockpit.start_heading" };
            ui.label(RichText::new(tr(heading)).small().color(MUTED));
            let idle = launching.is_none() && blocked.is_none();
            let width = (ui.available_width() - 2.0 * ui.spacing().item_spacing.x) / 3.0;
            ui.horizontal(|ui| {
                for mode in [Mode::Max, Mode::ApiKey, Mode::FreeLlm] {
                    if mode == Mode::FreeLlm
                        && let Some(missing) = freellm_missing.as_deref_mut()
                    {
                        missing.install |= install_tile(ui, width, compact, idle, blocked);
                    } else if start_tile(ui, mode, width, compact, highlight == Some(mode), idle, blocked) {
                        start = Some(mode);
                    }
                }
            });
            // Never a dead end: a server running elsewhere can still be used.
            if freellm_missing.is_some() {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Min), |ui| {
                    let anyway = egui::Button::new(RichText::new(tr("cockpit.freellm_anyway")).small().color(MUTED)).frame(false);
                    if ui.add_enabled(idle, anyway).on_hover_cursor(CursorIcon::PointingHand).clicked() {
                        start = Some(Mode::FreeLlm);
                    }
                });
            }
            if let Some((_, confirmed)) = launching {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr(if confirmed { "cockpit.launch.closing" } else { "cockpit.launch.starting" }));
                });
            }
        });
    start
}

/// One clickable number card.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Figure {
    pub kind: DetailKind,
    pub label: String,
    pub value: String,
    /// Lines under the value: text and whether it is a warning.
    pub lines: Vec<(String, bool)>,
    /// Daily cost for the mini history; empty on the balance tile.
    pub spark: Vec<DayBar>,
    /// Fill of the balance bar in percent.
    pub share: Option<u8>,
}

fn bucket_lines(b: &Bucket) -> Vec<(String, bool)> {
    let mut lines = vec![(requests_text(b.requests), false)];
    if let Some(text) = unpriced_text(b.unpriced_requests) {
        lines.push((text, true));
    }
    lines
}

/// The three cost cards: Heute, Monat, Guthaben. `balance_issue`: the balance has a note or an
/// error that the opened area explains.
pub fn figures(report: &Report, balance: &BalanceCard, balance_issue: bool, today: NaiveDate) -> Vec<Figure> {
    let balance_figure = match balance {
        BalanceCard::NoBaseline => Figure {
            kind: DetailKind::Balance,
            label: tr("cockpit.label.balance"),
            value: "–".to_string(),
            lines: vec![(tr("cockpit.balance.no_baseline"), false)],
            spark: Vec::new(),
            share: None,
        },
        BalanceCard::Estimate { value, deducted, share, .. } => {
            // One short line; the opened area has the full explanation.
            let line = match (*deducted, balance_issue, share) {
                (false, ..) => (tr("cockpit.balance.estimated_no_deduction"), true),
                (true, true, _) => (tr("cockpit.balance.estimated_note"), true),
                (true, false, Some((_, total))) => (tr_args("cockpit.balance.of", &[("amount", total)]), false),
                (true, false, None) => (tr("cockpit.balance.estimated"), false),
            };
            Figure {
                kind: DetailKind::Balance,
                label: tr("cockpit.label.balance"),
                value: value.clone(),
                lines: vec![line],
                spark: Vec::new(),
                share: share.as_ref().map(|(percent, _)| *percent),
            }
        }
    };
    vec![
        Figure {
            kind: DetailKind::Today,
            label: tr("cockpit.label.today"),
            value: figure_value(&report.today),
            lines: bucket_lines(&report.today),
            spark: day_bars(&report.by_day, &report.free_by_day, today, 7),
            share: None,
        },
        Figure {
            kind: DetailKind::Month,
            label: tr("cockpit.label.month"),
            value: figure_value(&report.month),
            lines: bucket_lines(&report.month),
            spark: day_bars(&report.by_day, &report.free_by_day, today, today.day() as usize),
            share: None,
        },
        balance_figure,
    ]
}

/// The card explains missing data once, but not above a pause: that text already says what is wrong.
fn shows_no_data_line(bars: &[CardBar; 2], pause_text: Option<&str>) -> bool {
    pause_text.is_none() && bars.iter().all(|b| b.text == bars[0].text && is_card_note(&b.text))
}

/// The Max limits as two bars across the window; a click opens the Max details.
pub fn limits_card(ui: &mut egui::Ui, bars: &[CardBar; 2], pause_text: Option<&str>, open: bool) -> egui::Response {
    let mut frame = card_frame(12, open);
    frame = frame.inner_margin(Margin::same(12));
    let inner = frame.show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.style_mut().interaction.selectable_labels = false;
        ui.spacing_mut().item_spacing.y = 4.0;
        let title = format!("{}{}", tr("limits.heading"), if open { " ▴" } else { "" });
        ui.label(RichText::new(title).small().color(MUTED));
        for bar in bars {
            limit_bar(ui, bar);
        }
        if shows_no_data_line(bars, pause_text) {
            wrapped(ui, RichText::new(&bars[0].text).small().color(MUTED));
        }
        if let Some(text) = pause_text {
            wrapped(ui, RichText::new(text).small().color(AMBER));
        }
    });
    // The texts count down, so draw again even when nothing else happens.
    ui.ctx().request_repaint_after(std::time::Duration::from_secs(30));
    let response = card_click(ui, inner.response.rect, DetailKind::Max, open);
    let clock: Vec<String> =
        bars.iter().filter(|b| !b.hover.is_empty()).map(|b| format!("{}: {}", b.label, b.hover)).collect();
    if clock.is_empty() { response } else { response.on_hover_text(clock.join("\n")) }
}

/// Font size of a tile's amount: the big size, smaller only if it would not fit.
pub fn fitted_size(natural_width: f32, available: f32) -> f32 {
    if natural_width <= available { VALUE_SIZE } else { VALUE_SIZE * available / natural_width }
}

/// Width of one of three tiles in a row of `available` pixels.
fn tile_width(available: f32, spacing: f32) -> f32 {
    ((available - 2.0 * spacing) / 3.0).floor()
}

/// Text width inside a tile: its margin and 1 px stroke come off both sides.
fn tile_inner_width(width: f32) -> f32 {
    (width - 2.0 * f32::from(TILE_MARGIN) - 2.0).max(40.0)
}

fn kind_name(kind: DetailKind) -> String {
    tr(match kind {
        DetailKind::Today => "cockpit.card.today",
        DetailKind::Month => "cockpit.card.month",
        DetailKind::Balance => "cockpit.card.balance",
        DetailKind::Max => "cockpit.card.max",
    })
}

/// Screen-reader label of a figure card.
pub fn card_accessible_label(kind: DetailKind, open: bool) -> String {
    tr_args(if open { "cockpit.card.close" } else { "cockpit.card.open" }, &[("name", &kind_name(kind))])
}

/// A rounded, clickable card of exactly `width`. Label on top, big number below, short muted lines
/// that wrap inside the card. Hover or keyboard focus: cyan ring and pointer; open: dark cyan stroke and glow.
fn figure_card(ui: &mut egui::Ui, width: f32, figure: &Figure, open: bool) -> egui::Response {
    let inner_width = tile_inner_width(width);
    let frame = card_frame(TILE_MARGIN, open);
    let inner = ui
        .allocate_ui_with_layout(vec2(width, 0.0), egui::Layout::top_down(egui::Align::Min), |ui| {
            frame.show(ui, |ui| {
                ui.set_width(inner_width);
                ui.set_max_width(inner_width);
                ui.set_min_height(118.0);
                ui.style_mut().interaction.selectable_labels = false;
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.add(egui::Label::new(
                    RichText::new(format!("{}{}", figure.label, if open { " ▴" } else { "" })).small().color(MUTED),
                ));
                let font = egui::FontId::proportional(VALUE_SIZE);
                let natural = ui.painter().layout_no_wrap(figure.value.clone(), font, TEXT).size().x;
                let size = fitted_size(natural, inner_width);
                ui.add(egui::Label::new(RichText::new(&figure.value).size(size).strong().color(TEXT)));
                if !figure.spark.is_empty() {
                    sparkline(ui, &figure.spark, SPARK_HEIGHT);
                    let span = if figure.kind == DetailKind::Today { "cockpit.spark.week" } else { "cockpit.spark.month" };
                    ui.label(RichText::new(tr(span)).size(10.0).color(MUTED));
                } else if let Some(percent) = figure.share {
                    share_bar(ui, percent);
                }
                for (text, warn) in &figure.lines {
                    ui.add(egui::Label::new(RichText::new(text).small().color(if *warn { AMBER } else { MUTED })).wrap());
                }
            })
        })
        .inner;
    let response = card_click(ui, inner.response.rect, figure.kind, open);
    // Seven days fit a hover text; a whole month is what the details are for.
    if figure.kind == DetailKind::Today && !figure.spark.is_empty() {
        return response.on_hover_ui(|ui| {
            for bar in &figure.spark {
                ui.label(bar_tooltip(bar));
            }
        });
    }
    response
}

/// Panel look of a clickable card; an open one has a dark cyan stroke and a glow.
fn card_frame(margin: i8, open: bool) -> egui::Frame {
    let frame = egui::Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(CARD_RADIUS))
        .inner_margin(Margin::same(margin));
    if !open {
        return frame;
    }
    frame
        .stroke(Stroke::new(1.0, CYAN_DARK))
        .shadow(Shadow { offset: [0, 0], blur: 12, spread: 0, color: CYAN.gamma_multiply(0.15) })
}

/// Makes a drawn card a button: pointer, screen-reader label, cyan ring on hover or focus.
fn card_click(ui: &mut egui::Ui, rect: egui::Rect, kind: DetailKind, open: bool) -> egui::Response {
    // The id follows the card, not its label, so a language change keeps the widget state.
    let id = egui::Id::unique(("figure", format!("{kind:?}")));
    let response = ui.interact(rect, id, Sense::click()).on_hover_cursor(CursorIcon::PointingHand);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, card_accessible_label(kind, open)));
    if response.hovered() || response.has_focus() {
        ui.painter().rect_stroke(rect, CornerRadius::same(CARD_RADIUS), Stroke::new(1.5, CYAN), StrokeKind::Inside);
    }
    response
}

/// How much of baseline plus top-ups is left.
fn share_bar(ui: &mut egui::Ui, percent: u8) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), SPARK_HEIGHT), Sense::hover());
    let track = egui::Rect::from_center_size(rect.center(), vec2(rect.width(), 6.0));
    let radius = CornerRadius::same(3);
    ui.painter().rect_filled(track, radius, PANEL2);
    if percent > 0 {
        let width = (track.width() * f32::from(percent) / 100.0).max(6.0);
        ui.painter().rect_filled(egui::Rect::from_min_size(track.min, vec2(width, track.height())), radius, CYAN);
    }
}

/// The three tiles in one row. Returns the card that was clicked.
pub fn figure_cards(ui: &mut egui::Ui, figures: &[Figure], open: Option<DetailKind>) -> Option<DetailKind> {
    let width = tile_width(ui.available_width(), ui.spacing().item_spacing.x);
    let mut clicked = None;
    ui.horizontal_top(|ui| {
        for figure in figures {
            if figure_card(ui, width, figure, open == Some(figure.kind)).clicked() {
                clicked = Some(figure.kind);
            }
        }
    });
    clicked
}

/// First scan: where the figures will be. A bar and the file count.
pub fn scan_progress(ui: &mut egui::Ui, scanned: usize, total: usize) {
    ui.label(RichText::new(progress_text(scanned, total)).color(MUTED));
    let fraction = if total == 0 { 0.0 } else { (scanned as f32 / total as f32).clamp(0.0, 1.0) };
    ui.add(egui::ProgressBar::new(fraction).desired_height(8.0).fill(CYAN_DARK).animate(false));
}

/// "Not available" (a personal account has no Cost API) is an expected state, not a fault: dim, not amber.
pub fn api_error_is_dim(text: &str) -> bool {
    text == ApiError::NotAvailable.to_string()
}

fn wrapped(ui: &mut egui::Ui, text: RichText) {
    ui.add(egui::Label::new(text).wrap());
}

/// The API states that are expected on a personal account: not a cockpit line, only a note in the
/// balance details.
pub fn api_note(view: &ApiCard) -> Option<String> {
    match view {
        ApiCard::NoKey => Some(tr("api.no_key")),
        ApiCard::Error(text) if api_error_is_dim(text) => Some(tr_args("api.error", &[("error", text.as_str())])),
        _ => None,
    }
}

/// `Kosten geschätzt nach Listenpreis · Stand 19:45`; with the date when not from today.
pub fn footer_text<Tz: chrono::TimeZone>(updated: DateTime<Tz>, now: DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let (key, fallback) = if updated.date_naive() == now.date_naive() {
        ("format.time_short", "%H:%M")
    } else {
        ("format.datetime", "%Y-%m-%d %H:%M:%S")
    };
    tr_args("ui.status_line", &[("time", &format_time_by(&updated, key, fallback))])
}

/// The API cost line or card under the figures. Nothing yet and errors are one line; what
/// `api_note` covers (no key, not available) is shown in the balance details instead.
pub fn api_line(ui: &mut egui::Ui, view: &ApiCard) {
    match view {
        ApiCard::NoKey => {}
        ApiCard::Error(text) if api_error_is_dim(text) => {}
        ApiCard::Pending => wrapped(ui, RichText::new(tr("api.pending")).color(MUTED)),
        ApiCard::Error(text) => {
            wrapped(ui, RichText::new(tr_args("api.error", &[("error", text.as_str())])).color(AMBER));
        }
        ApiCard::Data { today, month, updated, error } => {
            egui::Frame::new()
                .fill(PANEL)
                .stroke(Stroke::new(1.0, LINE))
                .corner_radius(CornerRadius::same(CARD_RADIUS))
                .inner_margin(Margin::same(12))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.y = 2.0;
                    wrapped(ui, RichText::new(tr("api.title")).small().color(MUTED));
                    wrapped(ui, RichText::new(tr_args("api.today", &[("amount", today.as_str())])).size(16.0).strong());
                    wrapped(ui, RichText::new(tr_args("api.month", &[("amount", month.as_str())])));
                    wrapped(ui, RichText::new(tr_args("api.updated", &[("time", updated.as_str())])).small().color(MUTED));
                    wrapped(ui, RichText::new(tr("api.lag")).small().color(MUTED));
                    if let Some(text) = error {
                        let color = if api_error_is_dim(text) { MUTED } else { AMBER };
                        wrapped(ui, RichText::new(text).color(color));
                    }
                });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::cost_note;
    use crate::ui::theme::contrast_ratio;

    fn report() -> Report {
        Report {
            today: Bucket { requests: 352, cost_nano: 25_970_000_000, ..Bucket::default() },
            month: Bucket { requests: 4000, cost_nano: 358_390_000_000, unpriced_requests: 2, ..Bucket::default() },
            ..Report::default()
        }
    }

    fn estimate(deducted: bool) -> BalanceCard {
        let share = deducted.then(|| (87, "$75.00".to_string()));
        BalanceCard::Estimate { value: "65,03 $".into(), deducted, details: vec![], note: None, share }
    }

    fn day(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn cards(balance: &BalanceCard, issue: bool) -> Vec<Figure> {
        figures(&report(), balance, issue, day(2026, 12, 23))
    }

    #[test]
    fn three_cards_in_spec_order() {
        let f = cards(&estimate(true), false);
        let kinds: Vec<_> = f.iter().map(|x| x.kind).collect();
        assert_eq!(kinds, [DetailKind::Today, DetailKind::Month, DetailKind::Balance]);
        assert_eq!(f[0].value, "25,97 $");
        assert_eq!(f[1].value, "358,39 $");
        assert_eq!(f[2].value, "65,03 $");
    }

    #[test]
    fn tiles_keep_the_unpriced_hint_and_no_longer_repeat_the_cost_note() {
        let f = cards(&estimate(true), false);
        assert!(f.iter().all(|x| x.lines.iter().all(|(t, _)| *t != cost_note())));
        assert!(!f[0].lines.iter().any(|(_, warn)| *warn), "today had every request priced");
        assert!(f[1].lines.iter().any(|(t, warn)| *warn && t == "2 Anfragen nicht bewertet"));
    }

    #[test]
    fn today_has_seven_bars_month_has_day_of_month() {
        let f = cards(&estimate(true), false);
        assert_eq!((f[0].spark.len(), f[1].spark.len(), f[2].spark.len()), (7, 23, 0));
        assert!(f[0].spark[6].is_today && f[1].spark[22].is_today);
        let first = figures(&report(), &estimate(true), false, day(2026, 12, 1));
        assert_eq!(first[1].spark.len(), 1);
    }

    #[test]
    fn balance_states_stay_visible_on_the_card() {
        let none = cards(&BalanceCard::NoBaseline, false);
        assert_eq!(none[2].value, "–");
        assert!(none[2].lines[0].0.contains("Noch kein Startwert"));
        let no_deduction = cards(&estimate(false), true);
        assert_eq!(no_deduction[2].lines, [("geschätzt · ohne Kostenabzug".to_string(), true)]);
        let hint = cards(&estimate(true), true);
        assert_eq!(hint[2].lines, [("geschätzt · siehe Details".to_string(), true)]);
        let plain = cards(&estimate(true), false);
        assert_eq!(plain[2].lines, [("von $75.00".to_string(), false)]);
        assert_eq!(plain[2].share, Some(87));
        assert_eq!(no_deduction[2].share, None);
    }

    #[test]
    fn value_shrinks_only_when_too_wide() {
        assert_eq!(fitted_size(80.0, 100.0), 24.0);
        assert_eq!(fitted_size(120.0, 100.0), 20.0);
        assert_eq!(fitted_size(0.0, 100.0), 24.0);
    }

    #[test]
    fn large_amounts_keep_the_tile_size_at_420px() {
        // 420 px window: 396 px content, three tiles with two 8 px gaps.
        let width = tile_width(396.0, 8.0);
        let tile = |value: &str, scale: f32| {
            let ctx = egui::Context::default();
            crate::ui::theme::apply(&ctx);
            ctx.set_pixels_per_point(scale);
            let figure = Figure {
                kind: DetailKind::Month,
                label: "MONAT".into(),
                value: value.into(),
                lines: vec![("82 Anfragen".into(), false)],
                spark: Vec::new(),
                share: None,
            };
            let mut size = egui::Vec2::ZERO;
            // Two frames: fonts and the scale factor apply from the second one on.
            for _ in 0..2 {
                let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                    size = figure_card(ui, width, &figure, false).rect.size();
                });
                out.textures_delta.clear();
            }
            size
        };
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let short = tile("$1.00", scale);
            assert!((short.x - width).abs() < 1.0, "{short:?} vs {width}");
            for amount in ["$12,345.67", "$1,234,567.89", "-$12,345.67"] {
                // A wrapped amount would make the tile taller, an overflowing one wider.
                let size = tile(amount, scale);
                assert!((size - short).length() < 1.0, "{amount} at {scale}: {size:?} vs {short:?}");
            }
        }
    }

    #[test]
    fn the_marked_tile_has_a_focus_ring_of_its_own() {
        let (plain, plain_inset) = focus_ring(false);
        let (marked, inset) = focus_ring(true);
        assert_eq!((plain.color, plain_inset), (CYAN, 0.0));
        // The marked tile already has a cyan border: another colour, set inside it.
        assert_ne!(marked.color, CYAN);
        assert!(inset >= 2.0 && marked.width >= plain.width);
        assert!(contrast_ratio(marked.color, highlight_fill()) >= 3.0);
    }

    #[test]
    fn no_data_line_stays_away_from_a_pause_text() {
        let bars = crate::ui::limit_bars::card_bars(None, None, 0);
        assert!(shows_no_data_line(&bars, None));
        assert!(!shows_no_data_line(&bars, Some("Max pausiert")));
    }

    #[test]
    fn the_api_line_draws_nothing_for_notes() {
        let height = |view: ApiCard| {
            let ctx = egui::Context::default();
            let mut used = 0.0;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                let top = ui.cursor().top();
                api_line(ui, &view);
                used = ui.cursor().top() - top;
            });
            out.textures_delta.clear();
            used
        };
        assert_eq!(height(ApiCard::NoKey), 0.0);
        assert_eq!(height(ApiCard::Error(ApiError::NotAvailable.to_string())), 0.0);
        assert!(height(ApiCard::Pending) > 0.0);
        assert!(height(ApiCard::Error(ApiError::Unauthorized.to_string())) > 0.0);
    }

    #[test]
    fn highlight_follows_the_running_mode() {
        use ModeDisplay as D;
        assert_eq!(highlighted(D::Max, false), Some(Mode::Max));
        assert_eq!(highlighted(D::ApiKey, false), Some(Mode::ApiKey));
        assert_eq!(highlighted(D::FreeLlm, false), Some(Mode::FreeLlm));
        assert_eq!(highlighted(D::Closed, false), Some(Mode::Max));
        assert_eq!(highlighted(D::Closed, true), None);
        assert_eq!(highlighted(D::Max, true), None);
        assert_eq!(highlighted(D::ApiKey, true), Some(Mode::ApiKey));
        assert_eq!(highlighted(D::Unknown, false), None);
    }

    #[test]
    fn start_tiles_keep_their_full_accessible_names() {
        assert_eq!(start_tile_name(Mode::Max), "Mit Max starten");
        assert_eq!(start_tile_name(Mode::ApiKey), "Mit API-Key starten");
        assert_eq!(start_tile_name(Mode::FreeLlm), "Mit FreeLLM starten");
    }

    #[test]
    fn tile_texts_are_readable_on_both_fills() {
        for fg in [TEXT, AMBER, CYAN, MUTED] {
            for bg in [PANEL2, highlight_fill()] {
                assert!(contrast_ratio(fg, bg) >= 4.5, "{fg:?} on {bg:?}");
            }
        }
    }

    #[test]
    fn green_is_only_the_max_card_and_its_text_stays_readable() {
        for tone in [Tone::Amber, Tone::AmberOutline, Tone::Neutral, Tone::Cyan, Tone::CyanOutline, Tone::Red] {
            let (fill, stroke, title) = mode_colors(tone);
            assert_ne!(title, OK_GREEN, "{tone:?}");
            assert_ne!(stroke.color, OK_GREEN, "{tone:?}");
            assert_ne!(fill, OK_GREEN);
        }
        for tone in
            [Tone::Green, Tone::Amber, Tone::AmberOutline, Tone::Neutral, Tone::Cyan, Tone::CyanOutline, Tone::Red]
        {
            let (fill, _, title) = mode_colors(tone);
            assert!(contrast_ratio(title, fill) >= 4.5, "{tone:?} title");
            // Red is never a real mode card (no hint line is ever drawn on it), so the generic
            // MUTED-hint check only applies to tones the mode card actually uses.
            if tone != Tone::Red {
                assert!(contrast_ratio(MUTED, fill) >= 4.5, "{tone:?} hint");
            }
        }
        assert!(contrast_ratio(AMBER, PANEL2) >= 4.5, "API-Key button text");
    }

    #[test]
    fn not_available_is_a_dim_line_other_errors_stay_amber() {
        assert!(api_error_is_dim(&ApiError::NotAvailable.to_string()));
        for e in [ApiError::Unauthorized, ApiError::RateLimited, ApiError::Server(500)] {
            assert!(!api_error_is_dim(&e.to_string()), "{e:?}");
        }
        // The card carries exactly that text for a Cost API that was never available.
        let status = crate::analytics::ApiStatus {
            today_nano: 0,
            month_nano: 0,
            has_data: false,
            updated: chrono::Local::now(),
            since_nano: None,
            error: Some(ApiError::NotAvailable),
            since_error: None,
        };
        match crate::cards::api_card(Some(true), false, Some(&status)) {
            ApiCard::Error(text) => assert!(api_error_is_dim(&text)),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn no_key_and_not_available_are_notes_not_cockpit_lines() {
        assert!(api_note(&ApiCard::NoKey).is_some_and(|t| t.contains("Admin-Key")));
        assert!(api_note(&ApiCard::Error(ApiError::NotAvailable.to_string())).is_some());
        assert_eq!(api_note(&ApiCard::Pending), None);
        assert_eq!(api_note(&ApiCard::Error(ApiError::Unauthorized.to_string())), None);
        let data = ApiCard::Data { today: "$1".into(), month: "$2".into(), updated: "u".into(), error: None };
        assert_eq!(api_note(&data), None);
    }

    #[test]
    fn footer_names_estimate_and_time_only() {
        use chrono::{FixedOffset, TimeZone as _};
        let zone = FixedOffset::east_opt(3600).unwrap();
        let at = |d, h, m| zone.with_ymd_and_hms(2026, 11, d, h, m, 0).unwrap();
        assert_eq!(footer_text(at(9, 19, 45), at(9, 20, 0)), "Kosten geschätzt nach Listenpreis · Stand 19:45");
        assert!(footer_text(at(8, 19, 45), at(9, 8, 0)).contains("08.11.2026"));
    }

    #[test]
    fn card_labels_are_german_and_follow_the_state() {
        assert_eq!(card_accessible_label(DetailKind::Today, false), "Heute, Details öffnen");
        assert_eq!(card_accessible_label(DetailKind::Balance, true), "Guthaben, Details schließen");
    }
}
