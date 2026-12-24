//! The Max limit bars: what each bar says (`card_bars`) and how it is painted (`limit_bar`).

use eframe::egui::{self, CornerRadius, FontFamily, FontId, Rect, RichText, Sense, Stroke, StrokeKind, vec2};

use super::theme::{BOLD, palette::{AMBER, CYAN, LINE, MUTED, PANEL2, TEXT}};
use crate::format::{limit_percent, local_time as local, reset_text, time_left, when_text};
use crate::i18n::{tr, tr_args};
use crate::limits::{BarKind, BarTone, LimitsView};
use crate::report::Pause;

/// One bar, ready to draw. Integers only, so it can be compared in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CardBar {
    pub label: String,
    /// `None`: no usable number, the bar is greyed.
    pub percent: Option<u8>,
    pub text: String,
    /// The clock time behind a "time left" text, shown on hover; empty otherwise.
    pub hover: String,
    pub tone: BarTone,
    pub dim: bool,
}

/// The bar a pause belongs to, from the log's limit type.
pub(super) fn pause_bar(limit_type: &str) -> Option<BarKind> {
    match limit_type {
        "five_hour" => Some(BarKind::Session),
        "seven_day" => Some(BarKind::Week),
        _ => None,
    }
}

/// The time left until the reset; nothing without a reset time.
fn until_text(resets_at: Option<i64>, now: i64) -> String {
    resets_at.filter(|at| local(*at).is_some()).map(|at| time_left(at - now)).unwrap_or_default()
}

/// `bis Do 01:16`, for the hover text.
fn clock_text(resets_at: Option<i64>, now: i64) -> String {
    match (resets_at.and_then(local), local(now)) {
        (Some(at), Some(now)) => reset_text(at, now),
        _ => String::new(),
    }
}

/// Whether there is a session or week window to draw a bar for.
pub(super) fn has_bars(view: &LimitsView) -> bool {
    view.session.is_some() || view.week.is_some()
}

/// A bar text that is about both bars: the card says it once, below them.
pub(super) fn is_card_note(text: &str) -> bool {
    text == tr("limits.no_data") || text == tr("limits.only_scoped")
}

fn card_bar(kind: BarKind, view: Option<&LimitsView>, pause: Option<&Pause>, now: i64) -> CardBar {
    let label = tr(match kind {
        BarKind::Session => "limits.session",
        BarKind::Week => "limits.week",
    });
    let data = view.and_then(|v| match kind {
        BarKind::Session => v.session,
        BarKind::Week => v.week,
    });
    let pause = pause.filter(|p| pause_bar(&p.limit_type) == Some(kind));
    let Some(data) = data else {
        // Without limit data a pause from the log is still worth a full bar.
        return match pause {
            Some(p) => CardBar {
                label,
                percent: Some(100),
                text: until_text(Some(p.until.timestamp()), now),
                hover: clock_text(Some(p.until.timestamp()), now),
                tone: BarTone::Amber,
                dim: false,
            },
            None => {
                let only_scoped = view.is_some_and(|v| !has_bars(v) && !v.scoped.is_empty());
                let key = if only_scoped { "limits.only_scoped" } else { "limits.no_data" };
                CardBar { label, percent: None, text: tr(key), hover: String::new(), tone: BarTone::Cyan, dim: true }
            }
        };
    };
    // A pause wins over a passed reset: the merge keeps both flags on an old snapshot.
    let new_window = data.reset_passed && !data.paused;
    let percent = limit_percent(&data);
    let mut hover = String::new();
    let text = if new_window {
        tr("limits.new_window")
    } else if data.stale && !data.paused {
        let seen = local(data.updated_at).zip(local(now));
        let time = seen.map(|(at, today)| when_text(at, today)).unwrap_or_default();
        tr_args("limits.stale_at", &[("time", &time)])
    } else {
        // The log knows when a pause ends; the snapshot's window may be an older one.
        let paused_until = pause.filter(|_| data.paused).map(|p| p.until.timestamp());
        hover = clock_text(paused_until.or(data.resets_at), now);
        until_text(paused_until.or(data.resets_at), now)
    };
    CardBar { label, percent, text, hover, tone: data.tone, dim: data.stale && !data.paused }
}

/// Session and week bar, in that order.
pub fn card_bars(view: Option<&LimitsView>, pause: Option<&Pause>, now: i64) -> [CardBar; 2] {
    let mut bars = [card_bar(BarKind::Session, view, pause, now), card_bar(BarKind::Week, view, pause, now)];
    // Next to a filled bar an empty one would read as 0 %, so it says why it is empty.
    if bars.iter().any(|b| b.percent.is_some()) {
        let no_data = tr("limits.no_data");
        for bar in bars.iter_mut().filter(|b| b.percent.is_none() && b.text == no_data) {
            bar.text = tr("limits.no_value");
        }
    }
    bars
}

fn fill_color(tone: BarTone) -> egui::Color32 {
    match tone {
        BarTone::Cyan => CYAN,
        BarTone::Amber | BarTone::AmberStrong => AMBER,
    }
}

/// Font of the percent figure: bold from 90 % (`AmberStrong`).
fn percent_font(tone: BarTone) -> FontId {
    let family = match tone {
        BarTone::AmberStrong => FontFamily::Name(BOLD.into()),
        BarTone::Cyan | BarTone::Amber => FontFamily::Proportional,
    };
    FontId::new(13.0, family)
}

/// Label left, percent and text right, the bar below. Two bars without any data show no text of
/// their own: the card says it once.
pub fn limit_bar(ui: &mut egui::Ui, bar: &CardBar) {
    paint_bar(ui, bar, percent_font(bar.tone), 8.0);
}


fn paint_bar(ui: &mut egui::Ui, bar: &CardBar, font: FontId, height: f32) {
    // A row is as high as its largest text from the start. Otherwise the label is centred in a
    // small row and a big figure placed after it hangs below.
    let figure = ui.fonts_mut(|f| f.row_height(&font));
    let row = vec2(ui.available_width(), figure.max(ui.spacing().interact_size.y));
    ui.allocate_ui_with_layout(row, egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.set_min_height(row.y);
        ui.label(RichText::new(&bar.label).color(TEXT));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if !is_card_note(&bar.text) {
                ui.label(RichText::new(&bar.text).small().color(MUTED));
            }
            if let Some(percent) = bar.percent {
                let color = if bar.dim { MUTED } else { fill_color(bar.tone) };
                ui.label(RichText::new(format!("{percent} %")).font(font).color(color));
            }
        });
    });
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
    let radius = CornerRadius::same(4);
    ui.painter().rect_filled(rect, radius, PANEL2);
    ui.painter().rect_stroke(rect, radius, Stroke::new(1.0, LINE), StrokeKind::Inside);
    if let Some(percent) = bar.percent.filter(|p| *p > 0) {
        let width = (rect.width() * f32::from(percent) / 100.0).max(8.0);
        let color = if bar.dim { fill_color(bar.tone).gamma_multiply(0.5) } else { fill_color(bar.tone) };
        ui.painter().rect_filled(Rect::from_min_size(rect.min, vec2(width, rect.height())), radius, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limits::{BarView, LimitSource};
    use chrono::{DateTime, Utc};

    const NOW: i64 = 1_800_000_000;

    fn bar(kind: BarKind, percent: f32) -> BarView {
        BarView {
            kind,
            percent,
            resets_at: Some(NOW + 3600),
            tone: BarTone::Cyan,
            stale: false,
            reset_passed: false,
            updated_at: NOW,
            source: LimitSource::Statusline,
            paused: false,
        }
    }

    fn view(session: BarView) -> LimitsView {
        LimitsView { session: Some(session), week: None, scoped: Vec::new(), week_banner_key: None }
    }

    fn pause(limit_type: &str) -> Pause {
        Pause { until: DateTime::<Utc>::from_timestamp(NOW + 3600, 0).unwrap(), limit_type: limit_type.into() }
    }

    #[test]
    fn no_view_gives_two_greyed_bars() {
        for b in card_bars(None, None, NOW) {
            assert_eq!(b.percent, None);
            assert!(b.dim);
            assert_eq!(b.text, tr("limits.no_data"));
        }
    }

    #[test]
    fn only_model_windows_are_not_called_no_data() {
        let scoped = vec![crate::limits::ScopedWindow {
            model: "Fable".into(),
            window: crate::limits::LimitWindow {
                percent: 5.0,
                resets_at: NOW + 3600,
                severity: crate::limits::LimitSeverity::Normal,
                updated_at: NOW,
            },
        }];
        let view = LimitsView { session: None, week: None, scoped, week_banner_key: None };
        assert!(!has_bars(&view));
        for b in card_bars(Some(&view), None, NOW) {
            assert_eq!(b.text, tr("limits.only_scoped"));
            assert!(is_card_note(&b.text));
        }
    }

    /// The vertical centre of each painted text of one bar row.
    fn row_centres(draw: fn(&mut egui::Ui, &CardBar)) -> Vec<f32> {
        let ctx = egui::Context::default();
        super::super::theme::apply(&ctx);
        let bar = CardBar {
            label: "Sitzung".into(),
            percent: Some(40),
            text: "noch 2 h 14 min".into(),
            hover: String::new(),
            tone: BarTone::Cyan,
            dim: false,
        };
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| draw(ui, &bar));
        out.textures_delta.clear();
        out.shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some(t.pos.y + t.galley.rect.center().y),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn label_figure_and_note_share_one_centre_line() {
        for draw in [limit_bar as fn(&mut egui::Ui, &CardBar)] {
            let centres = row_centres(draw);
            assert_eq!(centres.len(), 3);
            for c in &centres {
                assert!((c - centres[0]).abs() <= 1.0, "{centres:?}");
            }
        }
    }

    #[test]
    fn percent_is_rounded_and_clamped() {
        for (input, want) in [(22.6, Some(23)), (140.0, Some(100)), (-3.0, Some(0)), (f32::NAN, None)] {
            let [s, _] = card_bars(Some(&view(bar(BarKind::Session, input))), None, NOW);
            assert_eq!(s.percent, want, "{input}");
        }
    }

    #[test]
    fn stale_bar_is_dim_and_names_the_time() {
        let mut b = bar(BarKind::Session, 40.0);
        b.stale = true;
        let [s, _] = card_bars(Some(&view(b)), None, NOW);
        assert!(s.dim);
        assert!(s.text.starts_with("Stand "), "{}", s.text);
    }

    #[test]
    fn stale_bar_from_another_day_names_the_day() {
        let mut b = bar(BarKind::Session, 40.0);
        b.stale = true;
        b.updated_at = NOW - 2 * 86_400;
        let [s, _] = card_bars(Some(&view(b)), None, NOW);
        let when = crate::format::when_text(local(b.updated_at).unwrap(), local(NOW).unwrap());
        assert_eq!(s.text, tr_args("limits.stale_at", &[("time", &when)]));
    }

    #[test]
    fn passed_reset_says_new_window() {
        let mut b = bar(BarKind::Session, 40.0);
        b.reset_passed = true;
        let [s, _] = card_bars(Some(&view(b)), None, NOW);
        assert_eq!((s.percent, s.text), (None, tr("limits.new_window")));
    }

    #[test]
    fn pause_wins_over_passed_reset() {
        let mut b = bar(BarKind::Session, 100.0);
        b.reset_passed = true;
        b.paused = true;
        b.tone = BarTone::Amber;
        let [s, _] = card_bars(Some(&view(b)), None, NOW);
        assert_eq!(s.percent, Some(100));
        assert_ne!(s.text, tr("limits.new_window"));
    }

    #[test]
    fn a_paused_bar_names_the_end_of_the_pause() {
        let mut b = bar(BarKind::Session, 100.0);
        b.paused = true;
        // No snapshot window at all, and one that is older than the pause.
        for resets_at in [None, Some(NOW - 3600)] {
            b.resets_at = resets_at;
            let [s, _] = card_bars(Some(&view(b)), Some(&pause("five_hour")), NOW);
            assert_eq!(s.text, until_text(Some(NOW + 3600), NOW), "{resets_at:?}");
        }
    }

    #[test]
    fn a_lone_empty_bar_says_it_has_no_data() {
        let [s, w] = card_bars(None, Some(&pause("five_hour")), NOW);
        assert_eq!(s.percent, Some(100));
        assert_eq!(w.text, tr("limits.no_value"));
        let [_, w] = card_bars(Some(&view(bar(BarKind::Session, 40.0))), None, NOW);
        assert_eq!(w.text, tr("limits.no_value"));
    }

    #[test]
    fn ninety_percent_uses_another_font_than_seventy() {
        assert_ne!(percent_font(BarTone::Amber).family, percent_font(BarTone::AmberStrong).family);
        assert_eq!(percent_font(BarTone::Cyan), percent_font(BarTone::Amber));
    }

    #[test]
    fn pause_without_data_fills_the_paused_bar() {
        let filled = |t: &str| card_bars(None, Some(&pause(t)), NOW).map(|b| (b.percent, b.tone));
        assert_eq!(filled("seven_day")[1], (Some(100), BarTone::Amber));
        assert_eq!(filled("seven_day")[0].0, None);
        assert_eq!(filled("five_hour")[0], (Some(100), BarTone::Amber));
        assert_eq!(filled("five_hour")[1].0, None);
        assert!(filled("other").iter().all(|b| b.0.is_none()));
    }
}
