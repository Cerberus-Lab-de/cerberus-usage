//! The 30-day cost bars, drawn with the egui painter (no chart library).

use eframe::egui::{self, Color32, CornerRadius, Rect, Sense, Shape, Stroke, StrokeKind, pos2, vec2};

use super::theme::palette::{AMBER, CYAN, LINE, MUTED, NEUTRAL};
use crate::format::format_date_by;
use crate::i18n::{tr, tr_args};
use crate::pricing::format_usd;
use crate::view::{DayBar, bar_fraction};

const HEIGHT: f32 = 80.0;
const GAP: f32 = 3.0;
/// Height of the dashed outline for a day with only unpriced requests, as a fraction of the plot.
const UNPRICED_FRACTION: f32 = 0.3;
/// Height of the thin FreeLLM row drawn under the cost bars, only when any day has free requests.
const FREE_ROW_HEIGHT: f32 = 10.0;
const FREE_ROW_GAP: f32 = 2.0;

/// Whether any bar has FreeLLM requests: the thin second row is drawn only then, so a report
/// without FreeLLM usage looks exactly as before.
pub fn free_row_visible(bars: &[DayBar]) -> bool {
    bars.iter().any(|b| b.free_requests > 0)
}

/// Hover text of one bar: the date and the estimated cost, or the reason there is no cost, plus the
/// FreeLLM request count when there is one (on its own scale, never mixed into the cost figure).
pub fn bar_tooltip(bar: &DayBar) -> String {
    let date = format_date_by(bar.date, "format.date", "%Y-%m-%d");
    let mut text = if bar.unpriced_only {
        tr_args("chart.unpriced_day", &[("date", &date)])
    } else {
        format!("{date} · {}", format_usd(bar.cost_nano))
    };
    if bar.free_requests > 0 {
        text.push_str(" · ");
        text.push_str(&tr_args("chart.free_requests", &[("count", &bar.free_requests.to_string())]));
    }
    text
}

/// One column per day, oldest left. Today is amber, a day with only unpriced requests a dashed outline.
/// A thin NEUTRAL row under the cost bars shows FreeLLM requests, scaled on its own axis
/// (`free_requests` against the day with the most free requests, never against cost), and only
/// appears at all when at least one day has a free request (`free_row_visible`).
pub fn day_chart(ui: &mut egui::Ui, bars: &[DayBar]) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, HEIGHT), Sense::hover());
    let count = bars.len().max(1) as f32;
    let bar_w = ((width - GAP * (count - 1.0)) / count).max(1.0);
    let max = bars.iter().map(|b| b.cost_nano).max().unwrap_or(0);
    let free_visible = free_row_visible(bars);
    let max_free = bars.iter().map(|b| b.free_requests).max().unwrap_or(0);
    let painter = ui.painter_at(rect);
    painter.line_segment([rect.left_bottom(), rect.right_bottom()], Stroke::new(1.0, LINE));
    // The cost bars' baseline moves up to make room for the free row; with no free data this is
    // exactly the previous geometry.
    let free_reserved = if free_visible { FREE_ROW_HEIGHT + FREE_ROW_GAP } else { 0.0 };
    let baseline = rect.bottom() - 1.0 - free_reserved;
    let plot = HEIGHT - 2.0 - free_reserved;
    let top_round = CornerRadius { nw: 3, ne: 3, sw: 0, se: 0 };
    let base = egui::Id::unique("day-chart");

    for (i, bar) in bars.iter().enumerate() {
        let x = rect.left() + i as f32 * (bar_w + GAP);
        let column = Rect::from_min_size(pos2(x, rect.top()), vec2(bar_w, HEIGHT));
        let response = ui.interact(column, base.with(i), Sense::hover());
        let tint = if bar.is_today { AMBER } else { CYAN };
        let color = if response.hovered() { tint } else { tint.gamma_multiply(0.8) };
        if bar.unpriced_only {
            let h = plot * UNPRICED_FRACTION;
            let outline = Rect::from_min_max(pos2(x, baseline - h), pos2(x + bar_w, baseline));
            let corners = [outline.left_top(), outline.right_top(), outline.right_bottom(), outline.left_bottom(), outline.left_top()];
            painter.extend(Shape::dashed_line(&corners, Stroke::new(1.0, if bar.is_today { AMBER } else { MUTED }), 3.0, 2.0));
        } else if bar.cost_nano > 0 {
            let h = (plot * bar_fraction(bar.cost_nano, max)).max(2.0);
            let r = Rect::from_min_max(pos2(x, baseline - h), pos2(x + bar_w, baseline));
            painter.rect_filled(r, top_round, color);
        } else {
            let r = Rect::from_min_max(pos2(x, baseline - 2.0), pos2(x + bar_w, baseline));
            painter.rect_filled(r, 0, LINE);
        }
        if free_visible {
            let fh = (FREE_ROW_HEIGHT * bar_fraction(bar.free_requests, max_free)).max(if bar.free_requests > 0 { 1.0 } else { 0.0 });
            let r = Rect::from_min_max(pos2(x, rect.bottom() - 1.0 - fh), pos2(x + bar_w, rect.bottom() - 1.0));
            painter.rect_filled(r, 0, NEUTRAL);
        }
        response.on_hover_text(bar_tooltip(bar));
    }

    ui.horizontal(|ui| {
        if let Some(first) = bars.first() {
            let short = format_date_by(first.date, "format.date_short", "%m-%d");
            ui.label(egui::RichText::new(short).small().color(MUTED));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(egui::RichText::new(tr("chart.today")).small().color(MUTED));
        });
    });
}

/// How one day of a mini history is painted.
#[derive(Debug, Clone, Copy, PartialEq)]
struct SparkBar {
    height: f32,
    color: Color32,
    outline: bool,
}

fn spark_bar(bar: &DayBar, max_nano: u64, height: f32) -> SparkBar {
    // Requests without a price: a hollow bar like the dashed one in the detail chart.
    if bar.unpriced_only {
        return SparkBar { height: height * UNPRICED_FRACTION, color: MUTED, outline: true };
    }
    let (height, color) = if bar.cost_nano == 0 {
        (2.0, LINE)
    } else {
        ((height * bar_fraction(bar.cost_nano, max_nano)).max(3.0), if bar.is_today { AMBER } else { CYAN })
    };
    SparkBar { height, color, outline: false }
}

/// Cost bars without axis or tooltips for a tile: today amber, a day without cost a short stub,
/// a day with only unpriced requests a hollow bar.
pub fn sparkline(ui: &mut egui::Ui, bars: &[DayBar], height: f32) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let count = bars.len().max(1) as f32;
    let gap = 1.0;
    let bar_w = ((width - gap * (count - 1.0)) / count).clamp(1.0, 8.0);
    let max = bars.iter().map(|b| b.cost_nano).max().unwrap_or(0);
    for (i, bar) in bars.iter().enumerate() {
        let x = rect.left() + i as f32 * (bar_w + gap);
        let spark = spark_bar(bar, max, height);
        let r = Rect::from_min_max(pos2(x, rect.bottom() - spark.height), pos2(x + bar_w, rect.bottom()));
        if spark.outline {
            ui.painter().rect_stroke(r, 1, Stroke::new(1.0, spark.color), StrokeKind::Inside);
        } else {
            ui.painter().rect_filled(r, 1, spark.color);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn bar(cost_nano: u64, unpriced_only: bool) -> DayBar {
        DayBar { date: NaiveDate::from_ymd_opt(2026, 11, 5).unwrap(), cost_nano, unpriced_only, is_today: false, free_requests: 0 }
    }

    #[test]
    fn an_unpriced_day_does_not_look_like_an_idle_day() {
        let idle = spark_bar(&bar(0, false), 100, 26.0);
        let unpriced = spark_bar(&bar(0, true), 100, 26.0);
        assert!(!idle.outline);
        assert!(unpriced.outline && unpriced.height > idle.height && unpriced.color == MUTED);
    }

    #[test]
    fn tooltip_has_date_and_cost() {
        assert_eq!(bar_tooltip(&bar(25_970_000_000, false)), "05.11.2026 · $25.97");
        assert_eq!(bar_tooltip(&bar(0, false)), "05.11.2026 · $0.00");
    }

    #[test]
    fn tooltip_of_an_unpriced_day_has_no_dollar_zero() {
        let t = bar_tooltip(&bar(0, true));
        assert_eq!(t, "05.11.2026 · nicht bewertet");
        assert!(!t.contains('$'));
    }

    #[test]
    fn free_row_hidden_without_free_requests() {
        let bars = [bar(10, false), bar(20, false)];
        assert!(!free_row_visible(&bars));
    }

    #[test]
    fn free_row_visible_with_any() {
        let mut bars = [bar(10, false), bar(20, false)];
        bars[1].free_requests = 3;
        assert!(free_row_visible(&bars));
    }

    /// The free row's scale never depends on `cost_nano`: a day with `free_requests == max_free`
    /// has fraction 1.0 regardless of whether its cost is tiny or huge.
    #[test]
    fn free_bar_scale_is_independent_of_cost() {
        let mut cheap = bar(1, false);
        cheap.free_requests = 10;
        let mut expensive = bar(500_000_000_000, false);
        expensive.free_requests = 10;
        let max_free = 10;
        assert_eq!(bar_fraction(cheap.free_requests, max_free), 1.0);
        assert_eq!(bar_fraction(expensive.free_requests, max_free), 1.0);
        assert_eq!(bar_fraction(cheap.free_requests, max_free), bar_fraction(expensive.free_requests, max_free));
    }

    #[test]
    fn bar_tooltip_mentions_free_requests_only_when_present() {
        let mut b = bar(25_970_000_000, false);
        let without = bar_tooltip(&b);
        assert_eq!(without, "05.11.2026 · $25.97");
        b.free_requests = 4;
        let with = bar_tooltip(&b);
        assert_eq!(with, "05.11.2026 · $25.97 · 4 gratis");
        assert_ne!(with, without);
    }
}
