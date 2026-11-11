//! Max limit data model: parsers for both external shapes, the merge of the two
//! sources, and the view-model helpers the UI paints from.
//!
//! This module is pure: no `egui`, no `tr()`, no file or network I/O. It is meant
//! to be usable from the tiny statusline bridge binary (a separate, small console
//! exe) as well as from the full tray app, so it must stay a plain data/parsing
//! layer. Source A (the statusline bridge) and source B (the `/usage` endpoint
//! client) each build a [`LimitSnapshot`]; [`merge`] combines up to one snapshot
//! from each into the [`LimitsView`] the UI renders.

use serde_json::Value;

/// How urgently a window should be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitSeverity {
    Normal,
    Warning,
}

/// Which of the two independent sources produced a snapshot or bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitSource {
    /// Written by the Claude Code status line bridge exe.
    Statusline,
    /// Fetched from the Anthropic usage endpoint.
    Api,
}

/// One usage window (session or week), already clamped and typed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LimitWindow {
    /// 0..=100.
    pub percent: f32,
    /// Unix seconds.
    pub resets_at: i64,
    pub severity: LimitSeverity,
    /// Unix seconds; when this window was observed.
    pub updated_at: i64,
}

/// A weekly window scoped to one model (e.g. a per-model weekly quota).
#[derive(Debug, Clone, PartialEq)]
pub struct ScopedWindow {
    pub model: String,
    pub window: LimitWindow,
}

/// Everything one source produced from one read.
#[derive(Debug, Clone, PartialEq)]
pub struct LimitSnapshot {
    pub source: LimitSource,
    pub session: Option<LimitWindow>,
    pub week: Option<LimitWindow>,
    pub scoped: Vec<ScopedWindow>,
}

/// A raw window as read from the statusline bridge's input, before it becomes a
/// full [`LimitWindow`] (no severity, no `updated_at` yet).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RawWindow {
    pub percent: f32,
    pub resets_at: i64,
}

/// What [`parse_statusline_input`] could make of the Claude Code status line
/// stdin JSON. Both fields are `None` for anything unusable; this type never
/// carries an error, only absence.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct StatuslineInput {
    pub five_hour: Option<RawWindow>,
    pub seven_day: Option<RawWindow>,
}

/// Unit error: the response held no usable window at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FormatUnknown;

/// Which bar a pause (or a banner) refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarKind {
    Session,
    Week,
}

/// Visual tone of a bar. `Debug, Clone, Copy, PartialEq, Eq` per the plan so it
/// can be asserted and matched directly in tests and in the palette mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarTone {
    Cyan,
    Amber,
    AmberStrong,
}

/// The fully resolved state of one bar (session or week), ready to paint.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BarView {
    pub kind: BarKind,
    /// 0..=100; forced to 100.0 while paused.
    pub percent: f32,
    pub resets_at: Option<i64>,
    pub tone: BarTone,
    /// `updated_at` is older than [`STALE_AFTER_S`].
    pub stale: bool,
    /// `resets_at` is in the past: a new window has started but no fresh data
    /// has arrived yet.
    pub reset_passed: bool,
    /// Unix seconds, clamped to `now` (never from the future).
    pub updated_at: i64,
    pub source: LimitSource,
    pub paused: bool,
}

/// The merged view the UI renders: at most one bar per kind, the scoped weekly
/// windows (if any), and the dedup key for the 90 % week banner.
#[derive(Debug, Clone, PartialEq)]
pub struct LimitsView {
    pub session: Option<BarView>,
    pub week: Option<BarView>,
    pub scoped: Vec<ScopedWindow>,
    /// `Some(window_key(resets_at))` only while the week bar is fresh, not
    /// reset-passed, not paused and at or above 90 %; used to show the banner
    /// once per reset window.
    pub week_banner_key: Option<i64>,
}

/// A bar older than this is shown dimmed with a "last seen" timestamp.
pub const STALE_AFTER_S: i64 = 15 * 60;

/// Parses the Anthropic usage endpoint response (source B).
///
/// Accepts two independent shapes in the same body, matching the real,
/// anonymized sample this module's fixtures are built from:
/// - a flat shape: top-level `five_hour` / `seven_day` objects, each
///   `{"utilization": <number>, "resets_at": <RFC3339 string>}`;
/// - a `limits` array of `{"type": "session" | "weekly_all" | "weekly_scoped",
///   "utilization": .., "resets_at": .., "severity": "normal" | "warning" |
///   "critical"}`, where a `weekly_scoped` entry additionally carries
///   `"scope": {"model": {"display_name": ".."}}`.
///
/// `limits[]` is read first; the flat shape only fills bars still missing
/// afterwards. Every window built here gets `updated_at = now`. Returns
/// [`FormatUnknown`] when the body is not a JSON object, or is a JSON object but
/// no usable window (session, week or scoped) could be built from it at all.
pub fn parse_usage_response(body: &str, now: i64) -> Result<LimitSnapshot, FormatUnknown> {
    let value: Value = serde_json::from_str(body).map_err(|_| FormatUnknown)?;
    if !value.is_object() {
        return Err(FormatUnknown);
    }

    let mut session = None;
    let mut week = None;
    let mut scoped = Vec::new();

    if let Some(Value::Array(items)) = value.get("limits") {
        for item in items {
            let Some(kind) = item.get("type").and_then(Value::as_str) else {
                continue;
            };
            match kind {
                "session" if session.is_none() => {
                    session = window_from_entry(item, now);
                }
                "weekly_all" if week.is_none() => {
                    week = window_from_entry(item, now);
                }
                "weekly_scoped" => {
                    if let (Some(window), Some(model)) =
                        (window_from_entry(item, now), scoped_model_name(item))
                    {
                        scoped.push(ScopedWindow { model, window });
                    }
                }
                _ => {}
            }
        }
    }

    if session.is_none() {
        if let Some(entry) = value.get("five_hour") {
            session = flat_window_from_entry(entry, now);
        }
    }
    if week.is_none() {
        if let Some(entry) = value.get("seven_day") {
            week = flat_window_from_entry(entry, now);
        }
    }

    if session.is_none() && week.is_none() && scoped.is_empty() {
        return Err(FormatUnknown);
    }

    Ok(LimitSnapshot { source: LimitSource::Api, session, week, scoped })
}

/// Parses the Claude Code status line stdin JSON (source A's input). Never
/// fails: anything unusable (invalid JSON, missing `rate_limits`, garbage
/// windows) just leaves the corresponding field `None`.
///
/// # Example
///
/// ```text
/// {"rate_limits":{"five_hour":{"percent":23,"resets_at":"2026-11-08T11:10:00Z"},
///                 "seven_day":{"percent":80,"resets_at":"2026-11-09T16:00:00Z"}}}
/// ```
/// gives `five_hour == Some(RawWindow { percent: 23.0, resets_at: 1794136200 })`
/// and `seven_day == Some(RawWindow { percent: 80.0, resets_at: 1794240000 })`.
pub fn parse_statusline_input(text: &str) -> StatuslineInput {
    let mut out = StatuslineInput::default();
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return out;
    };
    let Some(rate_limits) = value.get("rate_limits") else {
        return out;
    };
    out.five_hour = raw_window_from_value(rate_limits.get("five_hour"));
    out.seven_day = raw_window_from_value(rate_limits.get("seven_day"));
    out
}

/// Parses an RFC3339 timestamp (offset required) to unix seconds. The
/// fractional part rounds to the nearest second rather than truncating, so a
/// resets_at of `11:09:59.824558` becomes `11:10:00`.
pub fn parse_iso8601(s: &str) -> Option<i64> {
    let dt = chrono::DateTime::parse_from_rfc3339(s).ok()?;
    let secs = dt.timestamp();
    let nanos = dt.timestamp_subsec_nanos();
    if nanos >= 500_000_000 {
        Some(secs.saturating_add(1))
    } else {
        Some(secs)
    }
}

/// Combines up to one snapshot per source into the view the UI renders.
///
/// Per bar (session, week), independently:
/// 1. **Newer `updated_at` wins.** Each candidate's `updated_at` is clamped to
///    `min(updated_at, now)` first (so a clock-skewed future timestamp never
///    wins just by being larger, and never produces a negative age); the
///    window with the larger clamped value is kept. A tie keeps `a`.
/// 2. **Reset-in-the-past rule.** If the winning window's `resets_at <= now`,
///    the shown percent becomes `0.0` and `reset_passed` is set: the old
///    window is gone and no fresh data for the new one has arrived yet.
/// 3. **Stale rule.** `stale` is set when `now - clamped_updated_at >
///    STALE_AFTER_S`.
/// 4. **Pause**, last: when `paused` names this bar's kind, `percent` and
///    `tone` are forced to the full, strong-amber "do not use" display and
///    `paused` is set, but `stale` and `reset_passed` (already decided above)
///    are left untouched. A paused bar with no underlying data at all is still
///    produced (there's simply no `resets_at` and no real `source` to report).
///
/// All arithmetic here saturates; this function never panics on overflow,
/// underflow or a future `updated_at`.
pub fn merge(
    a: Option<&LimitSnapshot>,
    b: Option<&LimitSnapshot>,
    now: i64,
    paused: Option<BarKind>,
) -> LimitsView {
    let a_source = a.map(|s| s.source).unwrap_or(LimitSource::Statusline);
    let b_source = b.map(|s| s.source).unwrap_or(LimitSource::Api);

    let pause_session = matches!(paused, Some(BarKind::Session));
    let pause_week = matches!(paused, Some(BarKind::Week));

    let session = merge_bar(
        BarKind::Session,
        a.and_then(|s| s.session.as_ref()),
        a_source,
        b.and_then(|s| s.session.as_ref()),
        b_source,
        now,
        pause_session,
    );
    let week = merge_bar(
        BarKind::Week,
        a.and_then(|s| s.week.as_ref()),
        a_source,
        b.and_then(|s| s.week.as_ref()),
        b_source,
        now,
        pause_week,
    );

    let scoped = b
        .map(|s| s.scoped.clone())
        .filter(|v| !v.is_empty())
        .or_else(|| a.map(|s| s.scoped.clone()))
        .unwrap_or_default();

    let week_banner_key = week.as_ref().and_then(|w| {
        if w.percent >= 90.0 && !w.stale && !w.reset_passed && !w.paused {
            w.resets_at.map(window_key)
        } else {
            None
        }
    });

    LimitsView { session, week, scoped, week_banner_key }
}

/// Maps a percent and severity to a paint tone. `Warning` severity forces at
/// least `Amber`, even at a low percent; plain percent thresholds otherwise
/// decide: `< 70.0` cyan, `< 90.0` amber, else strong amber.
pub fn bar_tone(percent: f32, sev: LimitSeverity) -> BarTone {
    let base = if percent >= 90.0 {
        BarTone::AmberStrong
    } else if percent >= 70.0 {
        BarTone::Amber
    } else {
        BarTone::Cyan
    };
    match (sev, base) {
        (LimitSeverity::Warning, BarTone::Cyan) => BarTone::Amber,
        (_, base) => base,
    }
}

/// The reset hour a window belongs to, rounded to the nearest full hour:
/// `(resets_at + 1800) / 3600`. Real windows reset within about a second of a
/// full hour, so this is stable for them; a window resetting far from a full
/// hour (not something this app ever produces itself) could straddle a
/// rounding boundary on a tiny change and show a dismissed week banner again
/// once. That edge case is accepted, not fixed, and is covered by a test.
pub fn window_key(resets_at: i64) -> i64 {
    resets_at.saturating_add(1800) / 3600
}

// --- internal parsing helpers -------------------------------------------------

/// A JSON number, clamped to the 0..=100 percent range. Anything that is not a
/// finite JSON number (string, null, bool, array, object; a non-finite float
/// can only reach here as `Value::Null`, since `serde_json` itself cannot
/// represent NaN/infinite) is rejected.
fn number_as_percent(v: &Value) -> Option<f32> {
    let f = v.as_f64()?;
    if !f.is_finite() {
        return None;
    }
    Some(f.clamp(0.0, 100.0) as f32)
}

fn resets_at_from(v: &Value) -> Option<i64> {
    parse_iso8601(v.as_str()?)
}

/// Builds a window from a `limits[]` entry: `utilization`, `resets_at` and an
/// optional `severity` (`"warning"`/`"critical"` -> `Warning`, else `Normal`).
fn window_from_entry(item: &Value, now: i64) -> Option<LimitWindow> {
    let percent = number_as_percent(item.get("utilization")?)?;
    let resets_at = resets_at_from(item.get("resets_at")?)?;
    let severity = match item.get("severity").and_then(Value::as_str) {
        Some("warning") | Some("critical") => LimitSeverity::Warning,
        _ => LimitSeverity::Normal,
    };
    Some(LimitWindow { percent, resets_at, severity, updated_at: now })
}

/// Builds a window from a flat `five_hour`/`seven_day` entry: `utilization`,
/// `resets_at`; this shape never carries a severity, so it is always `Normal`.
fn flat_window_from_entry(entry: &Value, now: i64) -> Option<LimitWindow> {
    let percent = number_as_percent(entry.get("utilization")?)?;
    let resets_at = resets_at_from(entry.get("resets_at")?)?;
    Some(LimitWindow { percent, resets_at, severity: LimitSeverity::Normal, updated_at: now })
}

fn scoped_model_name(item: &Value) -> Option<String> {
    item.get("scope")?
        .get("model")?
        .get("display_name")?
        .as_str()
        .map(str::to_owned)
}

/// Builds a `RawWindow` from a statusline `rate_limits.<window>` entry:
/// `percent`, `resets_at`.
fn raw_window_from_value(v: Option<&Value>) -> Option<RawWindow> {
    let v = v?;
    let percent = number_as_percent(v.get("percent")?)?;
    let resets_at = resets_at_from(v.get("resets_at")?)?;
    Some(RawWindow { percent, resets_at })
}

/// Resolves one bar (session or week) from up to one window per source, then
/// applies the reset, stale and pause rules. See [`merge`] for the exact
/// order; this is its per-bar core.
#[allow(clippy::too_many_arguments)]
fn merge_bar(
    kind: BarKind,
    a: Option<&LimitWindow>,
    a_source: LimitSource,
    b: Option<&LimitWindow>,
    b_source: LimitSource,
    now: i64,
    paused: bool,
) -> Option<BarView> {
    let winner = match (a, b) {
        (Some(aw), Some(bw)) => {
            let a_upd = aw.updated_at.min(now);
            let b_upd = bw.updated_at.min(now);
            if b_upd > a_upd {
                Some((bw, b_source))
            } else {
                Some((aw, a_source))
            }
        }
        (Some(aw), None) => Some((aw, a_source)),
        (None, Some(bw)) => Some((bw, b_source)),
        (None, None) => None,
    };

    let (window, source) = match winner {
        Some(w) => w,
        None => {
            if !paused {
                return None;
            }
            // Paused with no underlying data: still show the pause bar, just
            // without a resets_at or a real source to report.
            return Some(BarView {
                kind,
                percent: 100.0,
                resets_at: None,
                tone: BarTone::AmberStrong,
                stale: false,
                reset_passed: false,
                updated_at: now,
                source: LimitSource::Statusline,
                paused: true,
            });
        }
    };

    // 1. Winner already chosen above. 2. Reset-in-the-past rule.
    let updated_at = window.updated_at.min(now);
    let reset_passed = window.resets_at <= now;
    let percent = if reset_passed { 0.0 } else { window.percent.clamp(0.0, 100.0) };

    // 3. Stale rule.
    let age = now.saturating_sub(updated_at);
    let stale = age > STALE_AFTER_S;

    // 4. Pause, last: overrides percent/tone only, never stale or reset_passed.
    if paused {
        return Some(BarView {
            kind,
            percent: 100.0,
            resets_at: Some(window.resets_at),
            tone: BarTone::AmberStrong,
            stale,
            reset_passed,
            updated_at,
            source,
            paused: true,
        });
    }

    let tone = bar_tone(percent, window.severity);
    Some(BarView {
        kind,
        percent,
        resets_at: Some(window.resets_at),
        tone,
        stale,
        reset_passed,
        updated_at,
        source,
        paused: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SESSION_RESETS_AT: i64 = 1_794_136_200;
    const WEEK_RESETS_AT: i64 = 1_794_240_000;

    fn fixture(name: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading fixture {path:?}: {e}"))
    }

    fn window(percent: f32, resets_at: i64, severity: LimitSeverity, updated_at: i64) -> LimitWindow {
        LimitWindow { percent, resets_at, severity, updated_at }
    }

    fn snapshot(
        source: LimitSource,
        session: Option<LimitWindow>,
        week: Option<LimitWindow>,
    ) -> LimitSnapshot {
        LimitSnapshot { source, session, week, scoped: Vec::new() }
    }

    // --- parse_usage_response: shapes ---------------------------------------

    #[test]
    fn parses_both_shapes_identically() {
        let now = 1_700_000_000;
        for (name, expected_week_severity) in [
            ("usage-both.json", LimitSeverity::Warning),
            ("usage-limits-only.json", LimitSeverity::Warning),
            ("usage-flat-only.json", LimitSeverity::Normal),
        ] {
            let body = fixture(name);
            let snap = parse_usage_response(&body, now)
                .unwrap_or_else(|_| panic!("{name} should parse"));
            let session = snap.session.unwrap_or_else(|| panic!("{name}: session missing"));
            let week = snap.week.unwrap_or_else(|| panic!("{name}: week missing"));
            assert_eq!(session.percent, 23.0, "{name}: session.percent");
            assert_eq!(session.resets_at, SESSION_RESETS_AT, "{name}: session.resets_at");
            assert_eq!(week.percent, 80.0, "{name}: week.percent");
            assert_eq!(week.resets_at, WEEK_RESETS_AT, "{name}: week.resets_at");
            assert_eq!(week.severity, expected_week_severity, "{name}: week.severity");
        }
    }

    #[test]
    fn scoped_week_has_model_name() {
        let now = 1_700_000_000;
        for name in ["usage-both.json", "usage-limits-only.json"] {
            let body = fixture(name);
            let snap = parse_usage_response(&body, now).unwrap();
            let got: Vec<(String, f32)> =
                snap.scoped.iter().map(|s| (s.model.clone(), s.window.percent)).collect();
            assert_eq!(got, vec![("Fable".to_string(), 0.0)], "{name}");
        }

        let flat = fixture("usage-flat-only.json");
        let snap = parse_usage_response(&flat, now).unwrap();
        assert!(snap.scoped.is_empty());
    }

    #[test]
    fn unknown_shape_is_format_unknown() {
        let body = fixture("usage-unknown.json");
        assert_eq!(parse_usage_response(&body, 1_700_000_000), Err(FormatUnknown));
    }

    #[test]
    fn html_empty_and_non_object_bodies_are_format_unknown() {
        let now = 1_700_000_000;
        for body in [
            "<html><body>502 Bad Gateway</body></html>",
            "",
            "[]",
            "null",
            "42",
            "\"just a string\"",
        ] {
            assert_eq!(parse_usage_response(body, now), Err(FormatUnknown), "body: {body:?}");
        }
    }

    #[test]
    fn percent_is_clamped_and_garbage_rejected() {
        assert_eq!(number_as_percent(&Value::from(-5.0)), Some(0.0));
        assert_eq!(number_as_percent(&Value::from(250.0)), Some(100.0));
        // serde_json cannot represent a non-finite float; Value::from(f64::NAN)
        // collapses to Null, which is exactly the "garbage" case we reject here.
        assert_eq!(number_as_percent(&Value::from(f64::NAN)), None);
        assert_eq!(number_as_percent(&Value::String("23".into())), None);
        assert_eq!(number_as_percent(&Value::Null), None);

        // No window anywhere in the response -> FormatUnknown.
        let body = serde_json::json!({
            "five_hour": {"utilization": "oops", "resets_at": "2026-11-08T11:10:00Z"},
            "seven_day": {"utilization": 80, "resets_at": "not-a-date"}
        })
        .to_string();
        assert_eq!(parse_usage_response(&body, 1_700_000_000), Err(FormatUnknown));
    }

    // --- parse_iso8601 -------------------------------------------------------

    #[test]
    fn iso_parsing() {
        assert_eq!(parse_iso8601("2026-11-08T11:09:59.824558+00:00"), Some(SESSION_RESETS_AT));
        assert_eq!(parse_iso8601("2026-11-08T11:10:00Z"), Some(SESSION_RESETS_AT));
        assert_eq!(parse_iso8601("2026-11-08T13:10:00+02:00"), Some(SESSION_RESETS_AT));
        assert_eq!(parse_iso8601("2026-11-08T11:10:00"), None, "offset is required");
        assert_eq!(parse_iso8601("2026-02-30T00:00:00+00:00"), None, "Feb 30 does not exist");
    }

    // --- parse_statusline_input ----------------------------------------------

    #[test]
    fn statusline_input_full() {
        let text = r#"{"rate_limits":{"five_hour":{"percent":23,"resets_at":"2026-11-08T11:10:00Z"},
                        "seven_day":{"percent":80,"resets_at":"2026-11-09T16:00:00Z"}}}"#;
        let input = parse_statusline_input(text);
        assert_eq!(
            input,
            StatuslineInput {
                five_hour: Some(RawWindow { percent: 23.0, resets_at: SESSION_RESETS_AT }),
                seven_day: Some(RawWindow { percent: 80.0, resets_at: WEEK_RESETS_AT }),
            }
        );
    }

    #[test]
    fn statusline_input_partial_missing_or_garbage() {
        let no_rate_limits = r#"{"model":"opus"}"#;
        assert_eq!(parse_statusline_input(no_rate_limits), StatuslineInput::default());

        let one_window = r#"{"rate_limits":{"five_hour":{"percent":23,"resets_at":"2026-11-08T11:10:00Z"}}}"#;
        let input = parse_statusline_input(one_window);
        assert_eq!(input.five_hour, Some(RawWindow { percent: 23.0, resets_at: SESSION_RESETS_AT }));
        assert_eq!(input.seven_day, None);

        let string_percent =
            r#"{"rate_limits":{"five_hour":{"percent":"23","resets_at":"2026-11-08T11:10:00Z"}}}"#;
        assert_eq!(parse_statusline_input(string_percent).five_hour, None);

        assert_eq!(parse_statusline_input("not json"), StatuslineInput::default());
        assert_eq!(parse_statusline_input(""), StatuslineInput::default());

        let huge = "x".repeat(5 * 1024 * 1024);
        assert_eq!(parse_statusline_input(&huge), StatuslineInput::default());
    }

    // --- merge: precedence ----------------------------------------------------

    #[test]
    fn merge_newer_updated_at_wins_per_bar() {
        let now = 1_700_010_000;
        let a = snapshot(
            LimitSource::Statusline,
            Some(window(10.0, now + 1000, LimitSeverity::Normal, now)), // A fresher on session
            Some(window(20.0, now + 1000, LimitSeverity::Normal, now - 1000)), // A stale on week
        );
        let b = snapshot(
            LimitSource::Api,
            Some(window(90.0, now + 1000, LimitSeverity::Normal, now - 1000)), // B stale on session
            Some(window(95.0, now + 1000, LimitSeverity::Warning, now)), // B fresher on week
        );

        let view = merge(Some(&a), Some(&b), now, None);

        let session = view.session.unwrap();
        assert_eq!(session.percent, 10.0);
        assert_eq!(session.source, LimitSource::Statusline);

        let week = view.week.unwrap();
        assert_eq!(week.percent, 95.0);
        assert_eq!(week.source, LimitSource::Api);
    }

    #[test]
    fn merge_ignores_slightly_different_reset_times() {
        assert_eq!(window_key(SESSION_RESETS_AT), window_key(SESSION_RESETS_AT - 1));
    }

    #[test]
    fn window_key_edge_is_documented() {
        // Real windows reset within ~1s of a full hour, where window_key is
        // stable (see merge_ignores_slightly_different_reset_times). A window
        // resetting near the half-hour mark instead straddles the rounding
        // boundary: two timestamps two seconds apart land in different hours.
        assert_ne!(window_key(1799), window_key(1801));
    }

    // --- merge: reset and stale rules -----------------------------------------

    #[test]
    fn reset_in_the_past_shows_zero_and_new_window() {
        let now = 1_700_010_000;
        let a = snapshot(
            LimitSource::Statusline,
            Some(window(77.0, now - 10, LimitSeverity::Normal, now)),
            None,
        );
        let view = merge(Some(&a), None, now, None);
        let session = view.session.unwrap();
        assert_eq!(session.percent, 0.0);
        assert!(session.reset_passed);
    }

    #[test]
    fn stale_after_15_minutes() {
        let now = 1_700_010_000;
        let fresh_enough = snapshot(
            LimitSource::Statusline,
            Some(window(50.0, now + 1000, LimitSeverity::Normal, now - 899)),
            None,
        );
        assert!(!merge(Some(&fresh_enough), None, now, None).session.unwrap().stale);

        let stale = snapshot(
            LimitSource::Statusline,
            Some(window(50.0, now + 1000, LimitSeverity::Normal, now - 901)),
            None,
        );
        assert!(merge(Some(&stale), None, now, None).session.unwrap().stale);
    }

    #[test]
    fn future_updated_at_counts_as_now() {
        let now = 1_700_010_000;
        let a = snapshot(
            LimitSource::Statusline,
            Some(window(50.0, now + 1000, LimitSeverity::Normal, now + 500)),
            None,
        );
        let session = merge(Some(&a), None, now, None).session.unwrap();
        assert_eq!(session.updated_at, now);
        assert!(!session.stale);
    }

    // --- bar_tone ---------------------------------------------------------------

    #[test]
    fn bar_tone_thresholds() {
        assert_eq!(bar_tone(69.9, LimitSeverity::Normal), BarTone::Cyan);
        assert_eq!(bar_tone(70.0, LimitSeverity::Normal), BarTone::Amber);
        assert_eq!(bar_tone(89.9, LimitSeverity::Normal), BarTone::Amber);
        assert_eq!(bar_tone(90.0, LimitSeverity::Normal), BarTone::AmberStrong);
        assert_eq!(bar_tone(10.0, LimitSeverity::Warning), BarTone::Amber);
        assert_eq!(bar_tone(95.0, LimitSeverity::Warning), BarTone::AmberStrong);
    }

    // --- merge: pause -------------------------------------------------------------

    #[test]
    fn pause_forces_full_amber() {
        let now = 1_700_010_000;
        let a = snapshot(
            LimitSource::Statusline,
            Some(window(5.0, now + 1000, LimitSeverity::Normal, now)),
            Some(window(50.0, now + 1000, LimitSeverity::Normal, now)),
        );
        let view = merge(Some(&a), None, now, Some(BarKind::Session));

        let session = view.session.unwrap();
        assert_eq!(session.percent, 100.0);
        assert_eq!(session.tone, BarTone::AmberStrong);
        assert!(session.paused);

        let week = view.week.unwrap();
        assert_eq!(week.percent, 50.0);
        assert!(!week.paused);
    }

    #[test]
    fn pause_does_not_change_stale_flag() {
        let now = 1_700_010_000;
        let a = snapshot(
            LimitSource::Statusline,
            Some(window(5.0, now + 1000, LimitSeverity::Normal, now - 901)),
            None,
        );
        let session = merge(Some(&a), None, now, Some(BarKind::Session)).session.unwrap();
        assert!(session.stale);
        assert!(session.paused);
        assert_eq!(session.percent, 100.0);
    }

    #[test]
    fn pause_without_data_still_yields_session_bar() {
        let now = 1_700_010_000;
        let view = merge(None, None, now, Some(BarKind::Session));
        let session = view.session.unwrap();
        assert_eq!(session.percent, 100.0);
        assert_eq!(session.tone, BarTone::AmberStrong);
        assert!(session.paused);
        assert_eq!(session.resets_at, None);
        assert!(view.week.is_none());
    }

    // --- week banner ---------------------------------------------------------------

    #[test]
    fn week_banner_key_only_from_fresh_week_at_90() {
        let now = 1_700_010_000;

        let fresh_90 = snapshot(
            LimitSource::Statusline,
            None,
            Some(window(90.0, now + 1000, LimitSeverity::Normal, now)),
        );
        let view = merge(Some(&fresh_90), None, now, None);
        assert_eq!(view.week_banner_key, Some(window_key(now + 1000)));

        let fresh_89 = snapshot(
            LimitSource::Statusline,
            None,
            Some(window(89.0, now + 1000, LimitSeverity::Normal, now)),
        );
        assert_eq!(merge(Some(&fresh_89), None, now, None).week_banner_key, None);

        let stale_90 = snapshot(
            LimitSource::Statusline,
            None,
            Some(window(90.0, now + 1000, LimitSeverity::Normal, now - 901)),
        );
        assert_eq!(merge(Some(&stale_90), None, now, None).week_banner_key, None);

        let reset_passed_90 = snapshot(
            LimitSource::Statusline,
            None,
            Some(window(90.0, now - 10, LimitSeverity::Normal, now)),
        );
        assert_eq!(merge(Some(&reset_passed_90), None, now, None).week_banner_key, None);
    }

    #[test]
    fn no_data_gives_none_bars() {
        let view = merge(None, None, now_const(), None);
        assert!(view.session.is_none());
        assert!(view.week.is_none());
        assert!(view.scoped.is_empty());
        assert_eq!(view.week_banner_key, None);
    }

    fn now_const() -> i64 {
        1_700_010_000
    }
}
