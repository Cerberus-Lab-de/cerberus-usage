//! The areas that open under the figure cards: 30-day chart plus bar lists, balance explanation,
//! Max status. Pure row/tab decisions are separate from the drawing so they can be tested.

use std::borrow::Cow;

use chrono::{Local, NaiveDate};
use eframe::egui::{self, Color32, CornerRadius, FontId, RichText, Sense, Shadow, Stroke, vec2};
use eframe::egui::text::{LayoutJob, TextWrapping};

use super::chart::day_chart;
use super::theme::palette::{AMBER, BG, CYAN, CYAN_DARK, LINE, MUTED, PANEL, PANEL2, TEXT};
use super::cost_cell_text;
use crate::analytics::ApiError;
use crate::cards::{BalanceCard, api_error_text};
use crate::format::{
    cost_note, format_count, format_date_by, local_time, money, requests_text, unpriced_text, when_text,
};
use crate::i18n::{tr, tr_args};
use crate::limits::{LimitSource, LimitsView};
use crate::limits_api::ApiState;
use crate::report::{Bucket, Report};
use crate::view::{DetailKind, bar_fraction, day_bars, truncate_name};

/// Longest name shown in a bar row; the full name is in the tooltip.
const NAME_CHARS: usize = 28;
/// Rows shown before "show more".
const MAX_ROWS: usize = 8;
const DAYS: usize = 30;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetailTab {
    Projects,
    Models,
    Days,
}

/// Tabs of a detail area; the balance and Max areas have none.
pub fn tabs_for(kind: DetailKind) -> &'static [DetailTab] {
    match kind {
        DetailKind::Today => &[DetailTab::Projects, DetailTab::Models],
        DetailKind::Month => &[DetailTab::Projects, DetailTab::Models, DetailTab::Days],
        DetailKind::Balance | DetailKind::Max => &[],
    }
}

fn tab_label(tab: DetailTab) -> String {
    tr(match tab {
        DetailTab::Projects => "details.tab.projects",
        DetailTab::Models => "details.tab.models",
        DetailTab::Days => "details.tab.days",
    })
}

/// The tab to show: the wanted one if this detail has it, else the first.
pub fn effective_tab(kind: DetailKind, wanted: DetailTab) -> DetailTab {
    let tabs = tabs_for(kind);
    if tabs.contains(&wanted) { wanted } else { tabs.first().copied().unwrap_or(DetailTab::Projects) }
}

/// (rows shown, rows hidden) for a list of `len` rows.
pub fn visible_rows(len: usize, expanded: bool) -> (usize, usize) {
    if expanded || len <= MAX_ROWS { (len, 0) } else { (MAX_ROWS, len - MAX_ROWS) }
}

/// Headline number of a bucket. A bucket where no request had a price shows a dash, never "$0.00".
pub fn figure_value(b: &Bucket) -> String {
    if b.cost_nano == 0 && b.requests > 0 && b.unpriced_requests >= b.requests {
        "–".to_string()
    } else {
        money(b.cost_nano)
    }
}

pub fn token_summary(b: &Bucket) -> String {
    tr_args(
        "details.tokens",
        &[
            ("input", &format_count(b.input)),
            ("cache", &format_count(b.cache_read.saturating_add(b.cache_write))),
            ("output", &format_count(b.output)),
        ],
    )
}

/// The FreeLLM row's texts: request count, tokens, and the zero cost that a free `Bucket` is
/// guaranteed to have (`Bucket::add_free` never prices a request; see `Report::free_today`'s doc
/// comment). Never summed into the cost total shown above it.
pub fn free_row_texts(free: &Bucket) -> (String, String, String) {
    (requests_text(free.requests), token_summary(free), money(free.cost_nano))
}

/// What the list of a Today/Month detail shows, with its title and the text for "nothing yet".
pub fn rows_for<'a>(kind: DetailKind, tab: DetailTab, report: &'a Report) -> (String, String, Vec<(Cow<'a, str>, &'a Bucket)>) {
    let named = |rows: &'a [(String, Bucket)]| rows.iter().map(|(n, b)| (Cow::Borrowed(n.as_str()), b)).collect::<Vec<_>>();
    match (kind, effective_tab(kind, tab)) {
        (DetailKind::Today, DetailTab::Models) => {
            (tr("details.title.today_model"), tr("details.empty.today"), named(&report.today_by_model))
        }
        (DetailKind::Today, _) => {
            (tr("details.title.today_project"), tr("details.empty.today"), named(&report.today_by_project))
        }
        (_, DetailTab::Models) => (tr("details.title.month_model"), tr("details.empty.month"), named(&report.by_model)),
        (_, DetailTab::Days) => (
            tr("details.title.days"),
            tr("details.empty.days"),
            report.by_day.iter().map(|(d, b)| (Cow::Owned(day_label(*d)), b)).collect(),
        ),
        (_, DetailTab::Projects) => {
            (tr("details.title.month_project"), tr("details.empty.month"), named(&report.by_project))
        }
    }
}

fn day_label(date: NaiveDate) -> String {
    format_date_by(date, "format.date", "%Y-%m-%d")
}

/// Everything a detail area reads. The balance texts come from `cards`, not from here.
pub struct DetailData<'a> {
    pub report: &'a Report,
    pub balance: &'a BalanceCard,
    pub balance_error: Option<&'a ApiError>,
    /// Why there are no API costs (no admin key, not available); see `cockpit::api_note`.
    pub api_note: Option<&'a str>,
    /// The merged Max limits of both sources.
    pub limits: Option<&'a LimitsView>,
    /// How the last usage request went; `None` while source B is off.
    pub limits_api: Option<ApiState>,
}

/// What the user did inside a detail area this frame.
#[derive(Debug, Default, Clone, Copy)]
pub struct DetailOutput {
    pub open_drawer: bool,
}

/// UI state that survives frames and belongs to the area, not to the data.
#[derive(Debug, Clone, Copy)]
pub struct DetailView {
    pub tab: DetailTab,
    pub rows_expanded: bool,
}

impl Default for DetailView {
    fn default() -> Self {
        Self { tab: DetailTab::Projects, rows_expanded: false }
    }
}

/// Runs `body` clipped to `openness` (0..=1) of its measured height. At 1 it is not clipped at all.
/// The measured height is stored under `id` (first frame of an opening: nothing visible yet, the next
/// frame is already animating).
pub fn animated_area<R>(ui: &mut egui::Ui, id: egui::Id, openness: f32, body: impl FnOnce(&mut egui::Ui) -> R) -> Option<R> {
    if openness <= 0.0 {
        return None;
    }
    let known: f32 = ui.data(|d| d.get_temp(id)).unwrap_or(0.0);
    let top = ui.available_rect_before_wrap().min;
    let width = ui.available_width();
    let mut child = ui.new_child(
        egui::UiBuilder::new().max_rect(egui::Rect::from_min_size(top, vec2(width, f32::MAX / 4.0))),
    );
    let visible = (openness < 1.0).then_some(known * openness);
    if let Some(h) = visible {
        child.set_clip_rect(ui.clip_rect().intersect(egui::Rect::from_min_size(top, vec2(width, h))));
    }
    let result = body(&mut child);
    let used = child.min_rect().height();
    ui.data_mut(|d| d.insert_temp(id, used));
    let advance = visible.unwrap_or(used);
    ui.allocate_rect(egui::Rect::from_min_size(top, vec2(width, advance)), Sense::hover());
    Some(result)
}

/// Rounded panel of a detail area.
fn detail_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0, CYAN_DARK))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::same(12))
        .shadow(Shadow { offset: [0, 0], blur: 12, spread: 0, color: CYAN.gamma_multiply(0.12) })
}

/// Segmented switch; `true` when the selection changed.
fn segmented(ui: &mut egui::Ui, current: &mut DetailTab, tabs: &[DetailTab]) -> bool {
    let mut changed = false;
    egui::Frame::new()
        .fill(BG)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(egui::Margin::same(2))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.horizontal(|ui| {
                for &tab in tabs.iter().rev() {
                    let on = *current == tab;
                    let text = RichText::new(tab_label(tab)).color(if on { TEXT } else { MUTED });
                    let button = egui::Button::new(text)
                        .fill(if on { PANEL2 } else { Color32::TRANSPARENT })
                        .stroke(Stroke::NONE)
                        .corner_radius(CornerRadius::same(6));
                    if ui.add(button).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !on {
                        *current = tab;
                        changed = true;
                    }
                }
            });
        });
    changed
}

/// Name and cost on one line, a thin bar below. Returns `true` when "show more" or
/// "Show less" was clicked.
fn bar_rows(ui: &mut egui::Ui, rows: &[(Cow<str>, &Bucket)], empty_text: &str, expanded: bool) -> bool {
    if rows.is_empty() {
        ui.label(RichText::new(empty_text).color(MUTED));
        return false;
    }
    let max = rows.iter().map(|(_, b)| b.cost_nano).max().unwrap_or(0);
    let (shown, hidden) = visible_rows(rows.len(), expanded);
    let font = FontId::proportional(13.0);
    ui.spacing_mut().item_spacing.y = 2.0;
    for (name, b) in &rows[..shown] {
        let width = ui.available_width();
        let (rect, response) = ui.allocate_exact_size(vec2(width, 32.0), Sense::hover());
        let painter = ui.painter_at(rect);
        let value = painter.layout_no_wrap(cost_cell_text(b), font.clone(), TEXT);
        let (short, _) = truncate_name(name, NAME_CHARS);
        let mut job = LayoutJob::simple_singleline(short, font.clone(), TEXT);
        job.wrap = TextWrapping::truncate_at_width((width - value.size().x - 10.0).max(40.0));
        let label = painter.layout_job(job);
        painter.galley(rect.left_top() + vec2(0.0, 2.0), label, TEXT);
        painter.galley(egui::pos2(rect.right() - value.size().x, rect.top() + 2.0), value, TEXT);
        let track = egui::Rect::from_min_size(egui::pos2(rect.left(), rect.bottom() - 8.0), vec2(width, 5.0));
        painter.rect_filled(track, CornerRadius::same(3), PANEL2);
        let fill_w = (width * bar_fraction(b.cost_nano, max)).max(if b.cost_nano > 0 { 2.0 } else { 0.0 });
        painter.rect_filled(egui::Rect::from_min_size(track.min, vec2(fill_w, 5.0)), CornerRadius::same(3), CYAN_DARK);
        response.on_hover_text(tr_args(
            "details.row_hover",
            &[("name", name), ("requests", &requests_text(b.requests)), ("tokens", &token_summary(b))],
        ));
    }
    if hidden > 0 {
        return ui.link(tr_args("details.more", &[("count", &hidden.to_string())])).clicked();
    }
    expanded && rows.len() > MAX_ROWS && ui.link(tr("details.less")).clicked()
}

fn explanation(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).small().color(MUTED));
}

fn warn_line(ui: &mut egui::Ui, text: &str) {
    ui.label(RichText::new(text).color(AMBER));
}

/// Informational "FreeLLM" row: requests, tokens and the zero cost `free_row_texts` reports.
/// Drawn separately from the cost total above, never added into it.
fn free_row(ui: &mut egui::Ui, free: &Bucket) {
    let (requests, tokens, cost) = free_row_texts(free);
    ui.horizontal(|ui| {
        ui.label(RichText::new(tr("details.free.label")).strong());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(RichText::new(cost).color(MUTED));
        });
    });
    ui.label(RichText::new(format!("{requests} · {tokens}")).small().color(MUTED));
}

fn figure_lines(ui: &mut egui::Ui, b: &Bucket) {
    ui.label(requests_text(b.requests));
    ui.label(RichText::new(token_summary(b)).small().color(MUTED));
    if let Some(text) = unpriced_text(b.unpriced_requests) {
        warn_line(ui, &text);
    }
}

fn history(ui: &mut egui::Ui, kind: DetailKind, data: &DetailData, view: &mut DetailView) {
    let tabs = tabs_for(kind);
    view.tab = effective_tab(kind, view.tab);
    ui.horizontal(|ui| {
        let title = if kind == DetailKind::Today { "details.history.today" } else { "details.history.title" };
        ui.label(RichText::new(tr(title)).small().color(MUTED));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if segmented(ui, &mut view.tab, tabs) {
                view.rows_expanded = false;
            }
        });
    });
    if kind == DetailKind::Today {
        figure_lines(ui, &data.report.today);
    } else {
        let today = Local::now().date_naive();
        day_chart(ui, &day_bars(&data.report.by_day, &data.report.free_by_day, today, DAYS));
    }
    let free = if kind == DetailKind::Today { &data.report.free_today } else { &data.report.free_month };
    if free.requests > 0 {
        ui.add_space(2.0);
        free_row(ui, free);
    }
    ui.add_space(2.0);
    let (title, empty, rows) = rows_for(kind, view.tab, data.report);
    ui.label(RichText::new(title).strong());
    if bar_rows(ui, &rows, &empty, view.rows_expanded) {
        view.rows_expanded = !view.rows_expanded;
    }
    if kind == DetailKind::Today {
        explanation(ui, &tr_args("details.cost_line", &[("note", &cost_note())]));
    } else {
        explanation(ui, &tr("details.history.note"));
    }
}

/// How the estimate on the tile above comes about, and the way to change its starting value.
fn balance(ui: &mut egui::Ui, data: &DetailData, out: &mut DetailOutput) {
    ui.label(RichText::new(tr("details.balance.title")).small().color(MUTED));
    let button = match data.balance {
        BalanceCard::NoBaseline => "details.balance.set",
        BalanceCard::Estimate { .. } => "details.balance.change",
    };
    match data.balance {
        BalanceCard::NoBaseline => {
            ui.label(tr_args("details.balance.none", &[("settings", &tr("ui.settings"))]));
        }
        BalanceCard::Estimate { deducted, details, note, .. } => {
            for line in details {
                ui.label(line);
            }
            explanation(ui, &tr(if *deducted { "details.balance.deducted" } else { "details.balance.not_deducted" }));
            if let Some(note) = note {
                warn_line(ui, note);
            }
            if let Some(e) = data.balance_error {
                warn_line(ui, &api_error_text(e));
            }
        }
    }
    if let Some(note) = data.api_note {
        explanation(ui, note);
    }
    ui.add_space(4.0);
    if ui.button(tr(button)).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
        out.open_drawer = true;
    }
}

/// `Woche Fable 0 %`, one line per model with its own weekly window.
fn scoped_lines(view: &LimitsView, now: i64) -> Vec<String> {
    view.scoped
        .iter()
        .map(|scoped| {
            let name = tr_args("limits.scoped_week", &[("model", &scoped.model)]);
            let window = &scoped.window;
            if window.resets_at <= now {
                return format!("{name} · {}", tr("limits.new_window"));
            }
            format!("{name} {:.0} %", window.percent.round())
        })
        .collect()
}

/// Where the shown values come from and when they were fetched, one line per source.
fn source_lines(view: &LimitsView, now: i64) -> Vec<String> {
    let Some(today) = local_time(now) else { return Vec::new() };
    [(LimitSource::Statusline, "limits.source.statusline"), (LimitSource::Api, "limits.source.api")]
        .into_iter()
        .filter_map(|(source, key)| {
            let bars = [view.session, view.week].into_iter().flatten();
            let scoped = view.scoped.iter().filter(|_| source == LimitSource::Api).map(|s| s.window.updated_at);
            // A pause without data has no reset time and no real source.
            let newest = bars
                .filter(|b| b.source == source && b.resets_at.is_some())
                .map(|b| b.updated_at)
                .chain(scoped)
                .max()?;
            let time = when_text(local_time(newest.min(now))?, today);
            Some(tr_args("limits.fetched_at", &[("source", &tr(key)), ("time", &time)]))
        })
        .collect()
}

pub(super) fn api_state_text(state: ApiState) -> String {
    tr(match state {
        ApiState::Off => "limits.api.off",
        ApiState::Ok => "limits.api.ok",
        ApiState::Expired => "limits.api.expired",
        ApiState::RateLimited => "limits.api.rate_limited",
        ApiState::FormatUnknown => "limits.api.format_unknown",
        ApiState::Offline => "limits.api.offline",
        ApiState::NoCredentials => "limits.api.no_credentials",
        ApiState::Failed => "limits.api.failed",
    })
}

/// What the card above has no room for: the model windows, the sources and why the request fails.
fn limit_block(ui: &mut egui::Ui, data: &DetailData) {
    let now = chrono::Utc::now().timestamp();
    let has_data = |v: &&LimitsView| v.session.is_some() || v.week.is_some() || !v.scoped.is_empty();
    if let Some(view) = data.limits.filter(has_data) {
        for line in scoped_lines(view, now) {
            ui.label(line);
        }
        for line in source_lines(view, now) {
            explanation(ui, &line);
        }
    }
    if let Some(state) = data.limits_api.filter(|s| !matches!(s, ApiState::Ok | ApiState::Off)) {
        warn_line(ui, &api_state_text(state));
    }
}

fn max_status(ui: &mut egui::Ui, data: &DetailData) {
    let report = data.report;
    limit_block(ui, data);
    ui.label(RichText::new(tr("details.max.title")).small().color(MUTED));
    ui.label(RichText::new(figure_value(&report.last_5h)).text_style(egui::TextStyle::Name(super::theme::BIG.into())).strong());
    figure_lines(ui, &report.last_5h);
    ui.add_space(2.0);
    // A running pause is on the card above.
    if report.pause.is_none() {
        ui.label(RichText::new(tr("details.max.no_pause")).color(MUTED));
    }
}

/// Draws the area for `kind`. Call inside `animated_area`.
pub fn show(ui: &mut egui::Ui, kind: DetailKind, data: &DetailData, view: &mut DetailView) -> DetailOutput {
    let mut out = DetailOutput::default();
    detail_frame().show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.style_mut().interaction.selectable_labels = false;
        match kind {
            DetailKind::Today | DetailKind::Month => history(ui, kind, data, view),
            DetailKind::Balance => balance(ui, data, &mut out),
            DetailKind::Max => max_status(ui, data),
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bucket(cost_nano: u64, requests: u64, unpriced_requests: u64) -> Bucket {
        Bucket { cost_nano, requests, unpriced_requests, ..Bucket::default() }
    }

    #[test]
    fn today_has_two_tabs_month_three_others_none() {
        assert_eq!(tabs_for(DetailKind::Today), &[DetailTab::Projects, DetailTab::Models]);
        assert_eq!(tabs_for(DetailKind::Month), &[DetailTab::Projects, DetailTab::Models, DetailTab::Days]);
        assert!(tabs_for(DetailKind::Balance).is_empty() && tabs_for(DetailKind::Max).is_empty());
    }

    #[test]
    fn a_tab_a_detail_does_not_have_falls_back_to_the_first() {
        assert_eq!(effective_tab(DetailKind::Today, DetailTab::Days), DetailTab::Projects);
        assert_eq!(effective_tab(DetailKind::Month, DetailTab::Days), DetailTab::Days);
        assert_eq!(effective_tab(DetailKind::Today, DetailTab::Models), DetailTab::Models);
    }

    #[test]
    fn long_lists_are_cut_until_expanded() {
        assert_eq!(visible_rows(3, false), (3, 0));
        assert_eq!(visible_rows(8, false), (8, 0));
        assert_eq!(visible_rows(17, false), (8, 9));
        assert_eq!(visible_rows(17, true), (17, 0));
        assert_eq!(visible_rows(0, false), (0, 0));
    }

    #[test]
    fn fully_unpriced_figures_show_a_dash_not_dollar_zero() {
        assert_eq!(figure_value(&bucket(0, 3, 3)), "–");
        assert_eq!(figure_value(&bucket(0, 0, 0)), "0,00 $");
        assert_eq!(figure_value(&bucket(1_230_000_000, 5, 2)), "1,23 $");
        assert_eq!(figure_value(&bucket(0, 5, 0)), "0,00 $");
    }

    #[test]
    fn lists_follow_card_and_tab() {
        let b = |n| bucket(n, 1, 0);
        let d = |day| NaiveDate::from_ymd_opt(2026, 11, day).unwrap();
        let report = Report {
            by_project: vec![("p-month".into(), b(5))],
            by_model: vec![("m-month".into(), b(4))],
            today_by_project: vec![("p-today".into(), b(3))],
            today_by_model: vec![("m-today".into(), b(2))],
            today_by_cwd: Vec::new(),
            month_by_cwd: Vec::new(),
            by_day: vec![(d(5), b(9)), (d(4), b(8))],
            ..Report::default()
        };
        let first = |kind, tab| rows_for(kind, tab, &report).2[0].0.to_string();
        assert_eq!(first(DetailKind::Today, DetailTab::Projects), "p-today");
        assert_eq!(first(DetailKind::Today, DetailTab::Models), "m-today");
        assert_eq!(first(DetailKind::Today, DetailTab::Days), "p-today", "no Tage tab for today");
        assert_eq!(first(DetailKind::Month, DetailTab::Projects), "p-month");
        assert_eq!(first(DetailKind::Month, DetailTab::Models), "m-month");
        assert_eq!(first(DetailKind::Month, DetailTab::Days), "05.11.2026");
        assert_eq!(rows_for(DetailKind::Month, DetailTab::Days, &report).2.len(), 2);
    }

    #[test]
    fn token_summary_counts_cache_together() {
        let b = Bucket { input: 1000, cache_read: 2000, cache_write: 500, output: 7, ..Bucket::default() };
        assert_eq!(token_summary(&b), "1.000 Ein · 2.500 Cache · 7 Aus");
    }

    const NOW: i64 = 1_800_000_000;

    fn limits_view(updated_at: i64) -> LimitsView {
        use crate::limits::{LimitSeverity, LimitSnapshot, LimitSource, LimitWindow, ScopedWindow, merge};
        let window = |percent| LimitWindow { percent, resets_at: NOW + 3600, severity: LimitSeverity::Normal, updated_at };
        let a = LimitSnapshot {
            source: LimitSource::Statusline,
            session: Some(window(23.0)),
            week: None,
            scoped: Vec::new(),
        };
        let b = LimitSnapshot {
            source: LimitSource::Api,
            session: None,
            week: Some(window(80.0)),
            scoped: vec![ScopedWindow { model: "Fable".into(), window: window(0.0) }],
        };
        merge(Some(&a), Some(&b), NOW, None)
    }

    #[test]
    fn details_list_scoped_week_line() {
        assert_eq!(scoped_lines(&limits_view(NOW), NOW), ["Woche Fable 0 %"]);
    }

    #[test]
    fn details_name_source_and_fetch_time() {
        let at = chrono::DateTime::<chrono::Utc>::from_timestamp(NOW - 60, 0).unwrap().with_timezone(&Local);
        let now = chrono::DateTime::<chrono::Utc>::from_timestamp(NOW, 0).unwrap().with_timezone(&Local);
        let when = crate::format::when_text(at, now);
        assert_eq!(
            source_lines(&limits_view(NOW - 60), NOW),
            [format!("Quelle: Claude-Statuszeile, Stand {when}"), format!("Quelle: Usage-Abfrage, Stand {when}")]
        );
        // A pause without any data has no source to name.
        let paused = crate::limits::merge(None, None, NOW, Some(crate::limits::BarKind::Week));
        assert!(source_lines(&paused, NOW).is_empty());
    }

    #[test]
    fn every_api_state_has_its_own_text() {
        use ApiState::*;
        let texts: std::collections::BTreeSet<String> =
            [Off, Ok, Expired, RateLimited, FormatUnknown, Offline, NoCredentials, Failed].into_iter().map(api_state_text).collect();
        assert_eq!(texts.len(), 8);
        assert!(texts.iter().all(|t| !t.starts_with("limits.")), "{texts:?}");
        assert_eq!(api_state_text(Expired), "Max-Anmeldung abgelaufen, Claude einmal starten");
    }

    #[test]
    fn details_free_row_reports_zero_cost() {
        let free = Bucket { requests: 3, input: 100, output: 50, ..Bucket::default() };
        let (requests, tokens, cost) = free_row_texts(&free);
        assert_eq!(cost, "0,00 $");
        assert_eq!(requests, "3 Anfragen");
        assert_eq!(tokens, "100 Ein · 0 Cache · 50 Aus");
        // A priced bucket would never reach this helper with a non-zero cost, but if it did the
        // helper must still report the bucket's own cost -- it never clamps to zero on its own.
        let priced = Bucket { requests: 1, cost_nano: 1_230_000_000, ..Bucket::default() };
        assert_ne!(free_row_texts(&priced).2, "0,00 $");
    }

    /// Draws every detail, the figure cards and the banners through a few frames, so a layout panic shows
    /// up in the tests (no assertions on pixels, and egui does not panic on an id clash).
    #[test]
    fn every_detail_and_the_cockpit_pieces_draw_without_panicking() {
        use crate::report::Pause;
        let b = |n: u64| Bucket { requests: 3, cost_nano: n, input: 10, ..Bucket::default() };
        let today = Local::now().date_naive();
        let report = Report {
            today: b(5),
            month: b(50),
            last_5h: b(1),
            by_project: (0..12).map(|i| (format!("project-{i}-with-a-rather-long-name-over-28-chars"), b(i + 1))).collect(),
            by_model: vec![("claude-opus".into(), b(9))],
            today_by_project: vec![("p".into(), b(2))],
            today_by_model: vec![],
            today_by_cwd: Vec::new(),
            month_by_cwd: Vec::new(),
            by_day: vec![(today, b(5)), (today - chrono::Duration::days(1), Bucket { requests: 2, unpriced_requests: 2, ..Bucket::default() })],
            pause: Some(Pause { until: chrono::Utc::now(), limit_type: "seven_day".into() }),
            free_today: Bucket::default(),
            free_month: Bucket::default(),
            free_by_day: Vec::new(),
        };
        let balance = BalanceCard::Estimate { value: "$1.00".into(), deducted: false, details: vec!["Startwert".into()], note: Some("n".into()), share: None };
        let data = DetailData {
            report: &report,
            balance: &balance,
            balance_error: Some(&ApiError::NotAvailable),
            api_note: Some("x"),
            limits: None,
            limits_api: None,
        };
        let limits = limits_view(NOW - 3600);
        let with_limits = DetailData { limits: Some(&limits), limits_api: Some(ApiState::Expired), ..data };
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let logo = ctx.load_texture("t", egui::ColorImage::filled([4, 4], Color32::WHITE), Default::default());
        let mut view = DetailView::default();
        let mut drawer = false;
        for width in [420.0, 700.0] {
            for kind in [DetailKind::Today, DetailKind::Month, DetailKind::Balance, DetailKind::Max] {
                for tab in [DetailTab::Projects, DetailTab::Models, DetailTab::Days] {
                    view.tab = tab;
                    for openness in [0.5, 1.0] {
                        let input = egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), vec2(width, 800.0))),
                            ..Default::default()
                        };
                        let mut output = ctx.run_ui(input, |ui| {
                            crate::ui::cockpit::top_bar(ui, &logo, &mut drawer);
                            crate::ui::banners::banner_strip(
                                ui,
                                &[crate::ui::banners::BannerItem {
                                    id: "x",
                                    tone: crate::view::Tone::Amber,
                                    text: "x".into(),
                                    action: None,
                                    dismiss_key: Some("x".into()),
                                }],
                            );
                            let card = crate::view::mode_card(crate::view::ModeDisplay::Max);
                            crate::ui::cockpit::mode_card_ui(ui, card, None, true, Some((crate::launcher::Mode::Max, false)), None, None, None);
                            let figs = crate::ui::cockpit::figures(&report, &balance, true, chrono::Local::now().date_naive());
                            crate::ui::cockpit::figure_cards(ui, &figs, Some(kind));
                            animated_area(ui, egui::Id::unique("t-area"), openness, |ui| show(ui, kind, &data, &mut view));
                            animated_area(ui, egui::Id::unique("t-limits"), openness, |ui| {
                                show(ui, kind, &with_limits, &mut view)
                            });
                            crate::ui::cockpit::scan_progress(ui, 1, 3);
                            crate::ui::cockpit::api_line(ui, &crate::cards::ApiCard::NoKey);
                        });
                        output.textures_delta.clear();
                    }
                }
            }
        }
    }

    /// The vault picker row (one vault, then three) draws without panicking at a narrow and a wide
    /// window width. Also pins the "label only for one vault" behaviour: a single vault seeds
    /// `selected` on its own (nothing to click), while three vaults leave an unset `selected` alone
    /// (the combo never forces a pick).
    #[test]
    fn mode_card_renders_vault_pickers_without_panicking() {
        use crate::vaults::Vault;
        use std::path::PathBuf;

        let make_vaults = |n: usize| -> Vec<Vault> {
            (0..n)
                .map(|i| Vault {
                    id: format!("vault-{i}"),
                    path: PathBuf::from(format!(r"C:\Vaults\Vault{i}")),
                    last_opened: None,
                    is_customer: false,
                    open: false,
                })
                .collect()
        };
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let card = crate::view::mode_card(crate::view::ModeDisplay::Closed);
        for width in [360.0, 520.0] {
            for count in [1, 3] {
                let vaults = make_vaults(count);
                let mut selected = None;
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), vec2(width, 600.0))),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    crate::ui::cockpit::mode_card_ui(
                        ui,
                        card.clone(),
                        None,
                        count == 1,
                        None,
                        None,
                        Some(crate::ui::cockpit::VaultPick { list: &vaults, selected: &mut selected }),
                        None,
                    );
                });
                output.textures_delta.clear();
                if count == 1 {
                    // The selection key is the vault PATH, never the obsidian.json id.
                    assert_eq!(
                        selected,
                        Some(vaults[0].path.to_string_lossy().into_owned()),
                        "width {width}: single vault must self-select by path"
                    );
                } else {
                    assert_eq!(selected, None, "width {width}: the combo must never force a pick on its own");
                }
            }
        }
    }

    /// Same render pattern as `every_detail_and_the_cockpit_pieces_draw_without_panicking`, but with
    /// a report that carries FreeLLM data (`free_today`, `free_month`, `free_by_day`): the new
    /// "FreeLLM" row in the details and the chart's free row must draw without panicking too.
    #[test]
    fn chart_and_details_render_with_free_data() {
        let b = |n: u64| Bucket { requests: 3, cost_nano: n, input: 10, ..Bucket::default() };
        let free = |n: u64| Bucket { requests: n, input: 20, output: 5, ..Bucket::default() };
        let today = Local::now().date_naive();
        let report = Report {
            today: b(5),
            month: b(50),
            last_5h: b(1),
            by_project: vec![("p".into(), b(5))],
            by_model: vec![("m".into(), b(5))],
            today_by_project: vec![("p".into(), b(2))],
            today_by_model: vec![],
            today_by_cwd: Vec::new(),
            month_by_cwd: Vec::new(),
            by_day: vec![(today, b(5))],
            pause: None,
            free_today: free(4),
            free_month: free(40),
            free_by_day: vec![(today, free(4)), (today - chrono::Duration::days(1), free(1))],
        };
        let balance = BalanceCard::NoBaseline;
        let data = DetailData {
            report: &report,
            balance: &balance,
            balance_error: None,
            api_note: None,
            limits: None,
            limits_api: None,
        };
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let logo = ctx.load_texture("t", egui::ColorImage::filled([4, 4], Color32::WHITE), Default::default());
        let mut view = DetailView::default();
        let mut drawer = false;
        for width in [360.0, 520.0] {
            for kind in [DetailKind::Today, DetailKind::Month] {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::pos2(0.0, 0.0), vec2(width, 800.0))),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    crate::ui::cockpit::top_bar(ui, &logo, &mut drawer);
                    let figs = crate::ui::cockpit::figures(&report, &balance, true, chrono::Local::now().date_naive());
                    crate::ui::cockpit::figure_cards(ui, &figs, Some(kind));
                    animated_area(ui, egui::Id::unique("free-area"), 1.0, |ui| show(ui, kind, &data, &mut view));
                });
                output.textures_delta.clear();
            }
        }
    }
}
