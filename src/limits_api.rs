//! Source B of the Max limits: asks the endpoint behind Claude's `/usage` with the login token
//! Claude Code stored. Runs while "Max" is recognised or when the user chooses so; the endpoint is not officially
//! documented.
//!
//! Token rules: the credentials file is read fresh for every request and never written, the token
//! is never renewed, logged, stored or put into an error, and it is sent only to [`USAGE_URL`].
//! Only `accessToken`, `expiresAt` and `subscriptionType` are deserialized. The token is held in
//! memory only for the request: the file text, the token and the header value built here are
//! zeroed afterwards, but the copies inside serde's parser buffers and the header `ureq` builds
//! from that value are not.
//!
//! The time of the last request and the wait after it are kept in [`WAIT_FILE`], so a restart does
//! not ask sooner. A panic around a request is caught, and its message is not logged.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui;
use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use crate::analytics::Http;
use crate::crash::catch_sensitive;
use crate::io_retry::{retry_transient, write_atomic};
use crate::limits::{
    LimitSeverity, LimitSnapshot, LimitSource, LimitWindow, ScopedWindow, parse_usage_response,
};

/// The only address the token is ever sent to.
pub const USAGE_URL: &str = "https://api.anthropic.com/api/oauth/usage";

/// File in the data folder with the last good answer: percentages and times only.
pub const API_FILE: &str = "limits-api.json";

/// File in the data folder with the time of the last request and the wait after it, nothing else.
pub const WAIT_FILE: &str = "limits-api-wait.json";

const MAX_BODY: usize = 1024 * 1024;
const BASE_INTERVAL_S: u64 = 120;
const MAX_INTERVAL_S: u64 = 3600;

/// The login Claude Code stored. `Debug` never shows anything of it.
pub struct Credentials {
    token: Zeroizing<String>,
    expires_at_ms: Option<i64>,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credentials(..)")
    }
}

/// Why there is no usable token. Carries no data, so it cannot leak any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredError {
    /// No credentials file.
    Missing,
    /// The file cannot be read or is not the expected JSON.
    Unreadable,
    /// The file holds no login token.
    NoToken,
    /// The token holds characters that do not belong into a header.
    BadToken,
}

#[derive(Deserialize)]
struct CredentialsFile {
    #[serde(rename = "claudeAiOauth")]
    oauth: Option<OauthEntry>,
}

/// A token that is zeroed from the moment it is parsed, also when the rest of the file is broken.
struct Secret(Zeroizing<String>);

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|s| Secret(Zeroizing::new(s)))
    }
}

/// Everything else in the file, the refresh token included, is skipped by the parser.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OauthEntry {
    access_token: Option<Secret>,
    /// Milliseconds; a JSON number, which may be written as `1.79e12`.
    expires_at: Option<f64>,
    /// Declared but not used yet.
    #[allow(dead_code)]
    subscription_type: Option<IgnoredAny>,
}

/// Reads the login token from Claude's `.credentials.json`. Never writes the file.
pub fn read_credentials(path: &Path) -> Result<Credentials, CredError> {
    // Bytes, not a String: a reader of text drops its unzeroed buffer when the file is not UTF-8.
    let bytes = retry_transient(|| std::fs::read(path).map(Zeroizing::new)).map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound { CredError::Missing } else { CredError::Unreadable }
    })?;
    let text = std::str::from_utf8(&bytes).map_err(|_| CredError::Unreadable)?;
    // The parser's message can quote the file, so it is dropped.
    let file: CredentialsFile = serde_json::from_str(text).map_err(|_| CredError::Unreadable)?;
    let entry = file.oauth.ok_or(CredError::NoToken)?;
    let Secret(token) = entry.access_token.ok_or(CredError::NoToken)?;
    if token.is_empty() {
        return Err(CredError::NoToken);
    }
    if !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(CredError::BadToken);
    }
    // `as` saturates, and JSON has no NaN.
    Ok(Credentials { token, expires_at_ms: entry.expires_at.map(|at| at as i64) })
}

/// State of source B after the last attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiState {
    Off,
    Ok,
    /// The login ran out (by `expiresAt` or HTTP 401); starting Claude renews it.
    Expired,
    RateLimited,
    FormatUnknown,
    Offline,
    NoCredentials,
    /// The attempt itself broke (a panic); the next one comes as usual.
    Failed,
}

/// One attempt: reads the token, asks [`USAGE_URL`] and returns a snapshot only on success.
/// An expired token makes no request.
pub fn fetch_once(
    creds_path: &Path,
    http: &dyn Http,
    now_s: i64,
    now_ms: i64,
) -> (ApiState, Option<LimitSnapshot>) {
    let Ok(creds) = read_credentials(creds_path) else {
        return (ApiState::NoCredentials, None);
    };
    if creds.expires_at_ms.is_some_and(|at| at <= now_ms) {
        return (ApiState::Expired, None);
    }
    // Sized up front: a growing string would leave unzeroed copies behind.
    let mut authorization = Zeroizing::new(String::with_capacity("Bearer ".len() + creds.token.len()));
    authorization.push_str("Bearer ");
    authorization.push_str(&creds.token);
    let user_agent = format!("cerberus-usage/{}", env!("CARGO_PKG_VERSION"));
    let headers = [
        ("authorization", authorization.as_str()),
        ("anthropic-beta", "oauth-2025-04-20"),
        ("user-agent", user_agent.as_str()),
    ];
    match http.get_capped(USAGE_URL, &headers, MAX_BODY) {
        Ok((200, body)) => match body
            .as_deref()
            .and_then(|body| std::str::from_utf8(body).ok())
            .and_then(|text| parse_usage_response(text, now_s).ok())
        {
            Some(snapshot) => (ApiState::Ok, Some(snapshot)),
            None => (ApiState::FormatUnknown, None),
        },
        Ok((401, _)) => (ApiState::Expired, None),
        Ok((429, _)) => (ApiState::RateLimited, None),
        Ok(_) => (ApiState::Offline, None),
        Err(_) => (ApiState::Offline, None),
    }
}

/// Seconds between two requests: doubled by every HTTP 429 up to an hour, back to two minutes
/// after a success.
pub struct Backoff {
    interval_s: u64,
}

impl Backoff {
    pub fn new() -> Self {
        Self { interval_s: BASE_INTERVAL_S }
    }

    /// Continues with a stored wait, kept within its normal bounds.
    fn restored(interval_s: u64) -> Self {
        Self { interval_s: interval_s.clamp(BASE_INTERVAL_S, MAX_INTERVAL_S) }
    }

    pub fn on_result(&mut self, s: &ApiState) {
        match s {
            ApiState::RateLimited => self.interval_s = (self.interval_s * 2).min(MAX_INTERVAL_S),
            ApiState::Ok => self.interval_s = BASE_INTERVAL_S,
            _ => {}
        }
    }

    pub fn interval_s(&self) -> u64 {
        self.interval_s
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

fn window_json(w: &LimitWindow) -> Value {
    json!({
        "percent": w.percent,
        "resets_at": w.resets_at,
        "severity": match w.severity {
            LimitSeverity::Normal => "normal",
            LimitSeverity::Warning => "warning",
        },
        "updated_at": w.updated_at,
    })
}

fn window_from_json(v: &Value) -> Option<LimitWindow> {
    let percent = v.get("percent")?.as_f64()?;
    Some(LimitWindow {
        percent: percent.clamp(0.0, 100.0) as f32,
        resets_at: v.get("resets_at")?.as_i64()?,
        severity: match v.get("severity")?.as_str()? {
            "warning" => LimitSeverity::Warning,
            _ => LimitSeverity::Normal,
        },
        updated_at: v.get("updated_at")?.as_i64()?,
    })
}

/// Writes [`API_FILE`] into `dir`.
pub fn save_snapshot(dir: &Path, s: &LimitSnapshot) -> io::Result<()> {
    let scoped: Vec<Value> = s
        .scoped
        .iter()
        .map(|s| json!({ "model": s.model, "window": window_json(&s.window) }))
        .collect();
    let file = json!({
        "session": s.session.as_ref().map(window_json),
        "week": s.week.as_ref().map(window_json),
        "scoped": scoped,
    });
    write_atomic(&dir.join(API_FILE), file.to_string().as_bytes())
}

/// Reads [`API_FILE`] from `dir`. `None` when it is missing, garbage or holds no window.
pub fn load_snapshot(dir: &Path) -> Option<LimitSnapshot> {
    let path = dir.join(API_FILE);
    let bytes = retry_transient(|| std::fs::read(&path)).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    let session = value.get("session").and_then(window_from_json);
    let week = value.get("week").and_then(window_from_json);
    let scoped: Vec<ScopedWindow> = value
        .get("scoped")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some(ScopedWindow {
                model: entry.get("model")?.as_str()?.to_string(),
                window: window_from_json(entry.get("window")?)?,
            })
        })
        .collect();
    if session.is_none() && week.is_none() && scoped.is_empty() {
        return None;
    }
    Some(LimitSnapshot { source: LimitSource::Api, session, week, scoped })
}

/// Writes [`WAIT_FILE`] into `dir`. A failure only means a restart may ask sooner.
fn save_wait(dir: &Path, attempt_ms: i64, interval_s: u64) {
    let file = json!({ "last_attempt_ms": attempt_ms, "wait_s": interval_s });
    let _ = write_atomic(&dir.join(WAIT_FILE), file.to_string().as_bytes());
}

/// Last attempt (Unix milliseconds) and wait (seconds) from [`WAIT_FILE`]; `None` if there is none
/// or it is garbage.
fn load_wait(dir: &Path) -> Option<(i64, u64)> {
    let path = dir.join(WAIT_FILE);
    let bytes = retry_transient(|| std::fs::read(&path)).ok()?;
    let value: Value = serde_json::from_slice(&bytes).ok()?;
    Some((value.get("last_attempt_ms")?.as_i64()?, value.get("wait_s")?.as_u64()?))
}

/// What is left of a stored wait. A time in the future (the clock was set back) counts as now, so it
/// never blocks longer than one wait.
fn remaining(wait: Duration, attempt_ms: i64, now_ms: i64) -> Duration {
    let elapsed = u64::try_from(now_ms.saturating_sub(attempt_ms)).unwrap_or(0);
    wait.saturating_sub(Duration::from_millis(elapsed))
}

/// Waiting times of the poller. `base` is the wait that stands for [`Backoff`]'s two minutes,
/// `min` the shortest wait, `tick` how often the switch is looked at.
#[derive(Debug, Clone, Copy)]
pub struct PollTiming {
    pub base: Duration,
    pub min: Duration,
    pub tick: Duration,
}

impl Default for PollTiming {
    fn default() -> Self {
        Self {
            base: Duration::from_secs(BASE_INTERVAL_S),
            min: Duration::from_secs(120),
            tick: Duration::from_secs(2),
        }
    }
}

/// What the poller sends to the interface.
#[derive(Debug, Clone, PartialEq)]
pub enum LimitsEvent {
    Api(ApiState, Option<LimitSnapshot>),
}

/// Starts the thread that asks the endpoint while `enabled` is set, saves good answers into `dir`
/// and reports every attempt. It ends at the first report after the receiver is gone.
pub fn spawn_poller(
    enabled: Arc<AtomicBool>,
    creds: PathBuf,
    dir: PathBuf,
    http: Arc<dyn Http + Send + Sync>,
    timing: PollTiming,
    tx: Sender<LimitsEvent>,
    ctx: egui::Context,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut backoff = Backoff::new();
        let wait = |backoff: &Backoff| {
            (timing.base * backoff.interval_s() as u32 / BASE_INTERVAL_S as u32).max(timing.min)
        };
        // Kept while switched off, so that switching off and on again does not skip the wait.
        let mut due: Option<Instant> = None;
        if let Some((attempt_ms, interval_s)) = load_wait(&dir) {
            backoff = Backoff::restored(interval_s);
            let now_ms = chrono::Utc::now().timestamp_millis();
            due = Some(Instant::now() + remaining(wait(&backoff), attempt_ms, now_ms));
            if attempt_ms > now_ms {
                save_wait(&dir, now_ms, backoff.interval_s());
            }
        }
        loop {
            std::thread::sleep(timing.tick);
            if !enabled.load(Ordering::SeqCst) {
                continue;
            }
            if due.is_some_and(|at| Instant::now() < at) {
                continue;
            }
            let at = Instant::now();
            let now = chrono::Utc::now();
            // Also before the request, so a restart while it runs does not repeat it at once.
            save_wait(&dir, now.timestamp_millis(), backoff.interval_s());
            let (state, snapshot) = catch_sensitive(|| {
                fetch_once(&creds, &*http, now.timestamp(), now.timestamp_millis())
            })
            .unwrap_or((ApiState::Failed, None));
            backoff.on_result(&state);
            save_wait(&dir, now.timestamp_millis(), backoff.interval_s());
            due = Some(at + wait(&backoff));
            // Switched off while the request was under way: its answer is neither kept nor shown.
            if !enabled.load(Ordering::SeqCst) {
                continue;
            }
            if let Some(snapshot) = &snapshot {
                // The interface gets the values even when the file cannot be written.
                let _ = save_snapshot(&dir, snapshot);
            }
            if tx.send(LimitsEvent::Api(state, snapshot)).is_err() {
                break;
            }
            ctx.request_repaint();
        }
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{Receiver, channel};
    use std::thread::JoinHandle;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::analytics::{Http, NetError};
    use crate::limits::{LimitSeverity, LimitSource};

    const ACCESS: &str = "sk-ant-oat01-ACCESS-MARKER";
    const REFRESH: &str = "sk-ant-ort01-REFRESH-MARKER";
    const NOW_S: i64 = 1_790_000_000;
    const NOW_MS: i64 = NOW_S * 1000;

    #[derive(Debug, Clone)]
    struct Call {
        url: String,
        headers: Vec<(String, String)>,
    }

    impl Call {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str())
        }
    }

    /// Answers every request with the same reply. Only `get` is implemented, so the size limit of
    /// the default `get_capped` applies as it does for the real transport.
    struct Fake {
        reply: Result<(u16, String), NetError>,
        calls: Mutex<Vec<Call>>,
    }

    impl Fake {
        fn new(reply: Result<(u16, String), NetError>) -> Arc<Self> {
            Arc::new(Self { reply, calls: Mutex::new(Vec::new()) })
        }

        fn status(status: u16, body: &str) -> Arc<Self> {
            Self::new(Ok((status, body.to_string())))
        }

        fn ok() -> Arc<Self> {
            Self::status(200, &fixture("usage-both.json"))
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }
    }

    impl Http for Fake {
        fn get(&self, url: &str, headers: &[(&str, &str)]) -> Result<(u16, String), NetError> {
            self.calls.lock().unwrap().push(Call {
                url: url.to_string(),
                headers: headers.iter().map(|(n, v)| (n.to_string(), v.to_string())).collect(),
            });
            self.reply.clone()
        }
    }

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name))
            .unwrap()
    }

    fn creds_json(token: &str, expires_at_ms: i64) -> String {
        serde_json::json!({
            "claudeAiOauth": {
                "accessToken": token,
                "refreshToken": REFRESH,
                "expiresAt": expires_at_ms,
                "scopes": ["user:inference"],
                "subscriptionType": "max",
            }
        })
        .to_string()
    }

    /// A credentials file in its own temp folder; never the real one.
    fn creds_file(content: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".credentials.json");
        std::fs::write(&path, content).unwrap();
        (dir, path)
    }

    fn valid_creds() -> (tempfile::TempDir, PathBuf) {
        // Far in the future, also for the poller tests, which use the real clock.
        creds_file(&creds_json(ACCESS, 9_000_000_000_000))
    }

    // --- credentials ---------------------------------------------------------

    #[test]
    fn credentials_parse_only_needed_fields() {
        // A refresh token of the wrong type would break the read if it were deserialized.
        let (_dir, path) = creds_file(
            r#"{"claudeAiOauth":{"accessToken":"abc","refreshToken":{"not":"a string"},
                "expiresAt":1234,"subscriptionType":"max","extra":[1,2]},"other":true}"#,
        );
        let creds = read_credentials(&path).unwrap();
        assert_eq!(creds.token.as_str(), "abc");
        assert_eq!(creds.expires_at_ms, Some(1234));

        let (_dir, path) = creds_file(r#"{"claudeAiOauth":{"accessToken":"abc"}}"#);
        assert_eq!(read_credentials(&path).unwrap().expires_at_ms, None);
    }

    #[test]
    fn debug_and_errors_never_contain_tokens() {
        let (_dir, path) = valid_creds();
        let creds = read_credentials(&path).unwrap();
        assert_eq!(format!("{creds:?}"), "Credentials(..)");

        let mut shown = format!("{creds:?} {creds:#?}");
        for content in [
            format!(r#"{{"claudeAiOauth":{{"accessToken":"{ACCESS}\n","refreshToken":"{REFRESH}"}}}}"#),
            format!(r#"{{"claudeAiOauth":{{"accessToken":["{ACCESS}"],"refreshToken":"{REFRESH}"}}}}"#),
            format!(r#"{{"claudeAiOauth":{{"accessToken":"{ACCESS}","expiresAt":"{REFRESH}"}}}}"#),
            format!(r#"{{"claudeAiOauth":{{"accessToken":"{ACCESS}""#),
        ] {
            let (_dir, path) = creds_file(&content);
            shown.push_str(&format!("{:?}", read_credentials(&path).unwrap_err()));
        }
        for reply in [
            Err(NetError("offline".to_string())),
            Ok((200, format!("{ACCESS} {REFRESH}"))),
            Ok((401, ACCESS.to_string())),
        ] {
            let (state, snap) = fetch_once(&path, &*Fake::new(reply), NOW_S, NOW_MS);
            shown.push_str(&format!("{:?}", LimitsEvent::Api(state, snap)));
        }
        assert!(!shown.contains("MARKER"), "leaked: {shown}");
    }

    #[test]
    fn credentials_missing_wrong_type_and_empty_are_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_credentials(&dir.path().join("nope.json")).unwrap_err(), CredError::Missing);
        // A folder where the file should be cannot be read.
        assert_eq!(read_credentials(dir.path()).unwrap_err(), CredError::Unreadable);

        for (content, expected) in [
            ("", CredError::Unreadable),
            ("not json", CredError::Unreadable),
            ("[]", CredError::Unreadable),
            (r#"{"claudeAiOauth":5}"#, CredError::Unreadable),
            (r#"{"claudeAiOauth":{"accessToken":5}}"#, CredError::Unreadable),
            (r#"{}"#, CredError::NoToken),
            (r#"{"claudeAiOauth":null}"#, CredError::NoToken),
            (r#"{"claudeAiOauth":{}}"#, CredError::NoToken),
            (r#"{"claudeAiOauth":{"accessToken":""}}"#, CredError::NoToken),
        ] {
            let (_dir, path) = creds_file(content);
            assert_eq!(read_credentials(&path).unwrap_err(), expected, "{content}");
            let http = Fake::ok();
            assert_eq!(fetch_once(&path, &*http, NOW_S, NOW_MS), (ApiState::NoCredentials, None));
            assert!(http.calls().is_empty(), "{content}");
        }
    }

    /// Also where the parser would skip the bytes without looking at them.
    #[test]
    fn a_credentials_file_that_is_not_utf8_is_unreadable() {
        let (_dir, path) = creds_file("");
        let content = b"{\"claudeAiOauth\":{\"accessToken\":\"abc\",\"refreshToken\":\"\xff\"}}";
        std::fs::write(&path, content).unwrap();
        assert_eq!(read_credentials(&path).unwrap_err(), CredError::Unreadable);
    }

    #[test]
    fn token_with_control_characters_is_rejected() {
        for token in ["abc\r\nX-Evil: 1", "abc\u{0}", "a b", "abc\u{e4}"] {
            let (_dir, path) = creds_file(&creds_json(token, NOW_MS + 1000));
            assert_eq!(read_credentials(&path).unwrap_err(), CredError::BadToken, "{token:?}");
            let http = Fake::ok();
            assert_eq!(fetch_once(&path, &*http, NOW_S, NOW_MS), (ApiState::NoCredentials, None));
            assert!(http.calls().is_empty());
        }
    }

    // --- fetch_once ----------------------------------------------------------

    #[test]
    fn expired_token_makes_no_request() {
        for expires in [NOW_MS - 1, NOW_MS] {
            let content = creds_json(ACCESS, expires);
            let (_dir, path) = creds_file(&content);
            let http = Fake::ok();
            assert_eq!(fetch_once(&path, &*http, NOW_S, NOW_MS), (ApiState::Expired, None));
            assert!(http.calls().is_empty());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), content, "file must not be touched");
        }
    }

    #[test]
    fn status_mapping() {
        let (_dir, path) = valid_creds();
        let run = |http: Arc<Fake>| fetch_once(&path, &*http, NOW_S, NOW_MS);

        let (state, snap) = run(Fake::ok());
        assert_eq!(state, ApiState::Ok);
        let snap = snap.unwrap();
        assert_eq!(snap.source, LimitSource::Api);
        assert_eq!(snap.session.unwrap().updated_at, NOW_S);
        assert_eq!(snap.week.unwrap().updated_at, NOW_S);

        assert_eq!(run(Fake::status(401, "")), (ApiState::Expired, None));
        assert_eq!(run(Fake::status(429, "")), (ApiState::RateLimited, None));
        for body in [fixture("usage-unknown.json").as_str(), "<html>hi</html>", ""] {
            assert_eq!(run(Fake::status(200, body)), (ApiState::FormatUnknown, None), "{body:?}");
        }
        assert_eq!(run(Fake::new(Err(NetError("down".to_string())))), (ApiState::Offline, None));
        for status in [500, 302, 403] {
            assert_eq!(run(Fake::status(status, &fixture("usage-both.json"))), (ApiState::Offline, None));
        }
        // Valid JSON, but over the size limit.
        let huge = format!("{}{}", fixture("usage-both.json"), " ".repeat(1024 * 1024));
        assert_eq!(run(Fake::status(200, &huge)), (ApiState::FormatUnknown, None));
    }

    #[test]
    fn sends_exact_url_headers_and_token_once() {
        let (_dir, path) = valid_creds();
        let before = std::fs::read(&path).unwrap();
        let http = Fake::ok();
        fetch_once(&path, &*http, NOW_S, NOW_MS);
        let calls = http.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].url, USAGE_URL);
        assert_eq!(calls[0].header("authorization"), Some(format!("Bearer {ACCESS}").as_str()));
        assert_eq!(calls[0].header("anthropic-beta"), Some("oauth-2025-04-20"));
        assert_eq!(
            calls[0].header("user-agent"),
            Some(format!("cerberus-usage/{}", env!("CARGO_PKG_VERSION")).as_str())
        );
        assert_eq!(calls[0].headers.len(), 3);
        assert_eq!(std::fs::read(&path).unwrap(), before, "file must not be touched");
    }

    #[test]
    fn url_constant_is_exact_https() {
        assert_eq!(USAGE_URL, "https://api.anthropic.com/api/oauth/usage");
    }

    // --- backoff ---------------------------------------------------------------

    #[test]
    fn backoff() {
        let mut b = Backoff::new();
        assert_eq!(b.interval_s(), 120);
        b.on_result(&ApiState::RateLimited);
        b.on_result(&ApiState::RateLimited);
        assert_eq!(b.interval_s(), 480);
        for state in [ApiState::Offline, ApiState::Expired, ApiState::FormatUnknown, ApiState::NoCredentials] {
            b.on_result(&state);
            assert_eq!(b.interval_s(), 480, "{state:?}");
        }
        for _ in 0..100 {
            b.on_result(&ApiState::RateLimited);
            assert!(b.interval_s() <= 3600 && b.interval_s() >= 120);
        }
        assert_eq!(b.interval_s(), 3600);
        b.on_result(&ApiState::Ok);
        assert_eq!(b.interval_s(), 120);
    }

    #[test]
    fn production_timing() {
        let t = PollTiming::default();
        assert_eq!(
            (t.base, t.min, t.tick),
            (Duration::from_secs(120), Duration::from_secs(120), Duration::from_secs(2))
        );
    }

    // --- snapshot file ---------------------------------------------------------

    #[test]
    fn snapshot_roundtrip_garbage_is_none_and_file_has_no_token() {
        let (_creds_dir, path) = valid_creds();
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_snapshot(dir.path()), None);

        let (_, snap) = fetch_once(&path, &*Fake::ok(), NOW_S, NOW_MS);
        let snap = snap.unwrap();
        assert_eq!(snap.week.unwrap().severity, LimitSeverity::Warning);
        assert_eq!(snap.scoped.len(), 1);
        save_snapshot(dir.path(), &snap).unwrap();
        assert_eq!(load_snapshot(dir.path()), Some(snap.clone()));

        let raw = std::fs::read(dir.path().join(API_FILE)).unwrap();
        let raw = String::from_utf8(raw).unwrap();
        assert!(!raw.contains("MARKER") && !raw.contains("sk-ant") && !raw.contains("Bearer"), "{raw}");

        let week_only = LimitSnapshot { session: None, scoped: Vec::new(), ..snap };
        save_snapshot(dir.path(), &week_only).unwrap();
        assert_eq!(load_snapshot(dir.path()), Some(week_only));

        for garbage in ["", "{", "[]", "{}", r#"{"session":{"percent":"1"},"week":null,"scoped":[]}"#] {
            std::fs::write(dir.path().join(API_FILE), garbage).unwrap();
            assert_eq!(load_snapshot(dir.path()), None, "{garbage:?}");
        }
    }

    // --- poller ----------------------------------------------------------------

    struct Poller {
        enabled: Arc<AtomicBool>,
        rx: Receiver<LimitsEvent>,
        handle: JoinHandle<()>,
        dir: tempfile::TempDir,
    }

    impl Poller {
        fn start(on: bool, creds: PathBuf, http: Arc<Fake>, base_ms: u64, min_ms: u64) -> Self {
            let enabled = Arc::new(AtomicBool::new(on));
            let dir = tempfile::tempdir().unwrap();
            let (tx, rx) = channel();
            let timing = PollTiming {
                base: Duration::from_millis(base_ms),
                min: Duration::from_millis(min_ms),
                tick: Duration::from_millis(2),
            };
            let handle = spawn_poller(
                enabled.clone(),
                creds,
                dir.path().to_path_buf(),
                http,
                timing,
                tx,
                egui::Context::default(),
            );
            Self { enabled, rx, handle, dir }
        }

        fn next(&self) -> LimitsEvent {
            self.rx.recv_timeout(Duration::from_secs(5)).expect("an event")
        }

        /// The thread ends at the first send after the receiver is gone.
        fn stop(self) {
            drop(self.rx);
            self.enabled.store(true, Ordering::SeqCst);
            self.handle.join().unwrap();
        }
    }

    #[test]
    fn poller_idle_while_disabled() {
        let (_c, path) = valid_creds();
        let http = Fake::ok();
        let p = Poller::start(false, path, http.clone(), 10, 5);
        std::thread::sleep(Duration::from_millis(80));
        assert!(p.rx.try_recv().is_err());
        assert!(http.calls().is_empty());
        p.stop();
    }

    #[test]
    fn poller_requests_after_enable() {
        let (_c, path) = valid_creds();
        let http = Fake::ok();
        let p = Poller::start(false, path, http.clone(), 10, 5);
        p.enabled.store(true, Ordering::SeqCst);
        let LimitsEvent::Api(state, snap) = p.next();
        assert_eq!(state, ApiState::Ok);
        assert_eq!(load_snapshot(p.dir.path()), snap, "an Ok result is saved");
        assert!(!http.calls().is_empty());
        p.stop();
    }

    #[test]
    fn poller_does_not_save_a_failed_result() {
        let (_c, path) = valid_creds();
        let p = Poller::start(true, path, Fake::status(500, ""), 10, 5);
        assert_eq!(p.next(), LimitsEvent::Api(ApiState::Offline, None));
        assert!(!p.dir.path().join(API_FILE).exists());
        p.stop();
    }

    #[test]
    fn poller_never_polls_faster_than_the_minimum() {
        let (_c, path) = valid_creds();
        let http = Fake::ok();
        let started = Instant::now();
        let p = Poller::start(true, path, http.clone(), 1, 60);
        p.next();
        p.next();
        p.next();
        assert!(started.elapsed() >= Duration::from_millis(120));
        p.stop();
    }

    #[test]
    fn poller_backs_off_when_rate_limited() {
        let (_c, path) = valid_creds();
        let started = Instant::now();
        let p = Poller::start(true, path, Fake::status(429, ""), 30, 1);
        p.next();
        p.next();
        p.next();
        // Waits of 2 x and 4 x the base.
        assert!(started.elapsed() >= Duration::from_millis(180));
        p.stop();
    }

    #[test]
    fn disabling_stops_requests() {
        let (_c, path) = valid_creds();
        let http = Fake::ok();
        let p = Poller::start(true, path, http.clone(), 10, 5);
        p.next();
        p.next();
        p.enabled.store(false, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
        let count = http.calls().len();
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(http.calls().len(), count);
        p.stop();
    }

    /// Clears the switch while the first request is under way, as a user would.
    struct SwitchOffInFlight {
        enabled: Arc<AtomicBool>,
        status: u16,
        calls: Mutex<Vec<Instant>>,
    }

    impl Http for SwitchOffInFlight {
        fn get(&self, _url: &str, _headers: &[(&str, &str)]) -> Result<(u16, String), NetError> {
            unreachable!("only get_capped is used")
        }

        fn get_capped(
            &self,
            _url: &str,
            _headers: &[(&str, &str)],
            _max: usize,
        ) -> Result<(u16, Option<Vec<u8>>), NetError> {
            let mut calls = self.calls.lock().unwrap();
            calls.push(Instant::now());
            if calls.len() == 1 {
                self.enabled.store(false, Ordering::SeqCst);
            }
            Ok((self.status, Some(fixture("usage-both.json").into_bytes())))
        }
    }

    #[test]
    fn switched_off_in_flight_saves_and_sends_nothing_but_backs_off() {
        for status in [200, 429] {
            let (_c, path) = valid_creds();
            let dir = tempfile::tempdir().unwrap();
            let enabled = Arc::new(AtomicBool::new(true));
            let http = Arc::new(SwitchOffInFlight { enabled: enabled.clone(), status, calls: Mutex::new(Vec::new()) });
            let (tx, rx) = channel();
            let timing = PollTiming {
                base: Duration::from_millis(100),
                min: Duration::from_millis(1),
                tick: Duration::from_millis(2),
            };
            // Taken before the poller can start its first wait. Measuring from the first HTTP call
            // would be wrong: the wait starts earlier, before the credentials are read.
            let started = Instant::now();
            let handle = spawn_poller(
                enabled.clone(),
                path,
                dir.path().to_path_buf(),
                http.clone(),
                timing,
                tx,
                egui::Context::default(),
            );
            // The silence only counts once the request has been made.
            while http.calls.lock().unwrap().is_empty() {
                assert!(started.elapsed() < Duration::from_secs(5), "{status}: no first request");
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(rx.recv_timeout(Duration::from_millis(60)).is_err(), "{status}: no event");
            assert!(!dir.path().join(API_FILE).exists(), "{status}: nothing saved");
            assert_eq!(http.calls.lock().unwrap().len(), 1);
            enabled.store(true, Ordering::SeqCst);
            rx.recv_timeout(Duration::from_secs(5)).expect("an event once switched on again");
            let calls = http.calls.lock().unwrap().clone();
            let wait = if status == 429 { 200 } else { 100 };
            assert!(calls[1] - started >= Duration::from_millis(wait), "{status}: the wait is kept");
            drop(rx);
            handle.join().unwrap();
        }
    }

    #[test]
    fn a_float_expiry_is_still_a_login() {
        let (_dir, path) =
            creds_file(r#"{"claudeAiOauth":{"accessToken":"abc","expiresAt":1.79e12}}"#);
        assert_eq!(read_credentials(&path).unwrap().expires_at_ms, Some(1_790_000_000_000));
    }

    /// The wording of an error is never a signal: it changes with the language.
    #[test]
    fn oversize_is_not_recognised_by_its_wording() {
        let (_dir, path) = valid_creds();
        let http = Fake::new(Err(NetError(crate::i18n::tr("net.too_large"))));
        assert_eq!(fetch_once(&path, &*http, NOW_S, NOW_MS), (ApiState::Offline, None));
    }

    #[test]
    fn a_restart_does_not_skip_the_wait() {
        let (_c, path) = valid_creds();
        let dir = tempfile::tempdir().unwrap();
        let http = Fake::status(429, "");
        for _ in 0..2 {
            let (tx, rx) = channel();
            let timing = PollTiming {
                base: Duration::from_secs(60),
                min: Duration::from_secs(30),
                tick: Duration::from_millis(2),
            };
            let enabled = Arc::new(AtomicBool::new(true));
            let handle = spawn_poller(
                enabled.clone(),
                path.clone(),
                dir.path().to_path_buf(),
                http.clone(),
                timing,
                tx,
                egui::Context::default(),
            );
            let _ = rx.recv_timeout(Duration::from_millis(300));
            drop(rx);
            drop(handle);
        }
        assert_eq!(http.calls().len(), 1);
        // The backoff is kept too, and nothing but the two numbers is written.
        let (_, interval_s) = load_wait(dir.path()).unwrap();
        assert_eq!(interval_s, 240);
        let raw = std::fs::read_to_string(dir.path().join(WAIT_FILE)).unwrap();
        assert!(!raw.contains("MARKER") && !raw.contains("Bearer"), "{raw}");
    }

    #[test]
    fn a_stored_wait_never_blocks_longer_than_an_hour() {
        let hour = Duration::from_secs(3600);
        assert_eq!(Backoff::restored(u64::MAX).interval_s(), 3600);
        assert_eq!(Backoff::restored(0).interval_s(), 120);
        assert_eq!(remaining(hour, NOW_MS, NOW_MS), hour);
        assert_eq!(remaining(hour, NOW_MS - 1_000, NOW_MS), Duration::from_secs(3599));
        assert_eq!(remaining(hour, NOW_MS - 3_600_000, NOW_MS), Duration::ZERO);
        for future in [NOW_MS + 1, NOW_MS + 86_400_000_000, i64::MAX] {
            assert_eq!(remaining(hour, future, NOW_MS), hour, "{future}");
        }
        assert_eq!(remaining(hour, i64::MIN, NOW_MS), Duration::ZERO);
    }

    #[test]
    fn garbage_and_a_time_in_the_future_in_the_wait_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load_wait(dir.path()), None);
        for garbage in ["", "{", "[]", "{}", r#"{"last_attempt_ms":"1","wait_s":300}"#, r#"{"last_attempt_ms":1,"wait_s":-1}"#] {
            std::fs::write(dir.path().join(WAIT_FILE), garbage).unwrap();
            assert_eq!(load_wait(dir.path()), None, "{garbage:?}");
        }
        // With a time far ahead the poller waits once, and pulls the stored time back to now.
        save_wait(dir.path(), i64::MAX, 300);
        let (_c, path) = valid_creds();
        let (tx, rx) = channel();
        let timing = PollTiming {
            base: Duration::from_millis(100),
            min: Duration::from_millis(1),
            tick: Duration::from_millis(2),
        };
        let handle = spawn_poller(
            Arc::new(AtomicBool::new(true)),
            path,
            dir.path().to_path_buf(),
            Fake::ok(),
            timing,
            tx,
            egui::Context::default(),
        );
        rx.recv_timeout(Duration::from_secs(5)).expect("not blocked by the future time");
        assert!(load_wait(dir.path()).unwrap().0 <= chrono::Utc::now().timestamp_millis());
        drop(rx);
        handle.join().unwrap();
    }

    struct Panics(Mutex<u32>);

    impl Http for Panics {
        fn get(&self, _url: &str, headers: &[(&str, &str)]) -> Result<(u16, String), NetError> {
            *self.0.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            panic!("boom {headers:?}");
        }
    }

    #[test]
    fn a_panic_does_not_end_the_poller() {
        let (_c, path) = valid_creds();
        let dir = tempfile::tempdir().unwrap();
        let (tx, rx) = channel();
        let timing = PollTiming {
            base: Duration::from_millis(5),
            min: Duration::from_millis(1),
            tick: Duration::from_millis(2),
        };
        let enabled = Arc::new(AtomicBool::new(true));
        let handle = spawn_poller(
            enabled,
            path,
            dir.path().to_path_buf(),
            Arc::new(Panics(Mutex::new(0))),
            timing,
            tx,
            egui::Context::default(),
        );
        for _ in 0..2 {
            let event = rx.recv_timeout(Duration::from_secs(5)).expect("an event after a panic");
            assert_eq!(event, LimitsEvent::Api(ApiState::Failed, None));
        }
        drop(rx);
        handle.join().unwrap();
    }

    #[test]
    fn credentials_reread_every_poll() {
        let (_c, path) = valid_creds();
        let http = Fake::ok();
        let p = Poller::start(true, path.clone(), http.clone(), 10, 5);
        p.next();
        std::fs::write(&path, creds_json("second-token", 9_000_000_000_000)).unwrap();
        let used = |token: &str| {
            let want = format!("Bearer {token}");
            http.calls().iter().any(|c| c.header("authorization") == Some(want.as_str()))
        };
        assert!(used(ACCESS));
        let deadline = Instant::now() + Duration::from_secs(5);
        while !used("second-token") {
            assert!(Instant::now() < deadline, "the new token was never used");
            p.next();
        }
        p.stop();
    }
}
