use super::*;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::analytics::NetError;

#[derive(Default)]
struct FakeHttp {
    answers: Mutex<VecDeque<Result<(u16, String), NetError>>>,
    urls: Mutex<Vec<String>>,
}

impl Http for FakeHttp {
    fn get(&self, url: &str, _: &[(&str, &str)]) -> Result<(u16, String), NetError> {
        self.urls.lock().unwrap().push(url.to_string());
        self.answers.lock().unwrap().pop_front().unwrap_or_else(|| Err(NetError("none".into())))
    }
}

struct FakeCli {
    version: Mutex<Option<&'static str>>,
    stamp: Mutex<Option<u64>>,
    updates: AtomicUsize,
}

impl Cli for FakeCli {
    fn stamp(&self) -> Option<(SystemTime, u64)> {
        self.stamp.lock().unwrap().map(|n| (SystemTime::UNIX_EPOCH, n))
    }
    fn version(&self) -> Option<String> {
        self.version.lock().unwrap().map(str::to_string)
    }
    fn start_update(&self) -> io::Result<UpdateWait> {
        self.updates.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(|| Some(0)))
    }
    fn open_terminal(&self) -> io::Result<()> {
        Ok(())
    }
}

struct Setup {
    checker: Checker,
    http: Arc<FakeHttp>,
    cli: Arc<FakeCli>,
    settings: PathBuf,
    _dir: tempfile::TempDir,
}

fn setup(answers: Vec<Result<(u16, String), NetError>>) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let settings = dir.path().join("settings.json");
    let http = Arc::new(FakeHttp { answers: Mutex::new(answers.into()), ..FakeHttp::default() });
    let cli = Arc::new(FakeCli {
        version: Mutex::new(Some("2.1.356 (Claude Code)\n")),
        stamp: Mutex::new(Some(1)),
        updates: AtomicUsize::new(0),
    });
    let checker = Checker::new(http.clone(), cli.clone(), Some(settings.clone()), None);
    Setup { checker, http, cli, settings, _dir: dir }
}

fn ok(body: &str) -> Result<(u16, String), NetError> {
    Ok((200, body.to_string()))
}

fn tick(s: &mut Setup, now: Instant) -> Vec<ClaudeEvent> {
    let mut events = Vec::new();
    s.checker.tick(now, &mut |e| events.push(e));
    events
}

fn state(events: &[ClaudeEvent]) -> ClaudeState {
    events
        .iter()
        .rev()
        .find_map(|e| if let ClaudeEvent::State(s) = e { Some(s.clone()) } else { None })
        .expect("a state")
}

fn v(text: &str) -> Version {
    Version::parse(text).unwrap()
}

#[test]
fn only_a_plain_version_is_taken_from_the_feed() {
    assert_eq!(parse_feed(b"2.1.358\n"), Some(v("2.1.358")));
    for bad in [&b"<!DOCTYPE html>"[..], b"2.1.358-beta", b"2.1.358+x", b"v2.1.358", b"", b"\xff"] {
        assert_eq!(parse_feed(bad), None, "{bad:?}");
    }
    assert_eq!(parse_feed(&vec![b'1'; 100_000]), None);
    assert_eq!(parse_installed("2.1.356 (Claude Code)\n"), Some(v("2.1.356")));
    assert_eq!(parse_installed("error: no"), None);
}

#[test]
fn the_channel_comes_from_claudes_settings() {
    assert_eq!(channel(Some(r#"{"autoUpdatesChannel":"stable"}"#)), Channel::Stable);
    for other in [None, Some("{}"), Some(r#"{"autoUpdatesChannel":"nightly"}"#), Some("not json")] {
        assert_eq!(channel(other), Channel::Latest, "{other:?}");
    }
}

#[test]
fn a_newer_version_is_offered_and_logged() {
    let mut s = setup(vec![ok("2.1.358")]);
    let events = tick(&mut s, Instant::now());
    assert_eq!(state(&events).check, Check::Available(v("2.1.358")));
    assert!(events.contains(&ClaudeEvent::Checked { installed: v("2.1.356"), latest: v("2.1.358"), channel: Channel::Latest }));
    assert_eq!(s.http.urls.lock().unwrap()[0], "https://downloads.claude.ai/claude-code-releases/latest");
}

#[test]
fn the_same_or_an_older_offer_is_current() {
    for offered in ["2.1.356", "2.1.352"] {
        let mut s = setup(vec![ok(offered)]);
        assert_eq!(state(&tick(&mut s, Instant::now())).check, Check::Current, "{offered}");
    }
}

#[test]
fn a_failed_check_is_unknown_and_tried_again_after_an_hour() {
    for (answer, why) in [
        (Err(NetError("x".into())), Fail::Offline),
        (Ok((503, String::new())), Fail::Status(503)),
        (ok("<html>"), Fail::Answer),
    ] {
        let mut s = setup(vec![answer, ok("2.1.358")]);
        let start = Instant::now();
        let events = tick(&mut s, start);
        assert_eq!(state(&events).check, Check::Unknown(why));
        assert!(events.contains(&ClaudeEvent::CheckFailed(why)));
        assert!(tick(&mut s, start + RETRY_AFTER_FAILURE - Duration::from_secs(1)).is_empty());
        assert_eq!(state(&tick(&mut s, start + RETRY_AFTER_FAILURE)).check, Check::Available(v("2.1.358")));
    }
}

#[test]
fn after_a_success_the_next_check_waits_four_hours() {
    let mut s = setup(vec![ok("2.1.356"), ok("2.1.358")]);
    let start = Instant::now();
    tick(&mut s, start);
    tick(&mut s, start + CHECK_INTERVAL - Duration::from_secs(1));
    assert_eq!(s.http.urls.lock().unwrap().len(), 1);
    assert_eq!(state(&tick(&mut s, start + CHECK_INTERVAL)).check, Check::Available(v("2.1.358")));
}

#[test]
fn switched_off_or_unreadable_settings_send_nothing() {
    for content in [r#"{"check_claude_updates":false}"#, "{broken"] {
        let mut s = setup(vec![ok("2.1.358")]);
        std::fs::write(&s.settings, content).unwrap();
        let got = state(&tick(&mut s, Instant::now()));
        assert_eq!((got.check, got.installed), (Check::Off, Some(v("2.1.356"))), "{content}");
        assert!(s.http.urls.lock().unwrap().is_empty(), "{content}");
    }
}

#[test]
fn switching_on_again_checks_at_once() {
    let mut s = setup(vec![ok("2.1.358")]);
    std::fs::write(&s.settings, r#"{"check_claude_updates":false}"#).unwrap();
    let now = Instant::now();
    tick(&mut s, now);
    std::fs::write(&s.settings, "{}").unwrap();
    assert_eq!(state(&tick(&mut s, now)).check, Check::Available(v("2.1.358")));
}

#[test]
fn a_changed_program_file_is_read_again() {
    let mut s = setup(vec![ok("2.1.358")]);
    let now = Instant::now();
    tick(&mut s, now);
    *s.cli.version.lock().unwrap() = Some("2.1.358 (Claude Code)");
    *s.cli.stamp.lock().unwrap() = Some(2);
    assert_eq!(state(&tick(&mut s, now)).check, Check::Current);
}

#[test]
fn a_missing_program_offers_nothing_and_asks_nobody() {
    let mut s = setup(vec![ok("2.1.358")]);
    *s.cli.stamp.lock().unwrap() = None;
    let got = state(&tick(&mut s, Instant::now()));
    assert!(!got.present);
    assert!(s.http.urls.lock().unwrap().is_empty());
    assert!(s.checker.start_update(&mut |_| {}).is_none());
}

#[test]
fn a_silent_program_is_unknown() {
    let mut s = setup(vec![ok("2.1.358")]);
    *s.cli.version.lock().unwrap() = None;
    assert_eq!(state(&tick(&mut s, Instant::now())).check, Check::Unknown(Fail::Version));
}

#[test]
fn one_update_at_a_time_and_a_new_check_afterwards() {
    let mut s = setup(vec![ok("2.1.358"), ok("2.1.358")]);
    let now = Instant::now();
    tick(&mut s, now);
    let mut events = Vec::new();
    assert!(s.checker.start_update(&mut |e| events.push(e)).is_some());
    assert!(s.checker.start_update(&mut |e| events.push(e)).is_none());
    assert_eq!(s.cli.updates.load(Ordering::SeqCst), 1);
    assert!(events.contains(&ClaudeEvent::UpdateStarted));
    assert!(state(&events).updating);
    assert!(tick(&mut s, now).is_empty(), "the file is not read while it is replaced");

    *s.cli.version.lock().unwrap() = Some("2.1.358");
    events.clear();
    s.checker.update_finished(Some(0), now, &mut |e| events.push(e));
    assert!(events.contains(&ClaudeEvent::UpdateDone { exit: Some(0), installed: Some(v("2.1.358")) }));
    let got = state(&events);
    assert_eq!((got.check, got.updating), (Check::Current, false));
    assert_eq!(s.http.urls.lock().unwrap().len(), 2);
}

#[test]
fn a_byte_order_mark_does_not_change_the_channel() {
    assert_eq!(channel(Some("\u{feff}{\"autoUpdatesChannel\":\"stable\"}")), Channel::Stable);
}

#[test]
fn an_unread_version_after_a_change_is_tried_again_after_an_hour() {
    let mut s = setup(vec![ok("2.1.358")]);
    let start = Instant::now();
    tick(&mut s, start);
    *s.cli.version.lock().unwrap() = None;
    *s.cli.stamp.lock().unwrap() = Some(2);
    assert_eq!(state(&tick(&mut s, start)).check, Check::Unknown(Fail::Version));
    *s.cli.version.lock().unwrap() = Some("2.1.358");
    assert!(tick(&mut s, start + RETRY_AFTER_FAILURE - Duration::from_secs(1)).is_empty());
    assert_eq!(state(&tick(&mut s, start + RETRY_AFTER_FAILURE)).check, Check::Current);
}
