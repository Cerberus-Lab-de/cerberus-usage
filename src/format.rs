//! Pure label and number formatting for the UI, kept out of the egui code so it is testable.
//! All texts come from the language files (`crate::i18n`).

use std::fmt::Write as _;

use chrono::{DateTime, Datelike, Local, NaiveDate, TimeZone, Utc, Weekday};

use crate::i18n::{thousands_separator, tr, tr_args, tr_n};
use crate::launcher::{LaunchOutcome, Mode};
use crate::limits::{BarView, LimitsView};

/// Text shown next to every cost figure.
pub fn cost_note() -> String {
    tr("format.cost_note")
}

/// `1234567` -> `1.234.567` (German) or `1,234,567` (English): the separator comes from the language.
pub fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let separator = thousands_separator();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3 * separator.len());
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push_str(&separator);
        }
        out.push(c);
    }
    out
}

/// An amount of nano-USD the way the language writes money: `0,65 $` or `$0.65`.
pub fn money(nano: u64) -> String {
    let plain = crate::pricing::format_usd(nano);
    let (whole, cents) = plain.trim_start_matches('$').split_once('.').unwrap_or(("0", "00"));
    let whole = format_count(whole.parse().unwrap_or(0));
    tr_args("format.money", &[("whole", &whole), ("cents", cents)])
}

/// The time until a reset, in the two largest units: `noch 2 h 14 min`.
pub fn time_left(secs: i64) -> String {
    let minutes = (secs.max(0) + 59) / 60;
    let minutes = minutes.max(1);
    let (days, hours, rest) = (minutes / 1440, minutes % 1440 / 60, minutes % 60);
    let n = |v: i64| v.to_string();
    if days > 0 {
        tr_args("limits.left.days", &[("d", &n(days)), ("h", &n(hours))])
    } else if hours > 0 {
        tr_args("limits.left.hours", &[("h", &n(hours)), ("m", &n(rest))])
    } else {
        tr_args("limits.left.minutes", &[("m", &n(rest))])
    }
}

/// Formats `t` with the pattern stored under `key`. A pattern from a language file can be invalid
/// (chrono then fails while formatting) or missing, so `fallback` is used instead of panicking.
pub fn format_time_by<Tz: TimeZone>(t: &DateTime<Tz>, key: &str, fallback: &str) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let pattern = tr(key);
    let mut out = String::new();
    if pattern != key && !pattern.is_empty() && write!(out, "{}", t.format(&pattern)).is_ok() {
        return out;
    }
    out.clear();
    // The fallback is a fixed, valid pattern.
    let _ = write!(out, "{}", t.format(fallback));
    out
}

/// Like [`format_time_by`] for a plain date.
pub fn format_date_by(d: NaiveDate, key: &str, fallback: &str) -> String {
    let pattern = tr(key);
    let mut out = String::new();
    if pattern != key && !pattern.is_empty() && write!(out, "{}", d.format(&pattern)).is_ok() {
        return out;
    }
    out.clear();
    // The fallback is a fixed, valid pattern.
    let _ = write!(out, "{}", d.format(fallback));
    out
}

/// `352 requests` with the thousands separator and the singular where it applies.
pub fn requests_text(n: u64) -> String {
    tr_n("format.requests", n, &[("count", &format_count(n))])
}

fn limit_type_label(limit_type: &str) -> String {
    match limit_type {
        "five_hour" => tr("format.limit.five_hour"),
        "seven_day" => tr("format.limit.seven_day"),
        other => other.to_string(),
    }
}

fn weekday_label(d: Weekday) -> String {
    let key = ["mon", "tue", "wed", "thu", "fri", "sat", "sun"][d.num_days_from_monday() as usize];
    tr(&format!("format.weekday.{key}"))
}

/// `Max pausiert bis 17:42 (5-Stunden-Limit)`; with the date when the reset is not on the day
/// of `now`: `Max pausiert bis Do, 12.11. 14:30 (Wochenlimit)`. Both times in the same zone (local).
pub fn pause_text<Tz: TimeZone>(until: DateTime<Tz>, now: DateTime<Tz>, limit_type: &str) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let limit = limit_type_label(limit_type);
    let time = format_time_by(&until, "format.time_short", "%H:%M");
    if until.date_naive() == now.date_naive() {
        return tr_args("format.pause.today", &[("time", &time), ("limit", &limit)]);
    }
    let weekday = weekday_label(until.weekday());
    let date = format_time_by(&until, "format.date_short", "%m-%d");
    tr_args(
        "format.pause.later",
        &[("weekday", &weekday), ("date", &date), ("time", &time), ("limit", &limit)],
    )
}

/// `12:10` on the day of `now`, `Mo 17:00` otherwise.
pub fn when_text<Tz: TimeZone>(at: DateTime<Tz>, now: DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    let time = format_time_by(&at, "format.time_short", "%H:%M");
    if at.date_naive() == now.date_naive() {
        return time;
    }
    format!("{} {time}", weekday_label(at.weekday()))
}

/// When a limit window resets: `bis 12:10` on the day of `now`, `bis Mo 17:00` otherwise.
pub fn reset_text<Tz: TimeZone>(resets_at: DateTime<Tz>, now: DateTime<Tz>) -> String
where
    Tz::Offset: std::fmt::Display,
{
    tr_args("limits.reset_until", &[("time", &when_text(resets_at, now))])
}

/// Unix seconds as local time.
pub fn local_time(secs: i64) -> Option<DateTime<Local>> {
    DateTime::<Utc>::from_timestamp(secs, 0).map(|t| t.with_timezone(&Local))
}

/// The number a limit bar shows. `None` after a passed reset (the new window has no data yet; a
/// pause wins over that) and for a value that is no number.
pub fn limit_percent(bar: &BarView) -> Option<u8> {
    let new_window = bar.reset_passed && !bar.paused;
    (!new_window && bar.percent.is_finite()).then(|| bar.percent.clamp(0.0, 100.0).round() as u8)
}

/// The tray tooltip's limit part: `Sitzung 23 % · Woche 80 %`, with the time of the oldest stale
/// value (and its weekday when that is not today). `None` without any number.
pub fn limits_tooltip(view: &LimitsView, now: i64) -> Option<String> {
    let session = view.session.filter(|b| limit_percent(b).is_some());
    let week = view.week.filter(|b| limit_percent(b).is_some());
    let number = |bar: &BarView| limit_percent(bar).unwrap_or_default().to_string();
    let single = |key: &str, bar: &BarView| format!("{} {} %", tr(key), number(bar));
    let mut text = match (&session, &week) {
        (Some(s), Some(w)) => tr_args("limits.tooltip", &[("s", &number(s)), ("w", &number(w))]),
        (Some(s), None) => single("limits.session", s),
        (None, Some(w)) => single("limits.week", w),
        (None, None) => return None,
    };
    let stale_since = [session, week]
        .into_iter()
        .flatten()
        .filter(|b| b.stale && !b.paused)
        .map(|b| b.updated_at.min(now))
        .min();
    if let Some((at, today)) = stale_since.and_then(local_time).zip(local_time(now)) {
        let time = when_text(at, today);
        let _ = write!(text, " · {}", tr_args("limits.stale_at", &[("time", &time)]));
    }
    Some(text)
}

/// Warning for routing variables that were left untouched. Takes names only, never values.
pub fn routing_warning(names: &[&str]) -> Option<String> {
    if names.is_empty() {
        return None;
    }
    Some(tr_n("format.routing_warning", names.len() as u64, &[("names", &names.join(", "))]))
}

/// `None` when every request had a price.
pub fn unpriced_text(unpriced_requests: u64) -> Option<String> {
    if unpriced_requests == 0 {
        return None;
    }
    Some(tr_n("format.unpriced", unpriced_requests, &[("count", &format_count(unpriced_requests))]))
}

pub fn progress_text(scanned: usize, total: usize) -> String {
    tr_args("format.progress", &[("scanned", &scanned.to_string()), ("total", &total.to_string())])
}

pub fn mode_label(mode: Mode) -> String {
    match mode {
        Mode::Max => tr("format.mode.max"),
        Mode::ApiKey => tr("format.mode.api_key"),
        Mode::FreeLlm => tr("format.mode.freellm"),
    }
}

/// Message after a finished launch attempt. `None` for `NeedsConfirmation` (handled by a dialog).
/// A spawn io error also arrives as `ObsidianNotFound`, hence the wording.
pub fn outcome_message(mode: Mode, outcome: LaunchOutcome) -> Option<String> {
    match outcome {
        LaunchOutcome::Started => Some(tr_args("format.outcome.started", &[("mode", &mode_label(mode))])),
        LaunchOutcome::NeedsConfirmation => None,
        LaunchOutcome::CloseTimedOut => Some(tr("format.outcome.close_timed_out")),
        LaunchOutcome::ProcessCheckFailed => Some(tr("format.outcome.process_check_failed")),
        // `MissingKey` is shared between `ApiKey` and `FreeLlm` (see `launcher::launch`'s doc
        // comment): the text must say which key is missing.
        LaunchOutcome::MissingKey => {
            let key = if mode == Mode::FreeLlm { "format.outcome.missing_freellm_key" } else { "format.outcome.missing_key" };
            Some(tr_args(key, &[("settings", &tr("ui.settings"))]))
        }
        LaunchOutcome::ObsidianNotFound => Some(tr("format.outcome.not_found")),
        LaunchOutcome::ObsidianUnavailable(e) => Some(e.to_string()),
        LaunchOutcome::FreeLlmNotRunning => Some(tr("format.outcome.freellm_not_running")),
        LaunchOutcome::FreeLlmUrlInvalid => Some(tr("format.outcome.freellm_url_invalid")),
        LaunchOutcome::VaultBlocked => Some(tr("format.outcome.vault_blocked")),
        // Handled by a dialog (`draw_confirm`), never a toast (as is `NeedsConfirmation` above).
        LaunchOutcome::NeedsCustomerConfirmation | LaunchOutcome::FreeLlmNotInstalled => None,
        LaunchOutcome::Closed => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_stale_time_from_another_day_names_the_day() {
        use chrono::{DateTime, Utc};
        let local = |secs| DateTime::<Utc>::from_timestamp(secs, 0).unwrap().with_timezone(&chrono::Local);
        let (now, then) = (1_800_000_000, 1_800_000_000 - 2 * 86_400);
        let mut week = bar(BarKind::Week, 40.0);
        week.stale = true;
        week.updated_at = then;
        let view = LimitsView { session: None, week: Some(week), scoped: Vec::new(), week_banner_key: None };
        let when = when_text(local(then), local(now));
        assert_ne!(when, format_time_by(&local(then), "format.time_short", "%H:%M"));
        let text = limits_tooltip(&view, now).unwrap();
        assert!(text.ends_with(&tr_args("limits.stale_at", &[("time", &when)])), "{text}");
    }

    #[test]
    fn reset_text_same_day_and_other_day() {
        use chrono::{FixedOffset, TimeZone as _};
        let zone = FixedOffset::east_opt(3600).unwrap();
        let at = |d, h, m| zone.with_ymd_and_hms(2026, 11, d, h, m, 0).unwrap();
        // 2026-11-09 is a Monday.
        assert_eq!(reset_text(at(9, 12, 10), at(9, 8, 0)), "bis 12:10");
        assert_eq!(reset_text(at(9, 17, 0), at(8, 8, 0)), "bis Mo 17:00");
    }

    use super::*;
    use crate::limits::{BarKind, BarTone, BarView, LimitSource, LimitsView};
    use chrono::{FixedOffset, Local, TimeZone, Utc};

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

    fn view(session: Option<BarView>, week: Option<BarView>) -> LimitsView {
        LimitsView { session, week, scoped: Vec::new(), week_banner_key: None }
    }

    #[test]
    fn limits_tooltip_with_both_values() {
        let v = view(Some(bar(BarKind::Session, 23.0)), Some(bar(BarKind::Week, 80.0)));
        assert_eq!(limits_tooltip(&v, NOW).as_deref(), Some("Sitzung 23 % · Woche 80 %"));
    }

    #[test]
    fn limits_tooltip_without_data_is_none() {
        assert_eq!(limits_tooltip(&view(None, None), NOW), None);
        let mut passed = bar(BarKind::Session, 0.0);
        passed.reset_passed = true;
        assert_eq!(limits_tooltip(&view(Some(passed), None), NOW), None, "a new window has no number yet");
    }

    #[test]
    fn limits_tooltip_stale_adds_stand_time() {
        let mut week = bar(BarKind::Week, 80.0);
        week.stale = true;
        week.updated_at = NOW - 3600;
        let v = view(Some(bar(BarKind::Session, 23.0)), Some(week));
        // An hour ago can be yesterday in the local zone, then the weekday is named too.
        let local = |secs| chrono::DateTime::<Utc>::from_timestamp(secs, 0).unwrap().with_timezone(&Local);
        let when = when_text(local(NOW - 3600), local(NOW));
        assert_eq!(limits_tooltip(&v, NOW), Some(format!("Sitzung 23 % · Woche 80 % · Stand {when}")));
    }

    #[test]
    fn limits_tooltip_with_one_bar_only() {
        assert_eq!(limits_tooltip(&view(Some(bar(BarKind::Session, 23.0)), None), NOW).as_deref(), Some("Sitzung 23 %"));
        assert_eq!(limits_tooltip(&view(None, Some(bar(BarKind::Week, 80.0))), NOW).as_deref(), Some("Woche 80 %"));
    }

    #[test]
    fn counts_get_german_thousand_separators() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1.000");
        assert_eq!(format_count(1_234_567), "1.234.567");
    }

    #[test]
    fn pause_text_uses_local_time_and_type() {
        // Same day: time only. Local zone as the app uses it; "now" is the same day.
        let utc = Utc.with_ymd_and_hms(2026, 11, 4, 16, 42, 0).unwrap();
        let local = utc.with_timezone(&Local);
        let expected = format!("Max pausiert bis {} (5-Stunden-Limit)", local.format("%H:%M"));
        assert_eq!(pause_text(local, local, "five_hour"), expected);
        assert!(pause_text(local, local, "unbekannt").ends_with("(unbekannt)"));
    }

    #[test]
    fn pause_text_names_the_date_when_the_reset_is_not_today() {
        let tz = FixedOffset::east_opt(3600).unwrap();
        let at = |d: u32, h: u32, m: u32| tz.with_ymd_and_hms(2026, 11, d, h, m, 0).unwrap();
        // 2026-11-12 is a Thursday.
        assert_eq!(
            pause_text(at(12, 14, 30), at(8, 9, 0), "seven_day"),
            "Max pausiert bis Do, 12.11. 14:30 (Wochenlimit)"
        );
        // Same day: no date.
        assert_eq!(pause_text(at(8, 17, 5), at(8, 9, 0), "five_hour"), "Max pausiert bis 17:05 (5-Stunden-Limit)");
        // Across midnight: 23:50 now, reset 01:10 the next day (Mo 9.11.2026 is a Monday).
        assert_eq!(
            pause_text(at(9, 1, 10), at(8, 23, 50), "five_hour"),
            "Max pausiert bis Mo, 09.11. 01:10 (5-Stunden-Limit)"
        );
        // All weekday abbreviations are German and need no locale.
        let days: Vec<String> = (9..=15)
            .map(|d| pause_text(at(d, 8, 0), at(1, 8, 0), "x")[17..19].to_string())
            .collect();
        assert_eq!(days, ["Mo", "Di", "Mi", "Do", "Fr", "Sa", "So"]);
    }

    #[test]
    fn routing_warning_names_variables_but_never_values() {
        assert!(routing_warning(&[]).is_none());
        let text = routing_warning(&["ANTHROPIC_BASE_URL", "CLAUDE_CODE_USE_VERTEX"]).unwrap();
        assert!(text.contains("ANTHROPIC_BASE_URL") && text.contains("CLAUDE_CODE_USE_VERTEX"), "{text}");
        // The caller only ever passes names; a value read through the injected env cannot reach the text.
        let env = |n: &str| (n == "ANTHROPIC_BASE_URL").then(|| "https://secret-gateway.example/KEY123".to_string());
        let names = crate::launcher::routing_env_names(&env);
        let text = routing_warning(&names).unwrap();
        assert!(!text.contains("secret-gateway") && !text.contains("KEY123"), "{text}");
    }

    #[test]
    fn unpriced_text_only_when_needed() {
        assert_eq!(unpriced_text(0), None);
        assert_eq!(unpriced_text(1).unwrap(), "1 Anfrage nicht bewertet");
        assert_eq!(unpriced_text(1234).unwrap(), "1.234 Anfragen nicht bewertet");
    }

    #[test]
    fn request_counts_agree_with_the_number() {
        use crate::i18n::with_language;
        assert_eq!(requests_text(1), "1 Anfrage");
        assert_eq!(requests_text(1234), "1.234 Anfragen");
        with_language("en", || {
            assert_eq!(requests_text(1), "1 request");
            assert_eq!(requests_text(1234), "1,234 requests");
        });
    }

    #[test]
    fn dates_follow_the_language_pattern() {
        use crate::i18n::with_language;
        let d = NaiveDate::from_ymd_opt(2026, 11, 5).unwrap();
        assert_eq!(format_date_by(d, "format.date", "%Y-%m-%d"), "05.11.2026");
        with_language("en", || assert_eq!(format_date_by(d, "format.date", "%Y-%m-%d"), "2026-11-05"));
        assert_eq!(format_date_by(d, "format.no_such_pattern", "%Y-%m-%d"), "2026-11-05");
    }

    #[test]
    fn progress_text_shows_counts() {
        assert_eq!(progress_text(3, 40), "Lese Protokolle … 3 / 40 Dateien");
    }

    #[test]
    fn freellm_mode_label_in_de_and_en() {
        use crate::i18n::with_language;
        assert_eq!(mode_label(Mode::FreeLlm), "FreeLLM");
        with_language("en", || assert_eq!(mode_label(Mode::FreeLlm), "FreeLLM"));
    }

    #[test]
    fn every_new_outcome_has_text_in_de_and_en() {
        use crate::i18n::with_language;
        let cases = [
            (Mode::FreeLlm, LaunchOutcome::FreeLlmNotRunning, "format.outcome.freellm_not_running"),
            (Mode::FreeLlm, LaunchOutcome::FreeLlmUrlInvalid, "format.outcome.freellm_url_invalid"),
            (Mode::FreeLlm, LaunchOutcome::VaultBlocked, "format.outcome.vault_blocked"),
            (Mode::FreeLlm, LaunchOutcome::MissingKey, "format.outcome.missing_freellm_key"),
        ];
        for (mode, outcome, key) in cases {
            for lang in ["de", "en"] {
                with_language(lang, || {
                    let text = outcome_message(mode, outcome.clone()).unwrap();
                    assert!(!text.is_empty(), "{lang}: {key} is empty");
                    assert_ne!(text, key, "{lang}: {key} has no translated text");
                });
            }
        }
        // ApiKey's MissingKey must stay on the existing "API key" wording, not the FreeLLM one.
        with_language("de", || {
            assert!(outcome_message(Mode::ApiKey, LaunchOutcome::MissingKey).unwrap().contains("API-Key"));
            assert!(outcome_message(Mode::FreeLlm, LaunchOutcome::MissingKey).unwrap().contains("FreeLLM"));
        });
    }

    #[test]
    fn outcome_messages_cover_all_but_confirmation() {
        assert!(outcome_message(Mode::Max, LaunchOutcome::NeedsConfirmation).is_none());
        assert!(outcome_message(Mode::FreeLlm, LaunchOutcome::NeedsCustomerConfirmation).is_none());
        assert!(outcome_message(Mode::Max, LaunchOutcome::Closed).is_none());
        for o in [
            LaunchOutcome::Started,
            LaunchOutcome::CloseTimedOut,
            LaunchOutcome::ProcessCheckFailed,
            LaunchOutcome::MissingKey,
            LaunchOutcome::ObsidianNotFound,
            LaunchOutcome::ObsidianUnavailable(crate::paths::PathError::NoHome),
        ] {
            assert!(outcome_message(Mode::ApiKey, o).is_some());
        }
        assert!(
            outcome_message(Mode::Max, LaunchOutcome::ObsidianNotFound)
                .unwrap()
                .contains("konnte nicht gestartet werden")
        );
        let missing = crate::paths::PathError::ConfiguredMissing(r"D:\Apps\Obsidian.exe".into());
        let text = outcome_message(Mode::Max, LaunchOutcome::ObsidianUnavailable(missing)).unwrap();
        assert!(text.contains(r"D:\Apps\Obsidian.exe") && text.contains("Einstellungen"), "{text}");
    }

    #[test]
    fn english_counts_use_a_comma() {
        use crate::i18n::with_language;
        assert_eq!(with_language("en", || format_count(1234)), "1,234");
        assert_eq!(with_language("en", || format_count(1_234_567)), "1,234,567");
        assert_eq!(with_language("en", || format_count(999)), "999");
        // German stays on the dot.
        assert_eq!(with_language("de", || format_count(1234)), "1.234");
        assert_eq!(format_count(1234), "1.234");
    }

    #[test]
    fn unpriced_text_is_singular_and_plural_in_english() {
        use crate::i18n::with_language;
        with_language("en", || {
            assert_eq!(unpriced_text(0), None);
            assert_eq!(unpriced_text(1).unwrap(), "1 request not priced");
            assert_eq!(unpriced_text(2).unwrap(), "2 requests not priced");
            assert_eq!(unpriced_text(1234).unwrap(), "1,234 requests not priced");
        });
    }

    #[test]
    fn routing_warning_agrees_with_the_number_of_names() {
        use crate::i18n::with_language;
        with_language("en", || {
            assert!(routing_warning(&["A"]).unwrap().starts_with("Warning: A is set"));
            assert!(routing_warning(&["A", "B"]).unwrap().starts_with("Warning: A, B are set"));
        });
        assert!(routing_warning(&["A"]).unwrap().starts_with("Achtung: A ist gesetzt"));
        assert!(routing_warning(&["A", "B"]).unwrap().starts_with("Achtung: A, B sind gesetzt und können"));
    }

    #[test]
    fn pause_text_follows_the_language() {
        use crate::i18n::with_language;
        let tz = FixedOffset::east_opt(3600).unwrap();
        let at = |d: u32, h: u32, m: u32| tz.with_ymd_and_hms(2026, 11, d, h, m, 0).unwrap();
        with_language("en", || {
            assert_eq!(pause_text(at(12, 14, 30), at(8, 9, 0), "seven_day"), "Max paused until Thu, Nov 12 14:30 (weekly limit)");
            assert_eq!(pause_text(at(8, 17, 5), at(8, 9, 0), "five_hour"), "Max paused until 17:05 (5-hour limit)");
            // No zero padding on the day: "Nov 5", not "Nov 05".
            assert_eq!(pause_text(at(5, 14, 30), at(2, 9, 0), "seven_day"), "Max paused until Thu, Nov 5 14:30 (weekly limit)");
        });
    }

    #[test]
    fn a_broken_date_pattern_in_a_language_file_falls_back() {
        // A pattern from a user file can be invalid; formatting must not panic.
        crate::i18n::isolate();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("xx.json"),
            r#"{"_meta":{"code":"xx","name":"Test","format":1},"format.date_short":"%Q %","format.thousands":"'"}"#,
        )
        .unwrap();
        assert!(crate::i18n::scan_folder(dir.path()).is_empty());
        crate::i18n::with_language("xx", || {
            let tz = FixedOffset::east_opt(3600).unwrap();
            let t = tz.with_ymd_and_hms(2026, 11, 12, 14, 30, 0).unwrap();
            assert_eq!(format_time_by(&t, "format.date_short", "%m-%d"), "11-12");
            // A key nobody defines uses the fallback too.
            assert_eq!(format_time_by(&t, "format.no_such_pattern", "%m-%d"), "11-12");
            assert_eq!(format_count(1234), "1'234");
        });
    }

    #[test]
    fn money_is_written_the_way_the_language_does() {
        assert_eq!(money(650_000_000), "0,65 $");
        assert_eq!(money(12_345_670_000_000), "12.345,67 $");
        assert_eq!(money(0), "0,00 $");
    }

    #[test]
    fn a_reset_is_named_as_the_time_left() {
        assert_eq!(time_left(30), "noch 1 min");
        assert_eq!(time_left(59 * 60), "noch 59 min");
        assert_eq!(time_left(2 * 3600 + 14 * 60), "noch 2 h 14 min");
        assert_eq!(time_left(3 * 86_400 + 4 * 3600 + 59 * 60), "noch 3 T 4 h");
    }
}
