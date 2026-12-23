//! Max limit data model: parsers for both external shapes, the merge of the two
//! sources, and the view-model helpers the UI paints from.
//!
//! This module uses no `egui`, no `tr()` and no network. It is used by the tiny
//! statusline bridge binary (a separate, small console exe) as well as by the full
//! tray app, so it must stay a plain data layer; the only file it writes is the
//! bridge's [`STATUSLINE_FILE`]. [`LimitsState`], used by the app only, reads both
//! sources' files. Source A (the statusline bridge) and source B (the `/usage` endpoint
//! client) each build a [`LimitSnapshot`]; [`merge`] combines up to one snapshot
//! from each into the [`LimitsView`] the UI renders.

use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::io_retry::{retry_transient, write_atomic};
use crate::limits_api::{API_FILE, ApiState, LimitsEvent, load_snapshot};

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
/// - a `limits` array of `{"kind": "session" | "weekly_all" | "weekly_scoped",
///   "percent": <0..=100>, "resets_at": .., "severity": "normal" | "warning"}`,
///   where a `weekly_scoped` entry additionally carries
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
            let Some(kind) = item.get("kind").and_then(Value::as_str) else {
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
/// The shape is the one Claude Code documents: `used_percentage` (0..=100) and
/// `resets_at` in Unix epoch seconds (not the RFC3339 strings of source B).
///
/// ```text
/// {"rate_limits":{"five_hour":{"used_percentage":23,"resets_at":1794136200},
///                 "seven_day":{"used_percentage":80,"resets_at":1794240000}}}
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
///    window with the larger clamped value is kept. A tie keeps `a`. Exception:
///    a status line session may re-report old numbers with a new time, so when
///    both windows have the same [`window_key`] and the older one is not stale,
///    the higher percent is shown (with that window's source and time), and a
///    `Warning` of either one stays.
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

// --- what the app holds --------------------------------------------------------

/// How often the app looks at the two files while there is something to watch.
const FILE_CHECK_S: i64 = 15;

/// One source as the app holds it. `mtime` is that of the file the snapshot was read from.
#[derive(Debug, Default)]
struct SourceState {
    snapshot: Option<LimitSnapshot>,
    mtime: Option<SystemTime>,
    /// The mtime and time of the last read that gave nothing.
    failed: Option<(SystemTime, Instant)>,
}

impl SourceState {
    /// Reads the file again when it changed. A file that cannot be read keeps the snapshot; a
    /// removed one takes it along (a snapshot that never came from a file stays). This runs on
    /// every frame and a read may sleep between retries, so a failed one is repeated only after
    /// [`FILE_CHECK_S`] or once the file changed.
    fn reload(&mut self, path: &Path, at: Instant, read: impl FnOnce() -> Option<LimitSnapshot>) -> bool {
        match std::fs::metadata(path).and_then(|m| m.modified()) {
            Ok(mtime) if self.mtime != Some(mtime) => {
                let wait = Duration::from_secs(FILE_CHECK_S.unsigned_abs());
                if self.failed.is_some_and(|(m, since)| m == mtime && at.saturating_duration_since(since) < wait) {
                    return false;
                }
                let Some(snapshot) = read() else {
                    self.failed = Some((mtime, at));
                    return false;
                };
                self.failed = None;
                self.snapshot = Some(snapshot);
                self.mtime = Some(mtime);
                true
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && self.mtime.is_some() => {
                *self = Self::default();
                true
            }
            _ => false,
        }
    }
}

/// The limit data of both sources and the view merged from them.
#[derive(Debug, Default)]
pub struct LimitsState {
    a: SourceState,
    b: SourceState,
    /// Source B is switched on. While it is off, nothing of it is read or shown.
    api_on: bool,
    api_state: Option<ApiState>,
    view: Option<LimitsView>,
    /// `window_key` of the week window whose banner was closed.
    pub dismissed: Option<i64>,
}

impl LimitsState {
    pub fn set_api_on(&mut self, on: bool) {
        if !on {
            self.b = SourceState::default();
            self.api_state = None;
        }
        self.api_on = on;
    }

    /// Reads the files in `dir` again where their modification time changed.
    pub fn reload_if_changed(&mut self, dir: &Path) -> bool {
        let at = Instant::now();
        let a = self.a.reload(&dir.join(STATUSLINE_FILE), at, || read_statusline_file(dir));
        let b = self.api_on && self.b.reload(&dir.join(API_FILE), at, || load_snapshot(dir));
        a || b
    }

    /// Takes over what the poller sent; dropped when source B was switched off meanwhile.
    pub fn apply(&mut self, event: LimitsEvent) {
        let LimitsEvent::Api(state, snapshot) = event;
        if !self.api_on {
            return;
        }
        self.api_state = Some(state);
        if snapshot.is_some() {
            self.b.snapshot = snapshot;
        }
    }

    /// Merges again for `now`. `paused` is the window the log reports as used up.
    pub fn update(&mut self, now: i64, paused: Option<BarKind>) {
        self.view = Some(merge(self.a.snapshot.as_ref(), self.b.snapshot.as_ref(), now, paused));
    }

    /// The view of the last [`Self::update`].
    pub fn view(&self) -> Option<&LimitsView> {
        self.view.as_ref()
    }

    /// The last attempt of source B; `None` while it is off or has not tried yet.
    pub fn api_state(&self) -> Option<ApiState> {
        self.api_state
    }

    /// When the view or the files need the next look: the next reset or stale threshold, at the
    /// latest the next file check. `None` without data while source B is off.
    pub fn next_wakeup(&self, now: i64) -> Option<Duration> {
        let snapshots = [&self.a.snapshot, &self.b.snapshot];
        if !self.api_on && snapshots.iter().all(|s| s.is_none()) {
            return None;
        }
        let windows = snapshots.into_iter().flatten().flat_map(|s| {
            s.session.iter().chain(s.week.iter()).chain(s.scoped.iter().map(|s| &s.window))
        });
        let next = windows
            .flat_map(|w| {
                // Stale is "older than", so it starts one second after the threshold.
                [w.resets_at, w.updated_at.min(now).saturating_add(STALE_AFTER_S + 1)]
            })
            .map(|at| at.saturating_sub(now))
            .filter(|wait| *wait > 0)
            .fold(FILE_CHECK_S, i64::min);
        Some(Duration::from_secs(next.unsigned_abs()))
    }
}

// --- source A: the status line bridge ------------------------------------------

/// File in the data folder that the bridge writes and the app reads:
/// `{"five_hour":{"percent":..,"resets_at":..,"updated_at":..}|null,"seven_day":..}`.
pub const STATUSLINE_FILE: &str = "limits-statusline.json";

/// Unchanged values are not written again before this much time has passed.
const REWRITE_AFTER_S: i64 = 30;

/// One run of the bridge: stores the windows found in Claude Code's status line
/// JSON and returns the line to print. Input without any window leaves the file
/// alone, and a window missing from the input keeps its stored value. So does a
/// window for which the input is behind a stored value that is not yet stale
/// (an older window, or a lower percent in the same one). A failed write is
/// ignored: the line always shows what came in.
pub fn run_statusline(stdin_text: &str, data_dir: &Path, now: i64) -> String {
    let input = parse_statusline_input(stdin_text);
    if input.five_hour.is_some() || input.seven_day.is_some() {
        store_statusline(&input, data_dir, now);
    }
    statusline_line(input.five_hour, input.seven_day)
}

/// Reads what the bridge stored. `None` when the file is missing, cut off,
/// garbage or holds no complete window.
pub fn read_statusline_file(dir: &Path) -> Option<LimitSnapshot> {
    let path = dir.join(STATUSLINE_FILE);
    let bytes = retry_transient(|| std::fs::read(&path)).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let session = stored_window(value.get("five_hour"));
    let week = stored_window(value.get("seven_day"));
    if session.is_none() && week.is_none() {
        return None;
    }
    Some(LimitSnapshot { source: LimitSource::Statusline, session, week, scoped: Vec::new() })
}

/// The `5h 23 % · 7d 80 %` line; a missing window shows as a dash.
fn statusline_line(five_hour: Option<RawWindow>, seven_day: Option<RawWindow>) -> String {
    let text = |w: Option<RawWindow>| match w {
        Some(w) => format!("{:.0} %", w.percent.round()),
        None => "\u{2013}".to_string(),
    };
    format!("5h {} \u{b7} 7d {}", text(five_hour), text(seven_day))
}

fn store_statusline(input: &StatuslineInput, data_dir: &Path, now: i64) {
    let old = read_statusline_file(data_dir);
    let old_session = old.as_ref().and_then(|s| s.session);
    let old_week = old.as_ref().and_then(|s| s.week);

    let new_session = input.five_hour.filter(|w| !is_behind(*w, old_session, now));
    let new_week = input.seven_day.filter(|w| !is_behind(*w, old_week, now));

    let unchanged = |new: Option<RawWindow>, old: Option<LimitWindow>| match (new, old) {
        (None, _) => true,
        (Some(new), Some(old)) => {
            new.percent == old.percent
                && new.resets_at == old.resets_at
                && (0..REWRITE_AFTER_S).contains(&now.saturating_sub(old.updated_at))
        }
        (Some(_), None) => false,
    };
    if unchanged(new_session, old_session) && unchanged(new_week, old_week) {
        return;
    }

    let entry = |new: Option<RawWindow>, old: Option<LimitWindow>| {
        new.map(|w| (w.percent, w.resets_at, now))
            .or_else(|| old.map(|w| (w.percent, w.resets_at, w.updated_at)))
            .map(|(percent, resets_at, updated_at)| {
                serde_json::json!({
                    "percent": percent,
                    "resets_at": resets_at,
                    "updated_at": updated_at,
                })
            })
    };
    let file = serde_json::json!({
        "five_hour": entry(new_session, old_session),
        "seven_day": entry(new_week, old_week),
    });
    let _ = write_atomic(&data_dir.join(STATUSLINE_FILE), file.to_string().as_bytes());
}

/// Several Claude sessions each report the last values they saw, so an idle one
/// may send older numbers than another has already stored. That holds only while
/// the stored value is younger than [`STALE_AFTER_S`]; a stored time in the
/// future is not trusted.
fn is_behind(new: RawWindow, old: Option<LimitWindow>, now: i64) -> bool {
    let Some(old) = old else {
        return false;
    };
    if !(0..STALE_AFTER_S).contains(&now.saturating_sub(old.updated_at)) {
        return false;
    }
    let (new_key, old_key) = (window_key(new.resets_at), window_key(old.resets_at));
    new_key < old_key || (new_key == old_key && new.percent < old.percent)
}

fn stored_window(v: Option<&Value>) -> Option<LimitWindow> {
    let v = v?;
    Some(LimitWindow {
        percent: number_as_percent(v.get("percent")?)?,
        resets_at: v.get("resets_at")?.as_i64()?,
        severity: LimitSeverity::Normal,
        updated_at: v.get("updated_at")?.as_i64()?,
    })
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

/// Builds a window from a `limits[]` entry: `percent`, `resets_at` and an
/// optional `severity` (`"warning"`/`"critical"` -> `Warning`, else `Normal`).
fn window_from_entry(item: &Value, now: i64) -> Option<LimitWindow> {
    let percent = number_as_percent(item.get("percent")?)?;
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
/// `used_percentage`, `resets_at` (positive Unix epoch seconds).
fn raw_window_from_value(v: Option<&Value>) -> Option<RawWindow> {
    let v = v?;
    let percent = number_as_percent(v.get("used_percentage")?)?;
    let resets_at = v.get("resets_at")?.as_i64().filter(|t| *t > 0)?;
    Some(RawWindow { percent, resets_at })
}

/// Rule 1 of [`merge`] for one bar that both sources know.
fn pick_window(
    a: (LimitWindow, LimitSource),
    b: (LimitWindow, LimitSource),
    now: i64,
) -> (LimitWindow, LimitSource) {
    let seen = |w: &LimitWindow| w.updated_at.min(now);
    let (mut newer, older) = if seen(&b.0) > seen(&a.0) { (b, a) } else { (a, b) };
    let same_window = window_key(newer.0.resets_at) == window_key(older.0.resets_at);
    if !same_window || now.saturating_sub(seen(&older.0)) > STALE_AFTER_S {
        return newer;
    }
    let warning = [newer.0.severity, older.0.severity].contains(&LimitSeverity::Warning);
    if older.0.percent > newer.0.percent {
        newer = older;
    }
    if warning {
        newer.0.severity = LimitSeverity::Warning;
    }
    newer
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
        (Some(aw), Some(bw)) => Some(pick_window((*aw, a_source), (*bw, b_source), now)),
        (Some(aw), None) => Some((*aw, a_source)),
        (None, Some(bw)) => Some((*bw, b_source)),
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

    #[test]
    fn the_list_is_read_before_the_flat_objects() {
        let body = serde_json::json!({
            "five_hour": {"utilization": 1, "resets_at": "2026-11-08T11:10:00Z"},
            "seven_day": {"utilization": 2, "resets_at": "2026-11-09T16:00:00Z"},
            "limits": [
                {"kind": "session", "percent": 41, "severity": "normal", "resets_at": "2026-11-08T11:10:00Z"},
                {"kind": "weekly_all", "percent": 42, "severity": "warning", "resets_at": "2026-11-09T16:00:00Z"}
            ]
        })
        .to_string();
        let snap = parse_usage_response(&body, 1_700_000_000).unwrap();
        assert_eq!(snap.session.unwrap().percent, 41.0);
        assert_eq!(snap.week.unwrap().percent, 42.0);
        assert_eq!(snap.week.unwrap().severity, LimitSeverity::Warning);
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
        // Field names and units as documented for the Claude Code status line.
        let text = r#"{"rate_limits":{"five_hour":{"used_percentage":23,"resets_at":1794136200},
                        "seven_day":{"used_percentage":80,"resets_at":1794240000}}}"#;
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

        let one_window = r#"{"rate_limits":{"five_hour":{"used_percentage":23.5,"resets_at":1794136200}}}"#;
        let input = parse_statusline_input(one_window);
        assert_eq!(input.five_hour, Some(RawWindow { percent: 23.5, resets_at: SESSION_RESETS_AT }));
        assert_eq!(input.seven_day, None);

        for bad in [
            r#"{"used_percentage":"23","resets_at":1794136200}"#,
            r#"{"used_percentage":23,"resets_at":"soon"}"#,
            r#"{"used_percentage":23}"#,
            r#"{"used_percentage":23,"resets_at":-1}"#,
            "null",
        ] {
            let text = format!(r#"{{"rate_limits":{{"five_hour":{bad}}}}}"#);
            assert_eq!(parse_statusline_input(&text).five_hour, None, "{bad}");
        }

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

    /// The week bar from an API window two minutes old and a status line window stamped now.
    fn merged_week(api: LimitWindow, line: LimitWindow, now: i64) -> BarView {
        let a = snapshot(LimitSource::Statusline, None, Some(line));
        let b = snapshot(LimitSource::Api, None, Some(api));
        merge(Some(&a), Some(&b), now, None).week.unwrap()
    }

    #[test]
    fn a_re_reported_old_number_does_not_hide_a_higher_one() {
        let (now, reset) = (1_700_010_000, 1_700_100_000);
        let api = window(92.0, reset, LimitSeverity::Normal, now - 120);
        let line = window(70.0, reset - 1, LimitSeverity::Normal, now);
        let week = merged_week(api, line, now);
        assert_eq!((week.percent, week.source, week.updated_at), (92.0, LimitSource::Api, now - 120));
        // The other way round: the higher value is in the status line.
        let api = window(70.0, reset, LimitSeverity::Normal, now);
        let line = window(92.0, reset, LimitSeverity::Normal, now - 120);
        let week = merged_week(api, line, now);
        assert_eq!((week.percent, week.source), (92.0, LimitSource::Statusline));
    }

    #[test]
    fn a_warning_of_either_source_survives_the_same_window() {
        let (now, reset) = (1_700_010_000, 1_700_100_000);
        for (api_percent, line_percent) in [(50.0, 60.0), (60.0, 50.0), (60.0, 60.0)] {
            let api = window(api_percent, reset, LimitSeverity::Warning, now - 120);
            let line = window(line_percent, reset, LimitSeverity::Normal, now);
            let week = merged_week(api, line, now);
            assert_eq!(week.tone, BarTone::Amber, "{api_percent} {line_percent}");
            assert_eq!(week.percent, 60.0);
        }
    }

    #[test]
    fn newer_wins_for_another_window_or_a_stale_loser() {
        let (now, reset) = (1_700_010_000, 1_700_100_000);
        let line = window(10.0, reset, LimitSeverity::Normal, now);
        for (name, api) in [
            ("another window", window(92.0, reset - 7 * 86_400, LimitSeverity::Warning, now - 120)),
            ("stale", window(92.0, reset, LimitSeverity::Warning, now - STALE_AFTER_S - 1)),
        ] {
            let week = merged_week(api, line, now);
            assert_eq!((week.percent, week.tone), (10.0, BarTone::Cyan), "{name}");
        }
        let edge = window(92.0, reset, LimitSeverity::Normal, now - STALE_AFTER_S);
        assert_eq!(merged_week(edge, line, now).percent, 92.0);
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

    // --- status line bridge ------------------------------------------------------

    fn stdin_with(five: Option<f32>, seven: Option<f32>) -> String {
        let mut limits = serde_json::Map::new();
        if let Some(p) = five {
            limits.insert(
                "five_hour".into(),
                serde_json::json!({"used_percentage": p, "resets_at": SESSION_RESETS_AT}),
            );
        }
        if let Some(p) = seven {
            limits.insert(
                "seven_day".into(),
                serde_json::json!({"used_percentage": p, "resets_at": WEEK_RESETS_AT}),
            );
        }
        serde_json::json!({ "rate_limits": limits }).to_string()
    }

    const DASHES: &str = "5h \u{2013} \u{b7} 7d \u{2013}";

    #[test]
    fn line_with_both_windows() {
        let dir = tempfile::tempdir().unwrap();
        let line = run_statusline(&stdin_with(Some(23.0), Some(80.0)), dir.path(), now_const());
        assert_eq!(line, "5h 23 % \u{b7} 7d 80 %");

        let snap = read_statusline_file(dir.path()).unwrap();
        assert_eq!(snap.source, LimitSource::Statusline);
        assert!(snap.scoped.is_empty());
        let now = now_const();
        assert_eq!(snap.session, Some(window(23.0, SESSION_RESETS_AT, LimitSeverity::Normal, now)));
        assert_eq!(snap.week, Some(window(80.0, WEEK_RESETS_AT, LimitSeverity::Normal, now)));
    }

    #[test]
    fn line_with_one_window_dashes_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let line = run_statusline(&stdin_with(Some(23.6), None), dir.path(), now_const());
        assert_eq!(line, "5h 24 % \u{b7} 7d \u{2013}");
        let line = run_statusline(&stdin_with(None, Some(80.2)), dir.path(), now_const());
        assert_eq!(line, "5h \u{2013} \u{b7} 7d 80 %");
    }

    #[test]
    fn run_statusline_creates_the_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("sub").join("config");
        run_statusline(&stdin_with(Some(1.0), None), &data, now_const());
        assert!(data.join(STATUSLINE_FILE).is_file());
    }

    #[test]
    fn missing_rate_limits_leaves_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        run_statusline(&stdin_with(Some(23.0), Some(80.0)), dir.path(), now_const());
        let path = dir.path().join(STATUSLINE_FILE);
        let before = std::fs::read(&path).unwrap();
        for text in [r#"{"model":"opus"}"#, r#"{"rate_limits":{}}"#] {
            assert_eq!(run_statusline(text, dir.path(), now_const() + 100), DASHES);
            assert_eq!(std::fs::read(&path).unwrap(), before, "{text}");
        }
    }

    #[test]
    fn single_missing_window_keeps_old_value() {
        let dir = tempfile::tempdir().unwrap();
        let now = now_const();
        run_statusline(&stdin_with(Some(23.0), Some(80.0)), dir.path(), now);
        run_statusline(&stdin_with(Some(30.0), None), dir.path(), now + 100);
        let snap = read_statusline_file(dir.path()).unwrap();
        assert_eq!(snap.session.unwrap().percent, 30.0);
        assert_eq!(snap.session.unwrap().updated_at, now + 100);
        assert_eq!(snap.week, Some(window(80.0, WEEK_RESETS_AT, LimitSeverity::Normal, now)));
    }

    #[test]
    fn invalid_json_leaves_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATUSLINE_FILE);
        assert_eq!(run_statusline("not json", dir.path(), now_const()), DASHES);
        assert!(!path.exists(), "nothing to store, nothing created");

        run_statusline(&stdin_with(Some(23.0), None), dir.path(), now_const());
        let before = std::fs::read(&path).unwrap();
        for text in ["not json", "", "{\"rate_limits\":"] {
            assert_eq!(run_statusline(text, dir.path(), now_const() + 100), DASHES);
            assert_eq!(std::fs::read(&path).unwrap(), before, "{text:?}");
        }
    }

    #[test]
    fn unchanged_values_within_30s_do_not_rewrite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(STATUSLINE_FILE);
        let now = now_const();
        let stdin = stdin_with(Some(23.5), Some(41.2));
        run_statusline(&stdin, dir.path(), now);
        // An mtime far in the past makes any rewrite visible, without sleeping.
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        let backdate = || {
            std::fs::File::options().write(true).open(&path).unwrap().set_modified(old).unwrap();
        };
        let mtime = || std::fs::metadata(&path).unwrap().modified().unwrap();
        backdate();

        run_statusline(&stdin, dir.path(), now + 29);
        run_statusline(&stdin_with(Some(23.5), None), dir.path(), now + 29);
        assert_eq!(mtime(), old);

        // 30 s later the observation time is refreshed.
        run_statusline(&stdin, dir.path(), now + 30);
        assert_ne!(mtime(), old);
        assert_eq!(read_statusline_file(dir.path()).unwrap().session.unwrap().updated_at, now + 30);

        // A changed value is written at once.
        backdate();
        run_statusline(&stdin_with(Some(24.0), Some(41.2)), dir.path(), now + 31);
        assert_ne!(mtime(), old);

        // A stored time in the future (clock set back) is not trusted.
        backdate();
        run_statusline(&stdin_with(Some(24.0), Some(41.2)), dir.path(), now - 100);
        assert_ne!(mtime(), old);
    }

    fn stdin_window(percent: f32, resets_at: i64) -> String {
        let window = serde_json::json!({"used_percentage": percent, "resets_at": resets_at});
        serde_json::json!({"rate_limits": {"five_hour": window.clone(), "seven_day": window}})
            .to_string()
    }

    /// Stores `first` at `now`, then `second` `age` seconds later; returns both stored windows.
    fn after_two_runs(first: (f32, i64), second: (f32, i64), age: i64) -> [LimitWindow; 2] {
        let dir = tempfile::tempdir().unwrap();
        let now = now_const();
        run_statusline(&stdin_window(first.0, first.1), dir.path(), now);
        run_statusline(&stdin_window(second.0, second.1), dir.path(), now + age);
        let snap = read_statusline_file(dir.path()).unwrap();
        [snap.session.unwrap(), snap.week.unwrap()]
    }

    #[test]
    fn older_report_does_not_overwrite_a_fresh_value() {
        let (now, reset) = (now_const(), SESSION_RESETS_AT);
        for (name, second) in [
            ("same window, lower percent", (40.0, reset)),
            ("same window, lower percent, reset a second off", (40.0, reset - 1)),
            ("older window, higher percent", (99.0, reset - 5 * 3600)),
        ] {
            for w in after_two_runs((50.0, reset), second, STALE_AFTER_S - 1) {
                assert_eq!((w.percent, w.resets_at, w.updated_at), (50.0, reset, now), "{name}");
            }
        }
    }

    #[test]
    fn newer_or_late_reports_are_accepted() {
        let (now, reset) = (now_const(), SESSION_RESETS_AT);
        for (name, second, age) in [
            ("same window, higher percent", (60.0, reset), 1),
            ("newer window, lower percent", (2.0, reset + 5 * 3600), 1),
            ("lower percent once stale", (40.0, reset), STALE_AFTER_S),
            ("older window once stale", (10.0, reset - 5 * 3600), STALE_AFTER_S),
            ("clock set back", (40.0, reset), -100),
        ] {
            for w in after_two_runs((50.0, reset), second, age) {
                assert_eq!(
                    (w.percent, w.resets_at, w.updated_at),
                    (second.0, second.1, now + age),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn reader_tolerates_partial_and_leftover_tmp() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_statusline_file(dir.path()), None, "missing");
        let path = dir.path().join(STATUSLINE_FILE);
        for garbage in [
            "",
            r#"{"five_hour":{"percent":2"#,
            "not json",
            "[]",
            r#"{"five_hour":null,"seven_day":null}"#,
            r#"{"five_hour":{"percent":23}}"#,
        ] {
            std::fs::write(&path, garbage).unwrap();
            assert_eq!(read_statusline_file(dir.path()), None, "{garbage:?}");
        }

        // A tmp file left by a killed writer does not get in the way.
        let tmp = dir.path().join(format!("{STATUSLINE_FILE}.tmp"));
        std::fs::write(&tmp, "{half").unwrap();
        run_statusline(&stdin_with(Some(23.0), None), dir.path(), now_const());
        let snap = read_statusline_file(dir.path()).unwrap();
        assert_eq!(snap.session.unwrap().percent, 23.0);
        assert_eq!(snap.week, None);
        assert!(!tmp.exists());
    }

    // --- LimitsState -------------------------------------------------------------

    fn write_statusline(dir: &std::path::Path, percent: u8, resets_at: i64, updated_at: i64) {
        let text = format!(
            r#"{{"five_hour":{{"percent":{percent},"resets_at":{resets_at},"updated_at":{updated_at}}},"seven_day":null}}"#
        );
        std::fs::write(dir.join(STATUSLINE_FILE), text).unwrap();
    }

    fn set_mtime(path: &std::path::Path, secs: u64) {
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs);
        std::fs::File::options().write(true).open(path).unwrap().set_modified(time).unwrap();
    }

    fn api_snapshot(percent: f32, updated_at: i64) -> LimitSnapshot {
        let week = window(percent, updated_at + 86_400, LimitSeverity::Normal, updated_at);
        snapshot(LimitSource::Api, None, Some(week))
    }

    fn session_percent(state: &LimitsState) -> Option<f32> {
        state.view().and_then(|v| v.session).map(|b| b.percent)
    }

    fn week_percent(state: &LimitsState) -> Option<f32> {
        state.view().and_then(|v| v.week).map(|b| b.percent)
    }

    const T: i64 = 1_800_000_000;

    #[test]
    fn reload_only_when_mtime_changed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(STATUSLINE_FILE);
        let mut state = LimitsState::default();
        assert!(!state.reload_if_changed(dir.path()), "no file yet");

        write_statusline(dir.path(), 10, T + 3600, T);
        set_mtime(&file, 1000);
        assert!(state.reload_if_changed(dir.path()));
        assert!(!state.reload_if_changed(dir.path()));

        write_statusline(dir.path(), 20, T + 3600, T);
        set_mtime(&file, 1000);
        assert!(!state.reload_if_changed(dir.path()), "same mtime: not read again");
        state.update(T, None);
        assert_eq!(session_percent(&state), Some(10.0));

        set_mtime(&file, 2000);
        assert!(state.reload_if_changed(dir.path()));
        state.update(T, None);
        assert_eq!(session_percent(&state), Some(20.0));

        std::fs::remove_file(&file).unwrap();
        assert!(state.reload_if_changed(dir.path()), "a removed file takes its values with it");
        state.update(T, None);
        assert_eq!(session_percent(&state), None);
    }

    #[test]
    fn garbage_file_keeps_previous_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(STATUSLINE_FILE);
        let mut state = LimitsState::default();
        write_statusline(dir.path(), 10, T + 3600, T);
        set_mtime(&file, 1000);
        state.reload_if_changed(dir.path());

        std::fs::write(&file, "{ cut off").unwrap();
        set_mtime(&file, 2000);
        assert!(!state.reload_if_changed(dir.path()));
        state.update(T, None);
        assert_eq!(session_percent(&state), Some(10.0));
    }

    #[test]
    fn a_failed_read_is_repeated_only_after_the_check_interval_or_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(STATUSLINE_FILE);
        std::fs::write(&file, "{ cut off").unwrap();
        set_mtime(&file, 1000);
        let (mut source, mut reads, start) = (SourceState::default(), 0, Instant::now());
        let mut look = |source: &mut SourceState, after: u64| {
            source.reload(&file, start + Duration::from_secs(after), || {
                reads += 1;
                None
            });
            reads
        };
        assert_eq!(look(&mut source, 0), 1);
        assert_eq!(look(&mut source, 1), 1, "not on the next frame");
        assert_eq!(look(&mut source, 14), 1);
        assert_eq!(look(&mut source, 15), 2);
        assert_eq!(look(&mut source, 16), 2);
        set_mtime(&file, 2000);
        assert_eq!(look(&mut source, 17), 3, "a changed file is read at once");
    }

    #[test]
    fn a_leftover_api_file_is_not_shown_while_source_b_is_off() {
        let dir = tempfile::tempdir().unwrap();
        crate::limits_api::save_snapshot(dir.path(), &api_snapshot(55.0, T)).unwrap();
        let mut state = LimitsState::default();
        state.reload_if_changed(dir.path());
        state.update(T, None);
        assert_eq!(week_percent(&state), None);

        state.set_api_on(true);
        assert!(state.reload_if_changed(dir.path()));
        state.update(T, None);
        assert_eq!(week_percent(&state), Some(55.0));

        state.set_api_on(false);
        state.update(T, None);
        assert_eq!(week_percent(&state), None);
    }

    #[test]
    fn events_update_view() {
        use crate::limits_api::{ApiState, LimitsEvent};
        let dir = tempfile::tempdir().unwrap();
        let mut state = LimitsState::default();
        state.apply(LimitsEvent::Api(ApiState::Ok, Some(api_snapshot(30.0, T))));
        state.update(T, None);
        assert_eq!(week_percent(&state), None, "a late answer after switching off is dropped");

        state.set_api_on(true);
        state.apply(LimitsEvent::Api(ApiState::Ok, Some(api_snapshot(30.0, T))));
        state.reload_if_changed(dir.path());
        state.update(T, None);
        assert_eq!(week_percent(&state), Some(30.0), "kept although it could not be written");
        assert_eq!(state.api_state(), Some(ApiState::Ok));

        state.apply(LimitsEvent::Api(ApiState::Offline, None));
        state.update(T, None);
        assert_eq!(week_percent(&state), Some(30.0));
        assert_eq!(state.api_state(), Some(ApiState::Offline));

        state.set_api_on(false);
        assert_eq!(state.api_state(), None);
    }

    #[test]
    fn next_wakeup_is_the_earliest_transition() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let next = |resets_at: i64, updated_at: i64| {
            write_statusline(dir.path(), 10, resets_at, updated_at);
            let mut state = LimitsState::default();
            state.reload_if_changed(dir.path());
            state.next_wakeup(T)
        };
        assert_eq!(next(T + 3600, T), Some(Duration::from_secs(15)), "the file check");
        assert_eq!(next(T + 5, T), Some(Duration::from_secs(5)), "the reset");
        // Stale one second after the threshold.
        assert_eq!(next(T + 3600, T - STALE_AFTER_S + 2), Some(Duration::from_secs(3)));
        assert_eq!(next(T + 3600, T - STALE_AFTER_S), Some(Duration::from_secs(1)));
        assert_eq!(next(T - 5, T - 2 * STALE_AFTER_S), Some(Duration::from_secs(15)), "nothing ahead");
    }

    #[test]
    fn next_wakeup_none_without_data_or_source_b() {
        let mut state = LimitsState::default();
        assert_eq!(state.next_wakeup(T), None);
        state.update(T, Some(BarKind::Week));
        assert_eq!(state.next_wakeup(T), None, "a pause from the log is no limit data");
        state.set_api_on(true);
        assert_eq!(state.next_wakeup(T), Some(std::time::Duration::from_secs(15)));
    }
}
