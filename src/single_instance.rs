//! Single-instance guard via a named mutex.
//!
//! The first instance's mutex handle is intentionally never closed: it must live as long as the
//! process, and Windows releases it on exit.

use std::os::windows::ffi::OsStrExt;
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MapViewOfFile, OpenFileMappingW, PAGE_READWRITE,
    UnmapViewOfFile,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, ResetEvent, SetEvent,
    SYNCHRONIZATION_SYNCHRONIZE as SYNCHRONIZE, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, MB_ICONINFORMATION, MB_OK, MessageBoxW,
};

/// Mutex name of the real app (per logon session).
pub const APP_MUTEX_NAME: &str = "Local\\CerberusUsage.SingleInstance";

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Returns `true` if this call created the mutex (first instance), `false` if it already existed,
/// also when it may not be opened: the running app was then started as administrator.
/// If the mutex cannot be created at all, the app still starts (returns `true`).
pub fn acquire(name: &str) -> bool {
    let name = wide(name);
    // SAFETY: `name` is a valid NUL-terminated UTF-16 string; no security attributes needed.
    let handle = unsafe { CreateMutexW(std::ptr::null(), 0, name.as_ptr()) };
    if handle.is_null() {
        // SAFETY: reads the thread's last error right after the call above.
        return unsafe { GetLastError() } != ERROR_ACCESS_DENIED;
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

/// Where the running app leaves its process id for a second start.
pub const APP_PID_NAME: &str = "Local\\CerberusUsage.Pid";

/// Set while the app holds the lock but does not listen yet.
pub const APP_LOADING_EVENT: &str = "Local\\CerberusUsage.Loading";

/// Creates and sets the loading mark; the handle lives as long as the process.
fn mark_loading(name: &str) {
    let name = wide(name);
    // SAFETY: valid NUL-terminated name; default security, manual reset. A null handle is not used.
    unsafe {
        let handle = CreateEventW(std::ptr::null(), 1, 0, name.as_ptr());
        if !handle.is_null() {
            SetEvent(handle);
        }
    }
}

/// Opens an existing event with `access`, runs `use_it` and closes it again.
fn with_event<T>(name: &str, access: u32, use_it: impl FnOnce(HANDLE) -> T) -> Option<T> {
    let name = wide(name);
    // SAFETY: valid NUL-terminated name; the handle is checked for null and closed once.
    unsafe {
        let handle = OpenEventW(access, 0, name.as_ptr());
        if handle.is_null() {
            return None;
        }
        let result = use_it(handle);
        CloseHandle(handle);
        Some(result)
    }
}

/// The app listens now: from here on an unanswered request means it hangs.
pub fn finished_loading(name: &str) {
    // SAFETY: the handle is valid while the closure runs.
    with_event(name, EVENT_MODIFY_STATE, |h| unsafe { ResetEvent(h) });
}

/// An unanswered request to an app that is still loading is no sign of a hang.
pub fn while_loading(result: Shown, name: &str) -> Shown {
    // SAFETY: the handle is valid while the closure runs; a zero timeout only reads the state.
    let loading = || with_event(name, SYNCHRONIZE, |h| unsafe { WaitForSingleObject(h, 0) } == WAIT_OBJECT_0);
    if result == Shown::Silent && loading() == Some(true) { Shown::Starting } else { result }
}

/// The show request: auto-reset, so a request nobody waits for yet stays set until someone does.
fn show_event(name: &str) -> HANDLE {
    let name = wide(name);
    // SAFETY: valid NUL-terminated name; default security, auto-reset, not signalled.
    unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) }
}

/// Makes the app reachable right after it got the lock, long before its window exists: a second
/// start's request waits for `listen`, and it learns which process to let to the front.
/// Both handles are never closed: they live as long as the process.
pub fn announce(show: &str, shown: &str, pid: &str, loading: &str) {
    mark_loading(loading);
    publish_pid(pid);
    hold_answer(shown);
    let _held_until_exit = show_event(show);
}

/// `announce` with the names of the real app.
pub fn announce_app() {
    announce(APP_SHOW_EVENT, APP_SHOWN_EVENT, APP_PID_NAME, APP_LOADING_EVENT);
}

fn publish_pid(name: &str) {
    let name = wide(name);
    // SAFETY: a mapping of 4 bytes without a file behind it, under a valid NUL-terminated name. The
    // view is checked for null, written within its size and unmapped. The handle stays open.
    unsafe {
        let mapping = CreateFileMappingW(INVALID_HANDLE_VALUE, std::ptr::null(), PAGE_READWRITE, 0, 4, name.as_ptr());
        if mapping.is_null() {
            return;
        }
        let view = MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, 4);
        if !view.Value.is_null() {
            view.Value.cast::<u32>().write_volatile(std::process::id());
            UnmapViewOfFile(view);
        }
    }
}

/// The process id the running app left under `name`.
pub fn published_pid(name: &str) -> Option<u32> {
    let name = wide(name);
    // SAFETY: valid NUL-terminated name; the view is checked for null, read within its size and
    // unmapped, the handle closed once.
    unsafe {
        let mapping = OpenFileMappingW(FILE_MAP_READ, 0, name.as_ptr());
        if mapping.is_null() {
            return None;
        }
        let view = MapViewOfFile(mapping, FILE_MAP_READ, 0, 0, 4);
        let pid = (!view.Value.is_null()).then(|| view.Value.cast::<u32>().read_volatile());
        if !view.Value.is_null() {
            UnmapViewOfFile(view);
        }
        CloseHandle(mapping);
        // 0: not written yet. u32::MAX is ASFW_ANY, which would open the foreground to everyone.
        pid.filter(|&p| p != 0 && p != u32::MAX)
    }
}

/// Runs `on_signal` on its own thread each time `name` is signalled. `false` if the event cannot be
/// created; a second start then shows the message box.
pub fn listen(name: &str, on_signal: impl Fn() + Send + 'static) -> bool {
    // Opens the event `announce` created, with a request that may already be waiting.
    let handle = show_event(name);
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
    /// The app is still starting; its window appears by itself.
    Starting,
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
    // Lets the running app, and no other process, take the foreground this start was given.
    if let Some(pid) = published_pid(APP_PID_NAME) {
        // SAFETY: no pointers.
        unsafe { AllowSetForegroundWindow(pid) };
    }
    while_loading(ask_to_show(APP_SHOW_EVENT, APP_SHOWN_EVENT, ANSWER_WAIT), APP_LOADING_EVENT)
}

/// Why a start must not go on, as the key of the message. The app never needs administrator rights,
/// and everything it opens (Obsidian, installers, folders, links) would inherit them.
pub fn start_refusal(elevated: bool) -> Option<&'static str> {
    elevated.then_some("single_instance.elevated")
}

/// Message box for a start that ends right away; `key` names its text.
pub fn show_notice(key: &str) {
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

    /// A lock this process may not open, like the one of an app run as administrator.
    #[test]
    fn a_lock_that_may_not_be_opened_means_the_app_already_runs() {
        use windows_sys::Win32::Security::{
            ACL, ACL_REVISION, InitializeAcl, InitializeSecurityDescriptor, SECURITY_ATTRIBUTES,
            SECURITY_DESCRIPTOR, SetSecurityDescriptorDacl,
        };
        let name = format!("Local\\CerberusUsage.Test.Denied.{}", std::process::id());
        // SAFETY: all structures live until the mutex is created; an empty access list grants nobody.
        let running = unsafe {
            let mut acl: ACL = std::mem::zeroed();
            assert_ne!(InitializeAcl(&mut acl, size_of::<ACL>() as u32, ACL_REVISION), 0);
            let mut descriptor: SECURITY_DESCRIPTOR = std::mem::zeroed();
            let pointer = (&raw mut descriptor).cast();
            assert_ne!(InitializeSecurityDescriptor(pointer, 1), 0);
            assert_ne!(SetSecurityDescriptorDacl(pointer, 1, &acl, 0), 0);
            let attributes = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: pointer,
                bInheritHandle: 0,
            };
            CreateMutexW(&attributes, 0, wide(&name).as_ptr())
        };
        assert!(!running.is_null());
        assert!(!acquire(&name), "a second instance would open");
        // SAFETY: the handle created above.
        unsafe { CloseHandle(running) };
        assert!(acquire(&name));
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

    #[test]
    fn a_start_during_the_first_load_is_answered_once_the_app_listens() {
        use std::time::Duration;
        let pid = std::process::id();
        let name = |what: &str| format!("Local\\CerberusUsage.Test.{what}.{pid}");
        let (show, shown) = (name("LoadShow"), name("LoadShown"));
        announce(&show, &shown, &name("LoadPid"), &name("LoadLoading"));

        // The second start comes while the app is still loading and listens a moment later.
        let (s, a) = (show.clone(), shown.clone());
        let second = std::thread::spawn(move || ask_to_show(&s, &a, Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(300));
        assert!(listen(&show, move || { signal(&shown); }));
        assert_eq!(second.join().unwrap(), Shown::Answered);
    }

    #[test]
    fn an_app_that_is_still_loading_is_not_reported_as_hung() {
        use std::time::Duration;
        let pid = std::process::id();
        let name = |what: &str| format!("Local\\CerberusUsage.Test.{what}.{pid}");
        let (show, shown, loading) = (name("SlowShow"), name("SlowShown"), name("SlowLoading"));
        announce(&show, &shown, &name("SlowPid"), &loading);
        let ask = || while_loading(ask_to_show(&show, &shown, Duration::from_millis(100)), &loading);
        assert_eq!(ask(), Shown::Starting);
        // Listening and done loading: silence now means it hangs.
        finished_loading(&loading);
        assert_eq!(ask(), Shown::Silent);
    }

    #[test]
    fn a_start_as_administrator_is_refused_with_a_reason() {
        assert_eq!(start_refusal(false), None);
        assert_eq!(start_refusal(true), Some("single_instance.elevated"));
    }

    #[test]
    fn only_the_running_app_is_named_for_the_foreground() {
        let pid = std::process::id();
        let name = |what: &str| format!("Local\\CerberusUsage.Test.{what}.{pid}");
        assert_eq!(published_pid(&name("NoPid")), None, "nobody published");
        announce(&name("PidShow"), &name("PidShown"), &name("Pid"), &name("PidLoading"));
        assert_eq!(published_pid(&name("Pid")), Some(pid));
    }
}
