//! Last-resort reporting: a message box when the window cannot start, and a small append-only
//! `crash.log` for panics. Everything here is best effort and must never panic itself.
//!
//! The panic text is cut short and any `sk-ant-` token is blanked, so even an unexpected key in a
//! panic message would not reach the file.

use std::any::Any;
use std::cell::Cell;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};
use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};

use crate::i18n::tr_args_or;

/// When the log grows beyond this it is started afresh (the file stays small).
const MAX_LOG_BYTES: u64 = 64 * 1024;
/// Longest message kept per entry.
const MAX_MESSAGE_CHARS: usize = 400;

/// What the boxes say when the language state gives no text (poisoned, locked by the panicking
/// thread, or a broken language file). A test keeps them equal to the built-in English texts.
const STARTUP_BOX_FALLBACK: &str = "Cerberus Usage could not open the window.\n\n{error}\n\nAn entry was written to crash.log in the data folder.";
const PANIC_BOX_FALLBACK: &str = "Cerberus Usage ran into an error and will close.\n\nDetails are in crash.log in the data folder.";

/// Text of the box shown when the window cannot start. Never blocks on the language state.
fn startup_box_text(error: &str) -> String {
    tr_args_or("crash.box.startup", STARTUP_BOX_FALLBACK, &[("error", &scrub(error))])
}

/// Text of the box shown for a panic on the main thread. Never blocks on the language state.
fn panic_box_text() -> String {
    tr_args_or("crash.box.panic", PANIC_BOX_FALLBACK, &[])
}

/// `crash.log` in the data folder; `None` when there is no data folder (no guessing a folder).
pub fn log_path() -> Option<PathBuf> {
    crate::data_dir::data_dir().map(|d| d.join("crash.log"))
}

/// Cuts the text short and blanks anything that looks like an Anthropic key.
pub fn scrub(message: &str) -> String {
    let mut out = String::new();
    let mut rest = message;
    while let Some(i) = rest.find("sk-ant-") {
        out.push_str(&rest[..i]);
        out.push_str("sk-ant-<removed>");
        let after = &rest[i + "sk-ant-".len()..];
        let end = after.find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ')')).unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out.chars().take(MAX_MESSAGE_CHARS).collect()
}

/// One log entry: time, location, message.
pub fn format_entry(time: DateTime<Local>, location: Option<(&str, u32)>, message: &str) -> String {
    let place = match location {
        Some((file, line)) => format!("{file}:{line}"),
        None => "unknown".to_string(),
    };
    format!("{} {} {}\n", time.format("%Y-%m-%d %H:%M:%S"), place, scrub(message).replace('\n', " "))
}

/// Appends an entry; the file is restarted when it is too big. Errors are returned, never raised.
pub fn append_entry(path: &Path, entry: &str) -> std::io::Result<()> {
    append_capped(path, entry, MAX_LOG_BYTES)
}

/// Appends to a log that is started afresh once it is larger than `max` bytes.
pub(crate) fn append_capped(path: &Path, entry: &str, max: u64) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let too_big = std::fs::metadata(path).is_ok_and(|m| m.len() > max);
    let mut file = std::fs::OpenOptions::new().create(true).append(!too_big).write(true).truncate(too_big).open(path)?;
    file.write_all(entry.as_bytes())
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

/// Modal error box (works without a window; the app has no console).
pub fn show_error_box(text: &str) {
    let text = wide(text);
    let title = wide("Cerberus Usage");
    // SAFETY: both strings are valid NUL-terminated UTF-16; no owner window.
    unsafe {
        MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

/// Logs the failure to `crash.log` (best effort) and tells the user.
pub fn report_startup_failure(error: &dyn std::fmt::Display) {
    // The log is for support and stays in one language.
    let message = format!("Window could not be started: {error}");
    if let Some(path) = log_path() {
        let _ = append_entry(&path, &format_entry(Local::now(), None, &message));
    }
    show_error_box(&startup_box_text(&error.to_string()));
}

thread_local! {
    /// Set while this thread handles data that must not reach a log, see [`catch_sensitive`].
    static SENSITIVE: Cell<bool> = const { Cell::new(false) };
}

/// Stands in for the message of a panic inside [`catch_sensitive`].
const WITHHELD: &str = "panic in a background request, message withheld";

/// Runs `f` and returns `None` if it panics. While it runs, the panic hook logs only the place of a
/// panic, never its message: that could quote a token or a server's answer.
pub fn catch_sensitive<R>(f: impl FnOnce() -> R) -> Option<R> {
    let before = SENSITIVE.replace(true);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    SENSITIVE.set(before);
    result.ok()
}

/// What the hook writes for a panic, and whether the message may also go to the previous hook.
fn panic_message(payload: &(dyn Any + Send)) -> (String, bool) {
    if SENSITIVE.get() {
        return (WITHHELD.to_string(), false);
    }
    let message = match payload.downcast_ref::<&str>() {
        Some(s) => (*s).to_string(),
        None => payload.downcast_ref::<String>().cloned().unwrap_or_else(|| "(no text)".to_string()),
    };
    (message, true)
}

/// Writes every panic to `crash.log`. A panic on the main (UI) thread also shows a message box,
/// because the window is gone right after. The previous hook (stderr output in debug builds) still runs.
pub fn install_panic_hook() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let (message, forward) = panic_message(info.payload());
        // Nothing in here may panic, or the process aborts without a trace.
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let location = info.location().map(|l| (l.file(), l.line()));
            if let Some(path) = log_path() {
                let _ = append_entry(&path, &format_entry(Local::now(), location, &message));
            }
            if std::thread::current().name() == Some("main") {
                show_error_box(&panic_box_text());
            }
        }));
        // The previous hook prints the message.
        if forward {
            previous(info);
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn entry_has_time_location_and_message_on_one_line() {
        let t = Local.with_ymd_and_hms(2026, 11, 5, 14, 30, 5).unwrap();
        let e = format_entry(t, Some(("src/ui.rs", 42)), "boom\nsecond line");
        assert_eq!(e, "2026-11-05 14:30:05 src/ui.rs:42 boom second line\n");
        assert!(format_entry(t, None, "x").contains("unknown"));
    }

    #[test]
    fn keys_are_blanked_and_long_messages_cut() {
        let fake = "sk-ant-api03-NICHTECHT-1234";
        let out = scrub(&format!("failed with {fake} in header, and sk-ant-admin01-ALSONOT end"));
        assert!(!out.contains("NICHTECHT") && !out.contains("ALSONOT") && !out.contains("1234"), "{out}");
        assert!(out.contains("sk-ant-<removed>") && out.contains("end"), "{out}");
        assert_eq!(scrub(&"a".repeat(5000)).chars().count(), MAX_MESSAGE_CHARS);
    }

    #[test]
    fn log_is_append_only_and_restarted_when_too_big() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("crash.log");
        append_entry(&path, "one\n").unwrap();
        append_entry(&path, "two\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "one\ntwo\n");

        std::fs::write(&path, vec![b'x'; (MAX_LOG_BYTES + 1) as usize]).unwrap();
        append_entry(&path, "fresh\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fresh\n");
    }

    #[test]
    fn a_panic_around_the_token_is_logged_without_its_message() {
        let payload: Box<dyn Any + Send> = Box::new("Bearer NOTREAL-token".to_string());
        assert_eq!(panic_message(&*payload), ("Bearer NOTREAL-token".to_string(), true));
        let caught = catch_sensitive(|| panic_message(&*payload));
        assert_eq!(caught, Some((WITHHELD.to_string(), false)));
        // The panic is caught, and the flag does not stick to the thread.
        assert_eq!(catch_sensitive(|| -> u8 { panic!("expected by this test") }), None);
        assert!(panic_message(&*payload).1);
    }

    #[test]
    fn crash_box_text_survives_a_poisoned_language_state() {
        let _serial = crate::i18n::serialize_global_state_tests();
        // Another thread panicked while it held the language state.
        crate::i18n::poison_global_for_test();
        let startup = startup_box_text("boom");
        assert!(startup.contains("konnte das Fenster nicht öffnen") && startup.contains("boom"), "{startup}");
        assert!(panic_box_text().contains("auf einen Fehler gestoßen"), "{}", panic_box_text());
    }

    #[test]
    fn crash_box_text_does_not_wait_for_a_held_language_state() {
        let _serial = crate::i18n::serialize_global_state_tests();
        // The panicking thread may itself hold the state: the box then uses the built-in English text.
        let (startup, panic) = crate::i18n::with_global_held(|| (startup_box_text("boom"), panic_box_text()));
        assert!(startup.starts_with("Cerberus Usage could not open the window.") && startup.contains("boom"), "{startup}");
        assert!(panic.starts_with("Cerberus Usage ran into an error"), "{panic}");
    }

    #[test]
    fn crash_box_falls_back_when_no_language_has_the_text() {
        crate::i18n::isolate();
        let dir = tempfile::tempdir().unwrap();
        // A chosen language without the key still reaches the built-in English text first.
        std::fs::write(dir.path().join("xx.json"), r#"{"_meta":{"code":"xx","name":"Test","format":1}}"#).unwrap();
        assert!(crate::i18n::scan_folder(dir.path()).is_empty());
        crate::i18n::with_language("xx", || {
            assert!(panic_box_text().starts_with("Cerberus Usage ran into an error"));
        });
        // The fallback constants are the shipped English texts, so they cannot drift apart.
        crate::i18n::with_language("en", || {
            assert_eq!(crate::i18n::tr("crash.box.startup"), STARTUP_BOX_FALLBACK);
            assert_eq!(crate::i18n::tr("crash.box.panic"), PANIC_BOX_FALLBACK);
        });
    }

    #[test]
    fn a_key_in_the_error_text_never_reaches_the_box() {
        let text = startup_box_text("failed with sk-ant-api03-NOTREAL in a header");
        assert!(!text.contains("NOTREAL"), "{text}");
    }
}
