//! Single-instance guard via a named mutex.
//!
//! The first instance's mutex handle is intentionally never closed: it must live as long as the
//! process, and Windows releases it on exit.

use std::os::windows::ffi::OsStrExt;
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, ResetEvent, SetEvent,
    WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, MB_ICONINFORMATION, MB_OK, MessageBoxW,
};

/// Mutex name of the real app (per logon session).
pub const APP_MUTEX_NAME: &str = "Local\\CerberusUsage.SingleInstance";

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Returns `true` if this call created the mutex (first instance), `false` if it already existed.
/// If the mutex cannot be created at all, the app still starts (returns `true`).
pub fn acquire(name: &str) -> bool {
    let name = wide(name);
    // SAFETY: `name` is a valid NUL-terminated UTF-16 string; no security attributes needed.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        return true;
    }
    // SAFETY: reads the thread's last error right after the call above.
    if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
        return true;
    }
    // Held on, this second start would keep the mutex alive while its message box is open.
    // SAFETY: the handle returned above, closed once.
    unsafe { CloseHandle(handle) };
    false
}

/// Acquire the real app mutex.
pub fn acquire_app() -> bool {
    acquire(APP_MUTEX_NAME)
}

/// Event a second start sets so the running app shows its window.
pub const APP_SHOW_EVENT: &str = "Local\\CerberusUsage.Show";

/// Runs `on_signal` on its own thread each time `name` is signalled. `false` if the event cannot be
/// created; a second start then shows the message box.
pub fn listen(name: &str, on_signal: impl Fn() + Send + 'static) -> bool {
    let name = wide(name);
    // SAFETY: valid NUL-terminated name; default security, auto-reset, not signalled.
    let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
    if handle.is_null() {
        return false;
    }
    // The handle is never closed: it lives as long as the process.
    let handle = handle as usize;
    std::thread::spawn(move || {
        // SAFETY: the handle stays open for the life of the process.
        while unsafe { WaitForSingleObject(handle as _, INFINITE) } == WAIT_OBJECT_0 {
            on_signal();
        }
    });
    true
}

/// Signals `name`. `false` when nobody listens.
pub fn signal(name: &str) -> bool {
    let name = wide(name);
    // SAFETY: valid NUL-terminated name; the handle is closed right after use.
    unsafe {
        let handle = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
        if handle.is_null() {
            return false;
        }
        let set = SetEvent(handle) != 0;
        CloseHandle(handle);
        set
    }
}

/// Event the running app's window thread sets once it has shown the window.
pub const APP_SHOWN_EVENT: &str = "Local\\CerberusUsage.Shown";
/// How long a second start waits for that answer.
const ANSWER_WAIT: Duration = Duration::from_secs(5);

/// The answer stays set (manual reset), so one answer releases every start that waits for it.
fn answer_event(name: &str) -> HANDLE {
    let name = wide(name);
    // SAFETY: valid NUL-terminated name; default security, manual reset, not signalled.
    unsafe { CreateEventW(std::ptr::null(), 1, 0, name.as_ptr()) }
}

/// Creates the answer event in the running app, which holds it for the life of the process: a start
/// run as administrator would otherwise create one that the app may not set.
pub fn hold_answer(name: &str) {
    let _held_until_exit = answer_event(name);
}

/// What became of the request to show the running app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shown {
    Answered,
    /// The app listens but its window thread did not answer: it hangs or is just quitting.
    Silent,
    /// Nobody listens (an older version).
    NotListening,
}

/// Signals `show` and waits up to `wait` for `shown`.
pub fn ask_to_show(show: &str, shown: &str, wait: Duration) -> Shown {
    // Opened before asking, so an answer cannot come too early.
    let answer = answer_event(shown);
    if !answer.is_null() {
        // An answer to an earlier start is no answer to this one.
        // SAFETY: a valid handle, closed below.
        unsafe { ResetEvent(answer) };
    }
    let result = if !signal(show) {
        Shown::NotListening
    } else {
        let millis = u32::try_from(wait.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: `answer` is checked for null first and stays open until closed below.
        if !answer.is_null() && unsafe { WaitForSingleObject(answer, millis) } == WAIT_OBJECT_0 {
            Shown::Answered
        } else {
            Shown::Silent
        }
    };
    if !answer.is_null() {
        // SAFETY: the handle created above, closed once.
        unsafe { CloseHandle(answer) };
    }
    result
}

/// Asks the running app to come to the front.
pub fn show_running_instance() -> Shown {
    // SAFETY: no pointers; lets the running app take the foreground this start was given.
    unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    ask_to_show(APP_SHOW_EVENT, APP_SHOWN_EVENT, ANSWER_WAIT)
}

/// Message box for the second instance; `key` names its text.
pub fn show_already_running_notice(key: &str) {
    let text = wide(&crate::i18n::tr(key));
    let title = wide("Cerberus Usage");
    // SAFETY: both strings are valid NUL-terminated UTF-16; no owner window.
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONINFORMATION,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_instance_is_detected() {
        let name = format!("Local\\CerberusUsage.Test.{}", std::process::id());
        assert!(acquire(&name));
        assert!(!acquire(&name));
    }

    #[test]
    fn a_rejected_start_does_not_keep_the_app_mutex_alive() {
        let name = format!("Local\\CerberusUsage.Test.Rejected.{}", std::process::id());
        // SAFETY: valid NUL-terminated name; the handle is closed once below.
        let running = unsafe { CreateMutexW(std::ptr::null(), 0, wide(&name).as_ptr()) };
        assert!(!running.is_null());
        assert!(!acquire(&name));
        // The running app quits: the next try has to get the lock.
        // SAFETY: the handle created above.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(running) };
        assert!(acquire(&name));
    }

    #[test]
    fn one_answer_reaches_every_waiting_start() {
        use std::time::Duration;
        let pid = std::process::id();
        let show = format!("Local\\CerberusUsage.Test.BothShow.{pid}");
        let shown = format!("Local\\CerberusUsage.Test.BothShown.{pid}");
        assert!(listen(&show, || {}));
        let waiting: Vec<_> = (0..2)
            .map(|_| {
                let (show, shown) = (show.clone(), shown.clone());
                std::thread::spawn(move || ask_to_show(&show, &shown, Duration::from_secs(3)))
            })
            .collect();
        std::thread::sleep(Duration::from_millis(400));
        assert!(signal(&shown));
        for start in waiting {
            assert_eq!(start.join().unwrap(), Shown::Answered);
        }
    }

    #[test]
    fn a_second_start_reaches_the_running_app() {
        let name = format!("Local\\CerberusUsage.Test.Show.{}", std::process::id());
        assert!(!signal(&name), "nobody listens yet");
        let (tx, rx) = std::sync::mpsc::channel();
        assert!(listen(&name, move || { let _ = tx.send(()); }));
        for _ in 0..2 {
            assert!(signal(&name));
            rx.recv_timeout(std::time::Duration::from_secs(5)).expect("the listener ran");
        }
    }

    #[test]
    fn a_hung_app_is_told_apart_from_one_that_answers() {
        use std::time::Duration;
        let pid = std::process::id();
        let name = |what: &str| format!("Local\\CerberusUsage.Test.{what}.{pid}");
        let (show, shown) = (name("AskShow"), name("AskShown"));
        assert_eq!(ask_to_show(&show, &shown, Duration::from_secs(1)), Shown::NotListening);

        // Listens but never answers, like a window thread that hangs.
        assert!(listen(&show, || {}));
        assert_eq!(ask_to_show(&show, &shown, Duration::from_millis(200)), Shown::Silent);

        let (show, shown) = (name("AnswerShow"), name("AnswerShown"));
        let answer = shown.clone();
        assert!(listen(&show, move || { signal(&answer); }));
        for _ in 0..2 {
            assert_eq!(ask_to_show(&show, &shown, Duration::from_secs(5)), Shown::Answered);
        }
    }
}
