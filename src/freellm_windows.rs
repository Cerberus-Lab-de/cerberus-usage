//! FreeLLM time windows with crash recovery and atomic writes.
//!
//! Tracks when Obsidian was started with FreeLLM and when it stopped,
//! so log lines with `entrypoint = "sdk-ts"` can be attributed to the
//! free bucket instead of Claude Max cost.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::launcher::Mode;
use crate::io_retry::write_atomic;

/// A time window when FreeLLM was active.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Window {
    pub start: DateTime<Utc>,
    pub end: Option<DateTime<Utc>>,
    pub last_seen: DateTime<Utc>,
}

/// File format for `freellm-windows.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WindowsFile {
    version: u32,
    windows: Vec<Window>,
}

/// In-memory tracker that loads/saves `freellm-windows.json`.
pub struct Tracker {
    path: PathBuf,
    windows: Vec<Window>,
    /// Whether we have ever observed Obsidian running in the current open window.
    seen_running_in_current: bool,
    /// Last save time, to throttle saves to at most every 30 seconds.
    last_save: Option<DateTime<Utc>>,
}

impl Tracker {
    /// Loads windows from disk, applying crash-recovery logic.
    ///
    /// - `obsidian_running = Some(true)`: an open window stays open, `last_seen = now`.
    /// - `obsidian_running = Some(false)`: an open window closes at its `last_seen`
    ///   only if it was seen running before or `now - start >= 60 s`.
    /// - `obsidian_running = None` (unknown): an open window stays open unchanged.
    /// - Windows with `end < now - 31 days` are dropped.
    pub fn load(path: &Path, now: DateTime<Utc>, obsidian_running: Option<bool>) -> Self {
        let windows = match fs::read_to_string(path) {
            Ok(content) => {
                match serde_json::from_str::<WindowsFile>(&content) {
                    Ok(file) if file.version == 1 => file.windows,
                    _ => {
                        // Corrupt or wrong version: move to .bad and start empty
                        let bad_path = path.with_extension("json.bad");
                        let _ = fs::rename(path, bad_path);
                        Vec::new()
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(_) => Vec::new(),
        };

        let mut tracker = Tracker {
            path: path.to_path_buf(),
            windows,
            seen_running_in_current: false,
            last_save: None,
        };

        // Apply crash recovery
        tracker.apply_crash_recovery(now, obsidian_running);
        // Prune old windows
        tracker.prune_old_windows(now);

        tracker
    }

    /// Applies crash-recovery logic to the loaded windows.
    fn apply_crash_recovery(&mut self, now: DateTime<Utc>, obsidian_running: Option<bool>) {
        // Find the last open window (end is None)
        if let Some(idx) = self.windows.iter().rposition(|w| w.end.is_none()) {
            let window = &mut self.windows[idx];
            // We infer "seen running" from last_seen > start (meaning observe() was called with true at least once)
            let inferred_seen_running = window.last_seen > window.start;
            match obsidian_running {
                Some(true) => {
                    // Obsidian is running: keep window open, update last_seen
                    window.last_seen = now;
                    self.seen_running_in_current = true;
                }
                Some(false) => {
                    // Obsidian is not running: close at last_seen if seen running
                    // or if window is old enough (>= 60s without a sighting)
                    if inferred_seen_running
                        || (now - window.start).num_seconds() >= 60
                    {
                        window.end = Some(window.last_seen);
                    }
                    // else: grace period, keep open
                }
                None => {
                    // Unknown: keep window open unchanged
                }
            }
            self.seen_running_in_current = inferred_seen_running;
        }
    }

    /// Removes windows that ended more than 31 days ago.
    fn prune_old_windows(&mut self, now: DateTime<Utc>) {
        let cutoff = now - chrono::Duration::days(31);
        self.windows.retain(|w| {
            w.end.map_or(true, |end| end >= cutoff)
        });
    }

    /// The in-memory half of [`Self::on_spawn`]: closes any open window at its `last_seen`, then
    /// opens a new one only for `FreeLlm`, but never touches disk. Always returns `true` (a spawn
    /// always needs a save, unlike `observe_mut`'s throttled saves) so a caller holding this
    /// `Tracker` behind a shared lock (a `SharedFree`, e.g. the UI's per-frame read or the launch
    /// thread) can mutate it and learn a save is due without the disk write itself happening while
    /// that lock is held — see `observe_mut`'s own doc for why, and `write_windows_atomic`,
    /// `Self::path`, `Self::windows`, `Self::mark_saved`, which together let the caller do that
    /// write after unlocking and then record it (mirrors `ui::observe_and_persist`'s exact pattern
    /// for `observe_mut`; `ui::spawn_launch` uses the same pattern for this method).
    pub fn on_spawn_mut(&mut self, mode: Mode, now: DateTime<Utc>) -> bool {
        // Close any open window
        if let Some(idx) = self.windows.iter().rposition(|w| w.end.is_none()) {
            self.windows[idx].end = Some(self.windows[idx].last_seen);
        }

        // Open new window only for FreeLlm
        if matches!(mode, Mode::FreeLlm) {
            self.windows.push(Window {
                start: now,
                end: None,
                last_seen: now,
            });
            self.seen_running_in_current = false;
        }

        true
    }

    /// Called when Obsidian is spawned with a mode. Closes any open window at its `last_seen`,
    /// then opens a new one only for FreeLlm. Saves immediately.
    ///
    /// Convenience wrapper around [`Self::on_spawn_mut`] for a caller with exclusive (non-shared)
    /// access to this `Tracker` — this module's own single-threaded tests construct a bare
    /// `Tracker` or lock a `SharedFree` just to set up state before/without any other thread
    /// touching it, so calling this directly there is fine. A caller holding this `Tracker` behind
    /// a `SharedFree` lock shared with another thread (the UI's per-frame read, the mode poller)
    /// must use `on_spawn_mut` directly instead and do the disk write after releasing the lock —
    /// same reasoning as [`Self::observe`] vs. [`Self::observe_mut`].
    pub fn on_spawn(&mut self, mode: Mode, now: DateTime<Utc>) -> io::Result<()> {
        self.on_spawn_mut(mode, now);
        self.save(now)
    }

    /// Called on each poll to update the open window's last_seen.
    ///
    /// - `None`: unknown check - does nothing (never closes or extends)
    /// - `Some(true)`: running - updates last_seen if now > last_seen,
    ///   marks that we've seen it running, saves at most every 30s
    /// - `Some(false)`: not running - closes open window at last_seen
    ///   only if we saw it running or window is >= 60s old
    ///
    /// Convenience wrapper around [`Self::observe_mut`] + the save it may trigger. A caller that
    /// holds this `Tracker` behind a lock shared with other threads (e.g. the UI's per-frame read)
    /// should use `observe_mut` directly instead and do the disk write after releasing the lock —
    /// see `observe_mut`'s own doc for why.
    pub fn observe(&mut self, obsidian_running: Option<bool>, now: DateTime<Utc>) -> io::Result<()> {
        if self.observe_mut(obsidian_running, now) {
            self.save(now)
        } else {
            Ok(())
        }
    }

    /// The in-memory half of [`Self::observe`]: applies the exact same rules, but never touches
    /// disk. Returns whether a save is now due (the same throttling/closing rules `observe` always
    /// had). Exists so a caller holding this `Tracker` behind a shared lock (a `SharedFree`) can
    /// mutate it and learn "a save is due" without the disk write itself happening while that lock
    /// is held — a lock shared with a per-frame UI read or another thread must never be held across
    /// a potentially blocking file write (see `write_windows_atomic`, `Self::path`, `Self::windows`,
    /// `Self::mark_saved`, which together let the caller do that write after unlocking and then
    /// record it).
    pub fn observe_mut(&mut self, obsidian_running: Option<bool>, now: DateTime<Utc>) -> bool {
        match obsidian_running {
            None => {
                // Unknown: do nothing
                false
            }
            Some(true) => {
                if let Some(idx) = self.windows.iter().rposition(|w| w.end.is_none()) {
                    if now > self.windows[idx].last_seen {
                        self.windows[idx].last_seen = now;
                        self.seen_running_in_current = true;
                    }
                    // Throttle saves to every 30 seconds
                    self.last_save.map_or(true, |last| (now - last).num_seconds() >= 30)
                } else {
                    false
                }
            }
            Some(false) => {
                if let Some(idx) = self.windows.iter().rposition(|w| w.end.is_none()) {
                    let window = &self.windows[idx];
                    // Close if we saw it running, or if window is >= 60s old without a sighting
                    if self.seen_running_in_current
                        || (now - window.start).num_seconds() >= 60
                    {
                        self.windows[idx].end = Some(window.last_seen);
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        }
    }

    /// Returns all windows (read-only).
    pub fn windows(&self) -> &[Window] {
        &self.windows
    }

    /// Returns true if there's an open window (end is None).
    pub fn free_running(&self) -> bool {
        self.windows.iter().any(|w| w.end.is_none())
    }

    /// The file this tracker persists to. For a caller that extracts `windows()` and this path from
    /// behind a shared lock to call `write_windows_atomic` after unlocking (see `observe_mut`).
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Records that a save at `now` just happened. In memory only: call this after a successful
    /// `write_windows_atomic` done outside whatever lock protects this tracker (see `observe_mut`).
    pub fn mark_saved(&mut self, now: DateTime<Utc>) {
        self.last_save = Some(now);
    }

    /// Saves the windows to disk atomically.
    fn save(&mut self, now: DateTime<Utc>) -> io::Result<()> {
        write_windows_atomic(&self.path, &self.windows)?;
        self.last_save = Some(now);
        Ok(())
    }
}

/// Writes `windows` to `path` exactly as `Tracker::save` would, but as a free function that needs
/// neither `&mut Tracker` nor any lock: for a caller that already copied `windows()` and `path()`
/// out from behind a shared lock (see `Tracker::observe_mut`), so the disk write itself — a
/// `fs::File::create` + `write_all` + `sync_all` + `fs::rename`, each retried on a transient failure
/// — never happens while that lock is held.
pub fn write_windows_atomic(path: &Path, windows: &[Window]) -> io::Result<()> {
    let file = WindowsFile {
        version: 1,
        windows: windows.to_vec(),
    };
    let bytes = serde_json::to_vec_pretty(&file).map_err(io::Error::other)?;
    write_atomic(path, &bytes)
}

/// Checks if a log record belongs to a FreeLLM window.
/// True when entrypoint is "sdk-ts" and the timestamp falls within any window.
pub fn is_free(
    windows: &[Window],
    ts: DateTime<Utc>,
    entrypoint: Option<&str>,
    now: DateTime<Utc>,
) -> bool {
    entrypoint == Some("sdk-ts")
        && windows.iter().any(|w| {
            let end = w.end.unwrap_or(now);
            w.start <= ts && ts <= end
        })
}

/// Shared state for the tracker, used by the UI and the worker.
pub type SharedFree = Arc<Mutex<FreeShared>>;

/// The data protected by the mutex.
pub struct FreeShared {
    pub tracker: Tracker,
    /// Whether a locked (customer) vault is currently open.
    pub locked_vault_open: bool,
}

/// Helper to lock a `SharedFree`, tolerating poison.
pub fn lock(shared: &SharedFree) -> MutexGuard<'_, FreeShared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Serializes the "snapshot + `write_windows_atomic`" step of every writer of
/// `freellm-windows.json` (the launch thread and the mode poller), so two writes never race on the
/// same `.tmp` file and an older snapshot never lands on disk after a newer one. Deliberately a
/// separate lock from `SharedFree`: it is held across the file write, the `SharedFree` lock never is.
/// Lock order is always this one first, then `SharedFree` (briefly, for the snapshot), never the
/// other way round.
pub fn persist_lock() -> MutexGuard<'static, ()> {
    static PERSIST: Mutex<()> = Mutex::new(());
    PERSIST.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use tempfile::tempdir;
    use chrono::TimeZone;

    fn utc(ms: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_millis(ms).unwrap()
    }

    #[test]
    fn window_opens_on_freellm_spawn_and_is_saved_at_once() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let now = utc(10000);
        let mut t = Tracker::load(&path, now, None);
        t.on_spawn(Mode::FreeLlm, now).unwrap();

        assert_eq!(t.windows().len(), 1);
        assert_eq!(t.windows()[0].start, now);
        assert_eq!(t.windows()[0].end, None);
        assert_eq!(t.windows()[0].last_seen, now);
        assert!(t.free_running());

        // File should have end: null
        let content = fs::read_to_string(&path).unwrap();
        assert!(content.contains("\"end\": null"));
    }

    #[test]
    fn max_spawn_opens_nothing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let now = utc(10000);
        let mut t = Tracker::load(&path, now, None);
        t.on_spawn(Mode::Max, now).unwrap();

        assert!(t.windows().is_empty());
        assert!(!t.free_running());
    }

    #[test]
    fn spawn_of_other_mode_closes_open_window_at_last_seen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let now = utc(10000);
        let mut t = Tracker::load(&path, now, None);
        t.on_spawn(Mode::FreeLlm, now).unwrap();

        let later = utc(20000);
        t.on_spawn(Mode::Max, later).unwrap();

        assert_eq!(t.windows().len(), 1);
        assert_eq!(t.windows()[0].end, Some(now));
        assert!(!t.free_running());
    }

    #[test]
    fn end_is_last_seen_not_first_absent_poll() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let t0 = utc(10000);
        let mut t = Tracker::load(&path, t0, None);
        t.on_spawn(Mode::FreeLlm, t0).unwrap();

        // Running at t0+5s
        t.observe(Some(true), utc(15000)).unwrap();
        // Running at t0+10s
        t.observe(Some(true), utc(20000)).unwrap();
        // Absent at t0+15s -> end should be last_seen (t0+10s)
        t.observe(Some(false), utc(25000)).unwrap();

        assert_eq!(t.windows()[0].end, Some(utc(20000)));
    }

    #[test]
    fn unknown_check_never_closes_or_extends() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let now = utc(10000);
        let mut t = Tracker::load(&path, now, None);
        t.on_spawn(Mode::FreeLlm, now).unwrap();

        // 10 minutes of unknown checks
        for i in 1..=10 {
            t.observe(None, utc(10000 + i * 60_000)).unwrap();
        }

        assert_eq!(t.windows()[0].end, None);
        assert_eq!(t.windows()[0].last_seen, now);
    }

    #[test]
    fn grace_before_first_sighting() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");

        // Absent at start+10s without ever running -> keeps it open
        let t0 = utc(10000);
        let mut t = Tracker::load(&path, t0, None);
        t.on_spawn(Mode::FreeLlm, t0).unwrap();
        t.observe(Some(false), utc(20000)).unwrap();
        assert_eq!(t.windows()[0].end, None);

        // Absent at start+61s -> closes at last_seen (start)
        let mut t2 = Tracker::load(&path, t0, None);
        t2.on_spawn(Mode::FreeLlm, t0).unwrap();
        t2.observe(Some(false), utc(71000)).unwrap();
        assert_eq!(t2.windows()[0].end, Some(t0));
    }

    #[test]
    fn crash_with_open_window_running_or_unknown_stays_open() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let t0 = utc(10000);
        let mut t = Tracker::load(&path, t0, None);
        t.on_spawn(Mode::FreeLlm, t0).unwrap();
        t.observe(Some(true), utc(20000)).unwrap(); // seen running
        t.save(t0).unwrap();

        // Crash: reload with obsidian_running = Some(true)
        let mut t2 = Tracker::load(&path, utc(30000), Some(true));
        assert_eq!(t2.windows()[0].end, None);
        assert_eq!(t2.windows()[0].last_seen, utc(30000));

        // Crash: reload with obsidian_running = None
        let mut t3 = Tracker::load(&path, utc(30000), None);
        assert_eq!(t3.windows()[0].end, None);
        assert_eq!(t3.windows()[0].last_seen, utc(20000)); // preserved
    }

    #[test]
    fn crash_with_open_window_obsidian_gone_closes_at_last_seen() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let t0 = utc(10000);
        let mut t = Tracker::load(&path, t0, None);
        t.on_spawn(Mode::FreeLlm, t0).unwrap();
        t.observe(Some(true), utc(20000)).unwrap();
        t.save(t0).unwrap();

        // Crash: reload with obsidian_running = Some(false), seen running before
        let mut t2 = Tracker::load(&path, utc(30000), Some(false));
        assert_eq!(t2.windows()[0].end, Some(utc(20000)));
    }

    #[test]
    fn clock_set_backwards_never_makes_end_before_start() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let t0 = utc(10000);
        let mut t = Tracker::load(&path, t0, None);
        t.on_spawn(Mode::FreeLlm, t0).unwrap();
        t.observe(Some(true), utc(20000)).unwrap();

        // Clock goes backwards to t0+5s
        t.observe(Some(false), utc(15000)).unwrap();

        // End should not be before start
        assert!(t.windows()[0].end.unwrap() >= t.windows()[0].start);
    }

    #[test]
    fn old_windows_are_pruned_after_31_days() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let now = utc(10000);
        let mut t = Tracker::load(&path, now, None);

        // Add an old closed window
        let old_start = now - chrono::Duration::days(40);
        let old_end = now - chrono::Duration::days(39);
        t.windows.push(Window {
            start: old_start,
            end: Some(old_end),
            last_seen: old_end,
        });
        // Add a recent closed window
        let recent_start = now - chrono::Duration::days(10);
        let recent_end = now - chrono::Duration::days(9);
        t.windows.push(Window {
            start: recent_start,
            end: Some(recent_end),
            last_seen: recent_end,
        });

        t.save(now).unwrap();

        // Reload - old one should be gone
        let t2 = Tracker::load(&path, now, None);
        assert_eq!(t2.windows().len(), 1);
        assert_eq!(t2.windows()[0].start, recent_start);
    }

    #[test]
    fn corrupt_file_becomes_empty_and_bad_copy_exists() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let bad_path = dir.path().join("freellm-windows.json.bad");

        // Write corrupt JSON
        fs::write(&path, "{ not json }").unwrap();

        let now = utc(10000);
        let t = Tracker::load(&path, now, None);

        assert!(t.windows().is_empty());
        assert!(bad_path.exists());
    }

    #[test]
    fn attribution_needs_window_and_sdk_ts() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let window_start = utc(10000);
        let mut t = Tracker::load(&path, window_start, None);
        t.on_spawn(Mode::FreeLlm, window_start).unwrap();

        let now = utc(20000); // later than window start
        // inside + sdk-ts -> true
        assert!(is_free(t.windows(), utc(15000), Some("sdk-ts"), now));
        // inside + cli -> false
        assert!(!is_free(t.windows(), utc(15000), Some("cli"), now));
        // inside + None -> false
        assert!(!is_free(t.windows(), utc(15000), None, now));
        // outside + sdk-ts -> false
        assert!(!is_free(t.windows(), utc(5000), Some("sdk-ts"), now));
        // boundaries inclusive
        assert!(is_free(t.windows(), t.windows()[0].start, Some("sdk-ts"), now));
        // open window uses now as end
        assert!(is_free(t.windows(), now, Some("sdk-ts"), now));
    }

    #[test]
    fn file_contains_no_key_or_url() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let now = utc(10000);
        let mut t = Tracker::load(&path, now, None);
        t.on_spawn(Mode::FreeLlm, now).unwrap();

        let content = fs::read_to_string(&path).unwrap();
        assert!(!content.contains("key"));
        assert!(!content.contains("url"));
        assert!(!content.contains("auth"));
        assert!(!content.contains("token"));
        // Only expected fields
        assert!(content.contains("version"));
        assert!(content.contains("windows"));
        assert!(content.contains("start"));
        assert!(content.contains("end"));
        assert!(content.contains("last_seen"));
    }

    #[test]
    fn shared_lock_survives_poison() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("freellm-windows.json");
        let now = utc(10000);
        let mut t = Tracker::load(&path, now, None);
        t.on_spawn(Mode::FreeLlm, now).unwrap();
        let shared: SharedFree = Arc::new(Mutex::new(FreeShared {
            tracker: t,
            locked_vault_open: false,
        }));

        // Poison the mutex
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _g = shared.lock().unwrap();
            panic!("boom");
        }));

        // lock() should recover
        let g = lock(&shared);
        assert!(!g.tracker.windows().is_empty());
    }
}