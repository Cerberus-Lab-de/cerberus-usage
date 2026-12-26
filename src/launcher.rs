//! Starts Obsidian either with the Max login (no API key in the environment)
//! or with `ANTHROPIC_API_KEY` set for the child process only.
//!
//! Safety rules, carried over from the tested batch launcher:
//! - never start while Obsidian still runs (a new instance would just focus the old one and
//!   the key would be silently ignored),
//! - never force-close (no `/f`),
//! - the key is set on the child `Command` only, never on this process.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use crate::freellm::{self, LocalUrl};
use crate::paths::{DEFAULT_IMAGE_NAME, PathError, checked_image_name, is_safe_image, real_env, resolve_obsidian};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Max,
    ApiKey,
    FreeLlm,
}

/// Everything one `spawn` call needs: the mode to start in, the credential for that mode (the
/// API key for `ApiKey`, the auth token for `FreeLlm`), the FreeLLM proxy's base URL, and the
/// vault to open (if any). `base_url` is only ever `Some` for `FreeLlm`: `freellm::parse_local_url`
/// already validated it before it got here; this struct does not re-validate anything.
pub struct LaunchSpec<'a> {
    pub mode: Mode,
    pub key: Option<&'a str>,
    pub base_url: Option<&'a str>,
    pub vault: Option<&'a str>,
}

/// Shared by every `Debug` impl that must redact a credential: the print-format text for
/// `key`, `Some(<redacted>)` or `None`, without ever printing the key itself. Used by both
/// `LaunchSpec::fmt` and the test-only `RecordedSpec::fmt`, so the redaction discipline lives in
/// exactly one place.
fn redacted_key(has_key: bool) -> &'static str {
    if has_key { "Some(<redacted>)" } else { "None" }
}

// Manual Debug: `key` is the API key or the FreeLLM auth token and must never show up in any
// output. `base_url` and `vault` are not secret and print normally.
impl std::fmt::Debug for LaunchSpec<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "LaunchSpec {{ mode: {:?}, key: {}, base_url: {:?}, vault: {:?} }}",
            self.mode,
            redacted_key(self.key.is_some()),
            self.base_url,
            self.vault,
        )
    }
}

/// Everything one `launch` call needs, as decided by the UI: the mode and its credential, the raw
/// (unvalidated) FreeLLM URL text, the vault to open, and the flags that drive the customer-data
/// gate for FreeLLM. `launch` is the only place that turns these flags into a decision — the UI
/// only ever passes them through unchanged.
pub struct LaunchRequest<'a> {
    pub mode: Mode,
    pub key: Option<&'a str>,
    /// Raw FreeLLM URL text, not yet validated. Only consulted when `mode` is `FreeLlm`.
    pub freellm_url: Option<&'a str>,
    pub vault: Option<&'a str>,
    /// Whether `vault` is known to contain customer data (an unknown vault counts as `true`; see
    /// `is_customer_for_launch`). Only consulted when `mode` is `FreeLlm`.
    pub vault_is_customer: bool,
    /// The user's global switch: may FreeLLM ever open a customer vault at all.
    pub allow_customer_vaults: bool,
    pub confirmed_close: bool,
    /// Whether the user has already confirmed opening `vault` with FreeLLM for this launch.
    pub confirmed_customer_data: bool,
}

// Manual Debug: `key` is the API key or the FreeLLM auth token and must never show up in any
// output. Every other field is not secret and prints normally.
impl std::fmt::Debug for LaunchRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "LaunchRequest {{ mode: {:?}, key: {}, freellm_url: {:?}, vault: {:?}, \
             vault_is_customer: {:?}, allow_customer_vaults: {:?}, confirmed_close: {:?}, \
             confirmed_customer_data: {:?} }}",
            self.mode,
            redacted_key(self.key.is_some()),
            self.freellm_url,
            self.vault,
            self.vault_is_customer,
            self.allow_customer_vaults,
            self.confirmed_close,
            self.confirmed_customer_data,
        )
    }
}

/// Whether launching `vault` with FreeLLM counts as touching customer data. Per the plan's
/// Decisions section, an unknown vault (`None`, e.g. nothing resolved from `obsidian.json` yet)
/// counts as customer data: nothing is known about it, so it is treated as the worst case, same
/// as a vault explicitly marked as a customer vault.
pub fn is_customer_for_launch(settings: &crate::settings::Settings, vault: Option<&str>) -> bool {
    match vault {
        None => true,
        Some(path) => settings.vault_is_customer(path),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchOutcome {
    Started,
    /// Obsidian runs and the user has not agreed to close it yet.
    NeedsConfirmation,
    /// Obsidian did not exit within the wait time; nothing was started.
    CloseTimedOut,
    /// The process check itself failed (tool blocked, error exit). Nothing was closed or started,
    /// because "unknown" must never be treated as "not running".
    ProcessCheckFailed,
    MissingKey,
    /// The process could not be started.
    ObsidianNotFound,
    /// The Obsidian executable could not be resolved from the settings or the automatic search.
    /// Nothing was closed or started.
    ObsidianUnavailable(PathError),
    /// FreeLLM's local proxy did not answer the TCP preflight. Nothing was closed or started.
    FreeLlmNotRunning,
    /// Nothing answered and FreeLLMAPI does not seem to be installed. Nothing was closed or started.
    FreeLlmNotInstalled,
    /// The FreeLLM URL text does not parse as a local proxy address. Nothing was closed or started.
    FreeLlmUrlInvalid,
    /// FreeLLM would open a vault with customer data and the user has not switched that on.
    /// Nothing was closed or started.
    VaultBlocked,
    /// FreeLLM would open a vault with customer data; the switch is on but this specific launch
    /// has not been confirmed yet. Nothing was closed or started.
    NeedsCustomerConfirmation,
    /// `close_obsidian` confirmed Obsidian is no longer running (or was never running).
    Closed,
}

/// OS access, abstracted so the launch logic is testable without touching real processes.
pub trait System {
    /// Whether a process with this image name (e.g. `Obsidian.exe`) runs. `Err` means the check
    /// itself failed; callers must fail closed.
    fn obsidian_running(&self, image: &str) -> io::Result<bool>;
    /// Polite close request (no force).
    fn request_close(&self, image: &str);
    /// Start `exe` without waiting, applying the environment and vault argument described by
    /// `spec` to the child only. See `child_env_ops`.
    fn spawn(&self, exe: &Path, spec: &LaunchSpec) -> io::Result<()>;
    /// Finds the Obsidian executable from the current settings (called at every launch).
    fn resolve_obsidian(&self) -> Result<PathBuf, PathError>;
    fn sleep(&self, d: Duration);
    /// TCP preflight for the FreeLLM proxy at `url`. Real impl: `freellm::preflight(url, 1 s)`.
    fn tcp_reachable(&self, url: &LocalUrl) -> bool;
    /// Whether FreeLLMAPI seems to be installed here. Real impl: `freellm::installed`.
    fn freellm_installed(&self) -> bool;
}

const CLOSE_POLLS: u32 = 20;
const CLOSE_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Requests a polite close and polls until Obsidian is confirmed gone, or the poll budget runs
/// out. `Ok(())` once `obsidian_running` answers `Ok(false)`; `Err(CloseTimedOut)` if the budget
/// is exhausted first. An unknown answer (`Err`) during the wait counts as "still running" (same
/// rule as everywhere else: unknown must never be treated as "not running"), so it can only ever
/// end in a timeout here, never in a silent "closed". Shared by `launch` and `close_obsidian` so
/// the poll loop exists exactly once.
fn request_close_and_wait(sys: &dyn System, image: &str) -> Result<(), LaunchOutcome> {
    sys.request_close(image);
    for _ in 0..CLOSE_POLLS {
        sys.sleep(CLOSE_POLL_INTERVAL);
        if matches!(sys.obsidian_running(image), Ok(false)) {
            return Ok(());
        }
    }
    Err(LaunchOutcome::CloseTimedOut)
}

/// The outcome for a launch without its key. Someone who never installed FreeLLMAPI has no key
/// either, and "store a key" would not help them: say "not installed" when there is neither an
/// installation nor a server answering.
fn missing_key(sys: &dyn System, req: &LaunchRequest) -> LaunchOutcome {
    if req.mode == Mode::FreeLlm
        && !sys.freellm_installed()
        && freellm::parse_local_url(req.freellm_url.unwrap_or(freellm::DEFAULT_URL))
            .is_ok_and(|url| !sys.tcp_reachable(&url))
    {
        return LaunchOutcome::FreeLlmNotInstalled;
    }
    LaunchOutcome::MissingKey
}

/// Decides and runs a launch. `launch` is the only place that turns `req`'s flags into a
/// decision; everything else only ever passes them through.
///
/// Order for FreeLlm, all before anything is closed: resolve the exe, key present (`MissingKey`),
/// URL parse (`FreeLlmUrlInvalid`), the customer-data gate (`VaultBlocked` /
/// `NeedsCustomerConfirmation`), the TCP preflight (`FreeLlmNotRunning`) — only then the existing
/// running check, close and spawn. Every one of those checks can fail without Obsidian ever being
/// asked to close.
pub fn launch(sys: &dyn System, req: &LaunchRequest) -> LaunchOutcome {
    // Resolve first: an unusable setting must never lead to closing a running Obsidian.
    let exe = match sys.resolve_obsidian() {
        Ok(exe) => exe,
        Err(e) => return LaunchOutcome::ObsidianUnavailable(e),
    };
    let image = match checked_image_name(&exe) {
        Ok(n) => n,
        Err(e) => return LaunchOutcome::ObsidianUnavailable(e),
    };
    // Resolve the key first so a missing key never leads to closing Obsidian. `MissingKey` is
    // reused here for a missing FreeLLM auth token.
    let resolved_key = match req.mode {
        Mode::Max => None,
        Mode::ApiKey | Mode::FreeLlm => match req.key.filter(|k| !k.is_empty()) {
            Some(k) => Some(k),
            None => return missing_key(sys, req),
        },
    };

    // FreeLlm-only checks: URL parse, customer-data gate, TCP preflight. None of these ever
    // touches a running Obsidian; `canonical_url` is kept alive for the `spawn` call below.
    let canonical_url = if req.mode == Mode::FreeLlm {
        // `None` = no address stored: use the default, exactly as the settings doc and the drawer's
        // placeholder promise.
        let url = match freellm::parse_local_url(req.freellm_url.unwrap_or(freellm::DEFAULT_URL)) {
            Ok(u) => u,
            Err(_) => return LaunchOutcome::FreeLlmUrlInvalid,
        };

        if req.vault_is_customer {
            if !req.allow_customer_vaults {
                return LaunchOutcome::VaultBlocked;
            }
            if !req.confirmed_customer_data {
                return LaunchOutcome::NeedsCustomerConfirmation;
            }
        }

        if !sys.tcp_reachable(&url) {
            return if sys.freellm_installed() {
                LaunchOutcome::FreeLlmNotRunning
            } else {
                LaunchOutcome::FreeLlmNotInstalled
            };
        }

        Some(url.to_base_url())
    } else {
        None
    };

    let running = match sys.obsidian_running(&image) {
        Ok(r) => r,
        Err(_) => return LaunchOutcome::ProcessCheckFailed,
    };
    if running {
        if !req.confirmed_close {
            return LaunchOutcome::NeedsConfirmation;
        }
        if let Err(outcome) = request_close_and_wait(sys, &image) {
            return outcome;
        }
    }

    let spec = LaunchSpec { mode: req.mode, key: resolved_key, base_url: canonical_url.as_deref(), vault: req.vault };
    match sys.spawn(&exe, &spec) {
        Ok(()) => LaunchOutcome::Started,
        Err(_) => LaunchOutcome::ObsidianNotFound,
    }
}

/// Hands `target` (a vault folder or `CHOOSE_VAULT`) to Obsidian without ever closing it: a
/// running Obsidian opens one more window and keeps the billing route it was started with, so the
/// caller must only use this when that route is the subscription.
pub fn open_in_running(sys: &dyn System, target: &str) -> LaunchOutcome {
    let exe = match sys.resolve_obsidian() {
        Ok(exe) => exe,
        Err(e) => return LaunchOutcome::ObsidianUnavailable(e),
    };
    if let Err(e) = checked_image_name(&exe) {
        return LaunchOutcome::ObsidianUnavailable(e);
    }
    let spec = LaunchSpec { mode: Mode::Max, key: None, base_url: None, vault: Some(target) };
    match sys.spawn(&exe, &spec) {
        Ok(()) => LaunchOutcome::Started,
        Err(_) => LaunchOutcome::ObsidianNotFound,
    }
}

/// Closes Obsidian (if it is running) without starting anything. Unlike `launch`, this never asks
/// for confirmation: the caller (a dedicated "close" action in the UI) already has it.
pub fn close_obsidian(sys: &dyn System) -> LaunchOutcome {
    let exe = match sys.resolve_obsidian() {
        Ok(exe) => exe,
        Err(e) => return LaunchOutcome::ObsidianUnavailable(e),
    };
    let image = match checked_image_name(&exe) {
        Ok(n) => n,
        Err(e) => return LaunchOutcome::ObsidianUnavailable(e),
    };
    let running = match sys.obsidian_running(&image) {
        Ok(r) => r,
        Err(_) => return LaunchOutcome::ProcessCheckFailed,
    };
    if !running {
        return LaunchOutcome::Closed;
    }
    match request_close_and_wait(sys, &image) {
        Ok(()) => LaunchOutcome::Closed,
        Err(outcome) => outcome,
    }
}

/// One change to the child's environment.
#[derive(Clone, PartialEq, Eq)]
pub enum EnvOp {
    Set(&'static str, String),
    Remove(&'static str),
}

// Manual Debug: the value of `Set` is the API key and must never show up in any output.
impl std::fmt::Debug for EnvOp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            EnvOp::Set(name, _) => write!(f, "Set({name}, <redacted>)"),
            EnvOp::Remove(name) => write!(f, "Remove({name})"),
        }
    }
}

/// The environment changes for the Obsidian child, computed from `spec.mode`:
/// - `Max`: remove `ANTHROPIC_API_KEY`, remove `ANTHROPIC_AUTH_TOKEN`.
/// - `ApiKey`: set `ANTHROPIC_API_KEY` from `spec.key`, remove `ANTHROPIC_AUTH_TOKEN`.
/// - `FreeLlm`: remove `ANTHROPIC_API_KEY`, set `ANTHROPIC_AUTH_TOKEN` from `spec.key`, set
///   `ANTHROPIC_BASE_URL` from `spec.base_url`.
///
/// `ANTHROPIC_BASE_URL` gets no op at all (not even a no-op) outside `FreeLlm`: the
/// routing-warning banner treats a user-set `ANTHROPIC_BASE_URL` as "already routing elsewhere",
/// and this app must never clear or fight that in `Max`/`ApiKey` mode.
pub fn child_env_ops(spec: &LaunchSpec) -> Vec<EnvOp> {
    let mut ops = Vec::new();
    match spec.mode {
        Mode::Max => {
            ops.push(EnvOp::Remove("ANTHROPIC_API_KEY"));
            ops.push(EnvOp::Remove("ANTHROPIC_AUTH_TOKEN"));
        }
        Mode::ApiKey => {
            match spec.key {
                Some(k) => ops.push(EnvOp::Set("ANTHROPIC_API_KEY", k.to_string())),
                None => ops.push(EnvOp::Remove("ANTHROPIC_API_KEY")),
            }
            ops.push(EnvOp::Remove("ANTHROPIC_AUTH_TOKEN"));
        }
        Mode::FreeLlm => {
            ops.push(EnvOp::Remove("ANTHROPIC_API_KEY"));
            match spec.key {
                Some(k) => ops.push(EnvOp::Set("ANTHROPIC_AUTH_TOKEN", k.to_string())),
                None => ops.push(EnvOp::Remove("ANTHROPIC_AUTH_TOKEN")),
            }
            if let Some(url) = spec.base_url {
                ops.push(EnvOp::Set("ANTHROPIC_BASE_URL", url.to_string()));
            }
        }
    }
    ops
}

/// Variables that reroute traffic or billing. They are left untouched (a deliberate setup),
/// but the window names them.
pub const ROUTING_ENV_VARS: [&str; 4] = [
    "ANTHROPIC_BASE_URL",
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
];

/// Names (never values) of the routing variables that are set to a non-empty value.
pub fn routing_env_names(env: &dyn Fn(&str) -> Option<String>) -> Vec<&'static str> {
    ROUTING_ENV_VARS
        .iter()
        .copied()
        .filter(|n| env(n).is_some_and(|v| !v.trim().is_empty()))
        .collect()
}

/// Maps a finished `tasklist` run to an answer. Exit 0 with the "no tasks" INFORMATION text
/// is "not running"; any non-zero status is a failed check.
fn tasklist_answer(success: bool, stdout: &str, image: &str) -> io::Result<bool> {
    if !success {
        return Err(io::Error::other("tasklist failed"));
    }
    Ok(lists_image(stdout, image))
}

/// Real implementation using fixed-path Windows tools (Git Bash on PATH would shadow e.g. `find`).
pub struct WindowsSystem {
    /// `settings.json`, read at every call so a changed Obsidian path applies without a restart.
    pub settings_path: Option<PathBuf>,
}

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;

impl WindowsSystem {
    fn system32_tool(name: &str) -> PathBuf {
        let root = crate::proc_env::windows_dir().unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
        root.join("System32").join(name)
    }

    /// Image name for process checks: from the resolved exe, else the default name. `None` when the
    /// answer is unknown (unreadable settings file, unusable file name): the caller keeps its last state.
    pub fn current_image_name(&self) -> Option<String> {
        match self.resolve_obsidian() {
            Ok(p) => checked_image_name(&p).ok(),
            Err(PathError::SettingsUnreadable(_)) => None,
            Err(_) => Some(DEFAULT_IMAGE_NAME.to_string()),
        }
    }
}

/// The command that starts Obsidian: environment changes on the child only (this process's
/// environment stays untouched), and the working directory is Obsidian's own folder, so the child
/// does not hold our install folder (`{app}` after a self-update) open. When `spec.vault` is
/// `Some`, it is passed as a single extra argument.
fn obsidian_command(exe: &Path, spec: &LaunchSpec) -> Command {
    use std::os::windows::process::CommandExt;
    let mut cmd = Command::new(exe);
    for op in child_env_ops(spec) {
        match op {
            EnvOp::Set(name, value) => {
                cmd.env(name, value);
            }
            EnvOp::Remove(name) => {
                cmd.env_remove(name);
            }
        }
    }
    // A path without a parent keeps the old behaviour (inherit the working directory).
    if let Some(dir) = exe.parent().filter(|d| !d.as_os_str().is_empty()) {
        cmd.current_dir(dir);
    }
    if let Some(vault) = spec.vault {
        cmd.arg(crate::vaults::launch_arg(vault));
    }
    cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd
}

/// True if a `tasklist /fo csv /nh` line has exactly this image name as its first quoted field
/// (case-insensitive, whole name). `Obsidian.exe` does not match `NotObsidian.exe`, and names
/// longer than 25 characters are compared in full.
fn lists_image(tasklist_stdout: &str, image: &str) -> bool {
    let image = image.to_lowercase();
    tasklist_stdout.lines().any(|line| {
        line.trim()
            .strip_prefix('"')
            .and_then(|rest| rest.split('"').next())
            .is_some_and(|first| first.to_lowercase() == image)
    })
}

#[cfg(windows)]
impl System for WindowsSystem {
    fn obsidian_running(&self, image: &str) -> io::Result<bool> {
        use std::os::windows::process::CommandExt;
        if !is_safe_image(image) {
            return Err(io::Error::other("unsafe image name"));
        }
        let out = Command::new(Self::system32_tool("tasklist.exe"))
            .args(["/fi", &format!("imagename eq {image}"), "/fo", "csv", "/nh"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        tasklist_answer(out.status.success(), &String::from_utf8_lossy(&out.stdout), image)
    }

    fn request_close(&self, image: &str) {
        use std::os::windows::process::CommandExt;
        if !is_safe_image(image) {
            return;
        }
        // No /f: Obsidian gets the chance to save and exit on its own.
        let _ = Command::new(Self::system32_tool("taskkill.exe"))
            .args(["/im", image])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }

    fn spawn(&self, exe: &Path, spec: &LaunchSpec) -> io::Result<()> {
        // Dropping the child handle does not kill it; we do not wait for Obsidian.
        obsidian_command(exe, spec).spawn().map(drop)
    }

    fn resolve_obsidian(&self) -> Result<PathBuf, PathError> {
        let mut configured = None;
        if let Some(path) = &self.settings_path {
            // A missing file is normal (defaults); a broken one must not silently mean "search".
            let (settings, error) = crate::settings::load(path);
            if error.is_some() {
                return Err(PathError::SettingsUnreadable(path.clone()));
            }
            configured = settings.obsidian_path;
        }
        resolve_obsidian(configured.as_deref(), &real_env, &|p| p.is_file())
    }

    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }

    fn tcp_reachable(&self, url: &LocalUrl) -> bool {
        freellm::preflight(url, Duration::from_secs(1))
    }

    fn freellm_installed(&self) -> bool {
        freellm::installed_here()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_tools_do_not_follow_the_environment() {
        // Changing variables in this process would race the other tests, so a child gets them.
        if std::env::var_os("CU_SPOOFED").is_some() {
            let tool = WindowsSystem::system32_tool("tasklist.exe");
            assert!(tool.is_file() && !tool.starts_with(r"C:\spoofed"), "{tool:?}");
            return;
        }
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "launcher::tests::system_tools_do_not_follow_the_environment"])
            .env("CU_SPOOFED", "1")
            .env("SystemRoot", r"C:\spoofed")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
    }
    use std::cell::{Cell, RefCell};

    /// Owned copy of a `LaunchSpec` as received by `FakeSystem::spawn`, kept past the call's
    /// lifetime. Same redaction discipline as `LaunchSpec` itself: `key` never appears in `Debug`.
    #[derive(Clone)]
    struct RecordedSpec {
        mode: Mode,
        key: Option<String>,
        base_url: Option<String>,
        vault: Option<String>,
    }

    impl std::fmt::Debug for RecordedSpec {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "RecordedSpec {{ mode: {:?}, key: {}, base_url: {:?}, vault: {:?} }}",
                self.mode,
                redacted_key(self.key.is_some()),
                self.base_url,
                self.vault,
            )
        }
    }

    /// Records calls. `running_polls` = how many `obsidian_running` calls still report true
    /// (u32::MAX = never exits).
    struct FakeSystem {
        /// When set, `obsidian_running` fails once `fail_after` successful calls are used up.
        fail_check: Cell<bool>,
        fail_after: Cell<u32>,
        resolve: Result<PathBuf, PathError>,
        /// Image names passed to `obsidian_running` / `request_close`.
        images: RefCell<Vec<String>>,
        spawned: RefCell<Vec<PathBuf>>,
        spawned_specs: RefCell<Vec<RecordedSpec>>,
        running_polls: Cell<u32>,
        calls: RefCell<Vec<String>>,
        slept: Cell<u32>,
        /// What `tcp_reachable` answers. Defaults to `true` (FreeLLM proxy running) so tests that
        /// are not about the preflight itself do not have to set it.
        reachable: Cell<bool>,
        /// What `freellm_installed` answers. Defaults to `true`.
        installed: Cell<bool>,
    }

    impl FakeSystem {
        fn new(exists: bool, running_polls: u32) -> Self {
            Self {
                fail_check: Cell::new(false),
                fail_after: Cell::new(0),
                resolve: if exists {
                    Ok(PathBuf::from(r"C:\Obsidian\Obsidian.exe"))
                } else {
                    Err(PathError::ObsidianNotFound { searched: vec![] })
                },
                images: RefCell::new(Vec::new()),
                spawned: RefCell::new(Vec::new()),
                spawned_specs: RefCell::new(Vec::new()),
                running_polls: Cell::new(running_polls),
                calls: RefCell::new(Vec::new()),
                slept: Cell::new(0),
                reachable: Cell::new(true),
                installed: Cell::new(true),
            }
        }
        fn calls(&self) -> Vec<String> {
            self.calls.borrow().clone()
        }
        fn count(&self, prefix: &str) -> usize {
            self.calls.borrow().iter().filter(|c| c.starts_with(prefix)).count()
        }
        /// The `LaunchSpec` (as owned data) from the most recent `spawn` call.
        fn last_spec(&self) -> RecordedSpec {
            self.spawned_specs.borrow().last().cloned().expect("spawn was not called")
        }
    }

    impl System for FakeSystem {
        fn obsidian_running(&self, image: &str) -> io::Result<bool> {
            self.images.borrow_mut().push(image.to_string());
            if self.fail_check.get() {
                let left = self.fail_after.get();
                if left == 0 {
                    return Err(io::Error::other("blocked"));
                }
                self.fail_after.set(left - 1);
            }
            let n = self.running_polls.get();
            if n == 0 {
                return Ok(false);
            }
            if n != u32::MAX {
                self.running_polls.set(n - 1);
            }
            Ok(true)
        }
        fn request_close(&self, image: &str) {
            self.images.borrow_mut().push(image.to_string());
            self.calls.borrow_mut().push("close".into());
        }
        fn spawn(&self, exe: &Path, spec: &LaunchSpec) -> io::Result<()> {
            self.spawned.borrow_mut().push(exe.to_path_buf());
            self.spawned_specs.borrow_mut().push(RecordedSpec {
                mode: spec.mode,
                key: spec.key.map(str::to_string),
                base_url: spec.base_url.map(str::to_string),
                vault: spec.vault.map(str::to_string),
            });
            self.calls.borrow_mut().push("spawn".to_string());
            Ok(())
        }
        fn resolve_obsidian(&self) -> Result<PathBuf, PathError> {
            self.resolve.clone()
        }
        fn sleep(&self, _d: Duration) {
            self.slept.set(self.slept.get() + 1);
        }
        fn tcp_reachable(&self, _url: &LocalUrl) -> bool {
            self.calls.borrow_mut().push("tcp_reachable".to_string());
            self.reachable.get()
        }
        fn freellm_installed(&self) -> bool {
            self.installed.get()
        }
    }

    const FAKE_KEY: &str = "sk-ant-test-NICHTECHT-1234";
    const FAKE_FREELLM_KEY: &str = "freellm-key-test-NICHTECHT-1234";

    /// Builds a `LaunchRequest` for the pre-existing Max/ApiKey tests: no FreeLLM, no vault.
    /// Mirrors the minimal shim at the `ui/mod.rs` call site (Task 11 replaces that shim with
    /// real UI state; this helper only exists to keep these older tests readable).
    fn plain_req(mode: Mode, key: Option<&str>, confirmed_close: bool) -> LaunchRequest<'_> {
        LaunchRequest {
            mode,
            key,
            freellm_url: None,
            vault: None,
            vault_is_customer: false,
            allow_customer_vaults: false,
            confirmed_close,
            confirmed_customer_data: false,
        }
    }

    #[test]
    fn open_in_running_never_closes_obsidian() {
        let sys = FakeSystem::new(true, u32::MAX);
        assert_eq!(open_in_running(&sys, r"C:\Vaults\Shop"), LaunchOutcome::Started);
        assert_eq!(sys.calls(), vec!["spawn"]);
        assert_eq!(sys.last_spec().mode, Mode::Max);
        assert_eq!(sys.last_spec().key, None);
        assert_eq!(sys.last_spec().vault.as_deref(), Some(r"C:\Vaults\Shop"));
    }

    #[test]
    fn a_missing_exe_is_reported() {
        let sys = FakeSystem::new(false, 0);
        assert!(matches!(open_in_running(&sys, r"C:\Vaults\Shop"), LaunchOutcome::ObsidianUnavailable(_)));
        assert!(sys.calls().is_empty());
    }

    #[test]
    fn the_chooser_counts_as_a_customer_vault() {
        let settings = crate::settings::Settings::default();
        assert!(is_customer_for_launch(&settings, Some(crate::vaults::CHOOSE_VAULT)));
    }

    #[test]
    fn not_running_spawns_directly() {
        let sys = FakeSystem::new(true, 0);
        assert_eq!(launch(&sys, &plain_req(Mode::Max, None, false)), LaunchOutcome::Started);
        assert_eq!(sys.calls(), vec!["spawn"]);
    }

    #[test]
    fn running_without_confirmation_does_not_close_or_spawn() {
        let sys = FakeSystem::new(true, u32::MAX);
        let out = launch(&sys, &plain_req(Mode::Max, None, false));
        assert_eq!(out, LaunchOutcome::NeedsConfirmation);
        assert_eq!(sys.count("close"), 0);
        assert_eq!(sys.count("spawn"), 0);
    }

    #[test]
    fn confirmed_closes_then_spawns() {
        // Running at the first check, still running after the close request once, then gone.
        let sys = FakeSystem::new(true, 3);
        let out = launch(&sys, &plain_req(Mode::Max, None, true));
        assert_eq!(out, LaunchOutcome::Started);
        assert_eq!(sys.calls(), vec!["close", "spawn"]);
        assert!(sys.slept.get() >= 1);
    }

    #[test]
    fn close_timeout_never_spawns() {
        let sys = FakeSystem::new(true, u32::MAX);
        let out = launch(&sys, &plain_req(Mode::Max, None, true));
        assert_eq!(out, LaunchOutcome::CloseTimedOut);
        assert_eq!(sys.count("close"), 1);
        assert_eq!(sys.count("spawn"), 0);
        assert_eq!(sys.slept.get(), 20, "polls once per second, 20 times");
    }

    #[test]
    fn apikey_mode_without_key_is_missing_key() {
        let sys = FakeSystem::new(true, 0);
        assert_eq!(launch(&sys, &plain_req(Mode::ApiKey, None, false)), LaunchOutcome::MissingKey);
        assert_eq!(launch(&sys, &plain_req(Mode::ApiKey, Some(""), false)), LaunchOutcome::MissingKey);
        assert!(sys.calls().is_empty());
    }

    #[test]
    fn missing_key_never_closes_running_obsidian() {
        let sys = FakeSystem::new(true, u32::MAX);
        assert_eq!(launch(&sys, &plain_req(Mode::ApiKey, None, true)), LaunchOutcome::MissingKey);
        assert!(sys.calls().is_empty());
    }

    #[test]
    fn max_mode_spawns_without_key_even_if_key_given() {
        let sys = FakeSystem::new(true, 0);
        let out = launch(&sys, &plain_req(Mode::Max, Some(FAKE_KEY), false));
        assert_eq!(out, LaunchOutcome::Started);
        assert_eq!(sys.calls(), vec!["spawn"]);
        assert_eq!(sys.last_spec().mode, Mode::Max);
        assert_eq!(sys.last_spec().key, None, "Max must never pass a key to spawn, even if one was given");
    }

    #[test]
    fn apikey_mode_passes_key_to_spawn() {
        let sys = FakeSystem::new(true, 0);
        let out = launch(&sys, &plain_req(Mode::ApiKey, Some(FAKE_KEY), false));
        assert_eq!(out, LaunchOutcome::Started);
        assert_eq!(sys.calls(), vec!["spawn"]);
        assert_eq!(sys.last_spec().mode, Mode::ApiKey);
        assert_eq!(sys.last_spec().key, Some(FAKE_KEY.to_string()));
    }

    #[test]
    fn freellm_not_running_starts_and_closes_nothing() {
        // Obsidian is (and stays) "running" and the user already confirmed closing it, but the
        // FreeLLM proxy itself is not reachable: launch must fail before ever touching Obsidian.
        let sys = FakeSystem::new(true, u32::MAX);
        sys.reachable.set(false);
        let req = LaunchRequest {
            mode: Mode::FreeLlm,
            key: Some(FAKE_FREELLM_KEY),
            freellm_url: Some("http://127.0.0.1:31415"),
            vault: None,
            vault_is_customer: false,
            allow_customer_vaults: true,
            confirmed_close: true,
            confirmed_customer_data: true,
        };
        assert_eq!(launch(&sys, &req), LaunchOutcome::FreeLlmNotRunning);
        assert_eq!(sys.count("spawn"), 0);
        assert_eq!(sys.count("close"), 0);
    }

    #[test]
    fn freellm_unreachable_and_not_installed_says_not_installed() {
        let sys = FakeSystem::new(true, 1);
        sys.reachable.set(false);
        sys.installed.set(false);
        assert_eq!(launch(&sys, &freellm_req(Some(FAKE_FREELLM_KEY))), LaunchOutcome::FreeLlmNotInstalled);
        assert_eq!(sys.count("spawn"), 0);
        assert_eq!(sys.count("close"), 0);
    }

    #[test]
    fn freellm_missing_key_and_nothing_installed_says_not_installed() {
        let sys = FakeSystem::new(true, 0);
        sys.reachable.set(false);
        sys.installed.set(false);
        assert_eq!(launch(&sys, &freellm_req(None)), LaunchOutcome::FreeLlmNotInstalled);
        assert!(sys.spawned.borrow().is_empty());
    }

    #[test]
    fn a_running_server_counts_even_without_a_local_install() {
        // Self-hosted or installed elsewhere: whatever answers the preflight is good enough.
        let sys = FakeSystem::new(true, 0);
        sys.installed.set(false);
        assert_eq!(launch(&sys, &freellm_req(None)), LaunchOutcome::MissingKey);
        assert_eq!(launch(&sys, &freellm_req(Some(FAKE_FREELLM_KEY))), LaunchOutcome::Started);
    }

    #[test]
    fn a_missing_api_key_is_never_reported_as_freellm_not_installed() {
        let sys = FakeSystem::new(true, 0);
        sys.reachable.set(false);
        sys.installed.set(false);
        let req = LaunchRequest { mode: Mode::ApiKey, ..freellm_req(None) };
        assert_eq!(launch(&sys, &req), LaunchOutcome::MissingKey);
        assert_eq!(sys.count("tcp_reachable"), 0);
    }

    fn freellm_req(key: Option<&str>) -> LaunchRequest<'_> {
        LaunchRequest {
            mode: Mode::FreeLlm,
            key,
            freellm_url: Some("http://127.0.0.1:31415"),
            vault: None,
            vault_is_customer: false,
            allow_customer_vaults: true,
            confirmed_close: true,
            confirmed_customer_data: true,
        }
    }

    #[test]
    fn freellm_missing_key_is_missing_key_before_preflight() {
        let sys = FakeSystem::new(true, 0);
        let req = LaunchRequest {
            mode: Mode::FreeLlm,
            key: None,
            freellm_url: Some("http://127.0.0.1:31415"),
            vault: None,
            vault_is_customer: false,
            allow_customer_vaults: true,
            confirmed_close: true,
            confirmed_customer_data: true,
        };
        assert_eq!(launch(&sys, &req), LaunchOutcome::MissingKey);
        assert_eq!(sys.count("tcp_reachable"), 0, "preflight must not run before the key check");
        assert!(sys.calls().is_empty());
    }

    #[test]
    fn freellm_rejects_foreign_url_even_if_ui_let_it_through() {
        let sys = FakeSystem::new(true, 0);
        let req = LaunchRequest {
            mode: Mode::FreeLlm,
            key: Some(FAKE_FREELLM_KEY),
            freellm_url: Some("http://evil.test"),
            vault: None,
            vault_is_customer: false,
            allow_customer_vaults: true,
            confirmed_close: true,
            confirmed_customer_data: true,
        };
        assert_eq!(launch(&sys, &req), LaunchOutcome::FreeLlmUrlInvalid);
        assert_eq!(sys.count("spawn"), 0);
        assert_eq!(sys.count("tcp_reachable"), 0, "an invalid URL must never reach the preflight");
    }

    #[test]
    fn customer_vault_blocked_when_switch_off() {
        let sys = FakeSystem::new(true, 0);
        let req = LaunchRequest {
            mode: Mode::FreeLlm,
            key: Some(FAKE_FREELLM_KEY),
            freellm_url: Some("http://127.0.0.1:31415"),
            vault: Some(r"C:\Vaults\Customer"),
            vault_is_customer: true,
            allow_customer_vaults: false,
            confirmed_close: true,
            // Irrelevant here: the switch being off blocks regardless of a per-launch confirmation.
            confirmed_customer_data: true,
        };
        assert_eq!(launch(&sys, &req), LaunchOutcome::VaultBlocked);
        assert_eq!(sys.count("spawn"), 0);
        assert_eq!(sys.count("close"), 0);
        assert_eq!(sys.count("tcp_reachable"), 0);
    }

    #[test]
    fn customer_vault_needs_confirmation_when_switch_on() {
        let sys = FakeSystem::new(true, 0);
        let mut req = LaunchRequest {
            mode: Mode::FreeLlm,
            key: Some(FAKE_FREELLM_KEY),
            freellm_url: Some("http://127.0.0.1:31415"),
            vault: Some(r"C:\Vaults\Customer"),
            vault_is_customer: true,
            allow_customer_vaults: true,
            confirmed_close: true,
            confirmed_customer_data: false,
        };
        assert_eq!(launch(&sys, &req), LaunchOutcome::NeedsCustomerConfirmation);
        assert_eq!(sys.count("spawn"), 0);

        req.confirmed_customer_data = true;
        assert_eq!(launch(&sys, &req), LaunchOutcome::Started);
        assert_eq!(sys.count("spawn"), 1);
    }

    #[test]
    fn is_customer_for_launch_defers_known_vaults_to_settings() {
        let mut settings = crate::settings::Settings::default();
        let path = r"C:\Vaults\NonCustomer";
        settings.set_vault_customer(path, false);
        assert!(!is_customer_for_launch(&settings, Some(path)), "listed as non-customer");
        assert!(is_customer_for_launch(&settings, Some(r"C:\Vaults\Other")), "unlisted path is customer");
        assert!(is_customer_for_launch(&settings, None), "no vault at all is customer");
    }

    #[test]
    fn unknown_vault_blocks_freellm_like_a_customer_vault() {
        let settings = crate::settings::Settings::default();
        let vault_is_customer = is_customer_for_launch(&settings, None);
        assert!(vault_is_customer, "an unknown vault must count as customer data");

        let sys = FakeSystem::new(true, 0);
        let req = LaunchRequest {
            mode: Mode::FreeLlm,
            key: Some(FAKE_FREELLM_KEY),
            freellm_url: Some("http://127.0.0.1:31415"),
            vault: None,
            vault_is_customer,
            allow_customer_vaults: false,
            confirmed_close: true,
            confirmed_customer_data: true,
        };
        assert_eq!(launch(&sys, &req), LaunchOutcome::VaultBlocked);
        assert_eq!(sys.count("spawn"), 0);
    }

    #[test]
    fn non_customer_vault_starts() {
        let sys = FakeSystem::new(true, 0);
        let req = LaunchRequest {
            mode: Mode::FreeLlm,
            key: Some(FAKE_FREELLM_KEY),
            freellm_url: Some("http://127.0.0.1:31415"),
            vault: Some(r"C:\Vaults\NonCustomer"),
            vault_is_customer: false,
            allow_customer_vaults: false,
            confirmed_close: true,
            confirmed_customer_data: false,
        };
        assert_eq!(launch(&sys, &req), LaunchOutcome::Started);
        assert_eq!(sys.count("spawn"), 1);
    }

    #[test]
    fn max_and_api_key_ignore_the_customer_flag() {
        // A customer vault with the switch off would block FreeLlm, but Max/ApiKey never consult
        // the gate at all: the flag only ever matters for FreeLlm.
        for mode in [Mode::Max, Mode::ApiKey] {
            let sys = FakeSystem::new(true, 0);
            let req = LaunchRequest {
                mode,
                key: if mode == Mode::ApiKey { Some(FAKE_KEY) } else { None },
                freellm_url: None,
                vault: Some(r"C:\Vaults\Customer"),
                vault_is_customer: true,
                allow_customer_vaults: false,
                confirmed_close: true,
                confirmed_customer_data: false,
            };
            assert_eq!(launch(&sys, &req), LaunchOutcome::Started, "{mode:?}");
            assert_eq!(sys.count("spawn"), 1, "{mode:?}");
        }
    }

    #[test]
    fn spawn_receives_vault_mode_and_url() {
        let sys = FakeSystem::new(true, 0);
        let req = LaunchRequest {
            mode: Mode::FreeLlm,
            key: Some(FAKE_FREELLM_KEY),
            // Trailing slash: `spawn` must receive the *canonical* base URL, without it.
            freellm_url: Some("http://localhost:31415/"),
            vault: Some(r"C:\Vaults\Mine"),
            vault_is_customer: false,
            allow_customer_vaults: false,
            confirmed_close: false,
            confirmed_customer_data: false,
        };
        assert_eq!(launch(&sys, &req), LaunchOutcome::Started);
        let spec = sys.last_spec();
        assert_eq!(spec.mode, Mode::FreeLlm);
        assert_eq!(spec.key, Some(FAKE_FREELLM_KEY.to_string()), "the FreeLLM key reaches spawn");
        assert_eq!(spec.vault, Some(r"C:\Vaults\Mine".to_string()));
        assert_eq!(spec.base_url, Some("http://localhost:31415".to_string()));
    }

    #[test]
    fn freellm_with_no_stored_url_uses_default() {
        // `Settings.freellm_url: None` means "use the default address" (UI hint, settings doc).
        // `launch` must apply `freellm::DEFAULT_URL`, not fail on an empty string.
        let sys = FakeSystem::new(true, 0);
        let req = LaunchRequest {
            mode: Mode::FreeLlm,
            key: Some(FAKE_FREELLM_KEY),
            freellm_url: None,
            vault: Some(r"C:\Vaults\NonCustomer"),
            vault_is_customer: false,
            allow_customer_vaults: false,
            confirmed_close: false,
            confirmed_customer_data: false,
        };
        assert_eq!(launch(&sys, &req), LaunchOutcome::Started);
        assert_eq!(sys.count("tcp_reachable"), 1, "the preflight ran against the default address");
        assert_eq!(sys.last_spec().base_url, Some(freellm::DEFAULT_URL.to_string()));
    }

    #[test]
    fn running_obsidian_still_needs_confirmation_for_freellm() {
        // All FreeLlm-only pre-checks pass (key, URL, gate, preflight); only the existing
        // running-Obsidian check is left, and it must behave exactly as before.
        let sys = FakeSystem::new(true, u32::MAX);
        let req = LaunchRequest {
            mode: Mode::FreeLlm,
            key: Some(FAKE_FREELLM_KEY),
            freellm_url: Some("http://127.0.0.1:31415"),
            vault: None,
            vault_is_customer: false,
            allow_customer_vaults: false,
            confirmed_close: false,
            confirmed_customer_data: false,
        };
        assert_eq!(launch(&sys, &req), LaunchOutcome::NeedsConfirmation);
        assert_eq!(sys.count("close"), 0);
        assert_eq!(sys.count("spawn"), 0);
    }

    #[test]
    fn close_obsidian_closes_and_times_out_like_launch() {
        // Running once, then gone: closes successfully with exactly one close request.
        let sys = FakeSystem::new(true, 1);
        assert_eq!(close_obsidian(&sys), LaunchOutcome::Closed);
        assert_eq!(sys.calls(), vec!["close"]);

        // Never gone: times out with the same poll budget `launch` uses.
        let sys = FakeSystem::new(true, u32::MAX);
        assert_eq!(close_obsidian(&sys), LaunchOutcome::CloseTimedOut);
        assert_eq!(sys.count("close"), 1);
        assert_eq!(sys.slept.get(), 20);

        // Not running at all: nothing to close, no close request sent.
        let sys = FakeSystem::new(true, 0);
        assert_eq!(close_obsidian(&sys), LaunchOutcome::Closed);
        assert_eq!(sys.calls(), Vec::<String>::new());
    }

    #[test]
    fn missing_exe_reports_not_found() {
        let sys = FakeSystem::new(false, 0);
        assert!(matches!(
            launch(&sys, &plain_req(Mode::Max, None, true)),
            LaunchOutcome::ObsidianUnavailable(PathError::ObsidianNotFound { .. })
        ));
        assert!(sys.calls().is_empty());
    }

    #[test]
    fn unresolved_obsidian_is_reported_before_anything_is_closed() {
        let mut sys = FakeSystem::new(true, u32::MAX);
        sys.resolve = Err(PathError::ConfiguredMissing(PathBuf::from(r"D:\gone\Obsidian.exe")));
        let out = launch(&sys, &plain_req(Mode::Max, None, true));
        assert_eq!(out, LaunchOutcome::ObsidianUnavailable(PathError::ConfiguredMissing(PathBuf::from(r"D:\gone\Obsidian.exe"))));
        assert!(sys.calls().is_empty(), "nothing may be closed or started: {:?}", sys.calls());
    }

    #[test]
    fn unreadable_settings_and_unsafe_names_never_close_or_spawn() {
        let mut sys = FakeSystem::new(true, u32::MAX);
        sys.resolve = Err(PathError::SettingsUnreadable(PathBuf::from(r"C:\d\settings.json")));
        let out = launch(&sys, &plain_req(Mode::Max, None, true));
        assert!(matches!(out, LaunchOutcome::ObsidianUnavailable(PathError::SettingsUnreadable(_))));
        assert!(sys.calls().is_empty() && sys.images.borrow().is_empty());

        // A resolved path whose file name is a wildcard never reaches tasklist/taskkill.
        let mut sys = FakeSystem::new(true, u32::MAX);
        sys.resolve = Ok(PathBuf::from(r"C:\Tools\*.exe"));
        let out = launch(&sys, &plain_req(Mode::Max, None, true));
        assert!(matches!(out, LaunchOutcome::ObsidianUnavailable(PathError::UnsafeImageName(_))));
        assert!(sys.calls().is_empty() && sys.images.borrow().is_empty() && sys.spawned.borrow().is_empty());
    }

    #[test]
    fn real_system_refuses_a_broken_settings_file_but_accepts_a_missing_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let sys = WindowsSystem { settings_path: Some(path.clone()) };
        // Missing file: normal automatic search (the result depends on this machine, but is no settings error).
        assert!(!matches!(sys.resolve_obsidian(), Err(PathError::SettingsUnreadable(_))));
        assert!(sys.current_image_name().is_some());

        std::fs::write(&path, "{ broken").unwrap();
        assert_eq!(sys.resolve_obsidian(), Err(PathError::SettingsUnreadable(path.clone())));
        assert_eq!(sys.current_image_name(), None, "poller keeps its last state");

        // A relative path from a hand-edited file is refused as well.
        std::fs::write(&path, r#"{"obsidian_path": "Obsidian.exe"}"#).unwrap();
        assert!(matches!(sys.resolve_obsidian(), Err(PathError::NotAbsolute(_))));
    }

    #[test]
    fn renamed_exe_is_used_for_close_and_detection() {
        let mut sys = FakeSystem::new(true, 2);
        sys.resolve = Ok(PathBuf::from(r"C:\Tools\MyObs.exe"));
        assert_eq!(launch(&sys, &plain_req(Mode::Max, None, true)), LaunchOutcome::Started);
        assert_eq!(sys.calls(), vec!["close", "spawn"]);
        assert!(sys.images.borrow().iter().all(|i| i == "MyObs.exe"), "{:?}", sys.images.borrow());
        assert_eq!(*sys.spawned.borrow(), vec![PathBuf::from(r"C:\Tools\MyObs.exe")]);
    }

    #[test]
    fn tasklist_output_matching_is_case_insensitive() {
        let o = |s: &str| lists_image(s, "Obsidian.exe");
        let row = |n: &str| format!("\"{n}\",\"1234\",\"Console\",\"1\",\"150.000 K\"");
        assert!(o(&row("Obsidian.exe")));
        assert!(o(&row("OBSIDIAN.EXE")));
        assert!(o(&format!("\r\n{}\r\n", row("obsidian.exe"))));
        assert!(!o("INFO: No tasks are running which match the specified criteria."));
        assert!(!o("INFO: Es werden keine Aufgaben ausgeführt, die den angegebenen Kriterien entsprechen."));
        assert!(!o(""));
        // Only the exact image name counts, in either direction.
        assert!(!o(&row("NotObsidian.exe")));
        assert!(!o(&row("Obsidian.exe.bak")));
        // Names longer than 25 characters are compared in full.
        let long = "MyVeryLongRenamedObsidian123.exe";
        assert!(long.len() > 25);
        assert!(lists_image(&row(long), long));
        assert!(lists_image(&row(long), &long.to_uppercase()));
        assert!(!lists_image(&row(&long[..25]), long));
    }

    #[test]
    fn obsidian_starts_in_its_own_folder_and_falls_back_without_a_parent() {
        let max_spec = LaunchSpec { mode: Mode::Max, key: None, base_url: None, vault: None };
        let cmd = obsidian_command(Path::new(r"C:\Apps\Obsidian\Obsidian.exe"), &max_spec);
        assert_eq!(cmd.get_current_dir(), Some(Path::new(r"C:\Apps\Obsidian")));
        // No parent folder in the path: the working directory stays inherited (as before).
        assert_eq!(obsidian_command(Path::new("Obsidian.exe"), &max_spec).get_current_dir(), None);
        assert_eq!(obsidian_command(Path::new(""), &max_spec).get_current_dir(), None);
        // The environment edits still apply to the child, and the key is only set in API-key mode.
        let api_spec = LaunchSpec { mode: Mode::ApiKey, key: Some("sk-ant-test"), base_url: None, vault: None };
        let key = obsidian_command(Path::new(r"C:\Apps\Obsidian.exe"), &api_spec);
        assert!(key.get_envs().any(|(k, v)| k == "ANTHROPIC_API_KEY" && v.is_some()));
        let max = obsidian_command(Path::new(r"C:\Apps\Obsidian.exe"), &max_spec);
        assert!(max.get_envs().any(|(k, v)| k == "ANTHROPIC_API_KEY" && v.is_none()));
    }

    #[test]
    fn failed_process_check_closes_and_starts_nothing() {
        let sys = FakeSystem::new(true, 0);
        sys.fail_check.set(true);
        for confirmed in [false, true] {
            assert_eq!(launch(&sys, &plain_req(Mode::Max, None, confirmed)), LaunchOutcome::ProcessCheckFailed);
            assert_eq!(launch(&sys, &plain_req(Mode::ApiKey, Some(FAKE_KEY), confirmed)), LaunchOutcome::ProcessCheckFailed);
        }
        assert!(sys.calls().is_empty(), "{:?}", sys.calls());
    }

    #[test]
    fn check_failing_while_waiting_for_exit_ends_in_timeout_not_start() {
        // Running at the first check, then every check fails: must never spawn.
        let sys = FakeSystem::new(true, u32::MAX);
        sys.fail_check.set(true);
        sys.fail_after.set(1);
        assert_eq!(launch(&sys, &plain_req(Mode::Max, None, true)), LaunchOutcome::CloseTimedOut);
        assert_eq!(sys.count("close"), 1);
        assert_eq!(sys.count("spawn"), 0);
        assert_eq!(sys.slept.get(), 20);
    }

    #[test]
    fn tasklist_status_decides_between_not_running_and_failed() {
        let info = "INFO: No tasks are running which match the specified criteria.";
        assert!(!tasklist_answer(true, info, "Obsidian.exe").unwrap());
        assert!(tasklist_answer(true, "\"Obsidian.exe\",\"1\"", "Obsidian.exe").unwrap());
        assert!(tasklist_answer(false, "", "Obsidian.exe").is_err());
        assert!(tasklist_answer(false, "\"Obsidian.exe\",\"1\"", "Obsidian.exe").is_err());
    }

    #[test]
    fn max_mode_removes_key_and_token_even_if_key_given() {
        for key in [None, Some(FAKE_KEY)] {
            let spec = LaunchSpec { mode: Mode::Max, key, base_url: None, vault: None };
            assert_eq!(
                child_env_ops(&spec),
                vec![EnvOp::Remove("ANTHROPIC_API_KEY"), EnvOp::Remove("ANTHROPIC_AUTH_TOKEN")]
            );
        }
    }

    #[test]
    fn api_mode_sets_key_and_removes_token() {
        let spec = LaunchSpec { mode: Mode::ApiKey, key: Some(FAKE_KEY), base_url: None, vault: None };
        assert_eq!(
            child_env_ops(&spec),
            vec![
                EnvOp::Set("ANTHROPIC_API_KEY", FAKE_KEY.to_string()),
                EnvOp::Remove("ANTHROPIC_AUTH_TOKEN")
            ]
        );
    }

    #[test]
    fn env_op_debug_never_shows_the_key() {
        let spec = LaunchSpec { mode: Mode::ApiKey, key: Some(FAKE_KEY), base_url: None, vault: None };
        let text = format!("{:?}", child_env_ops(&spec));
        assert!(!text.contains(FAKE_KEY) && !text.contains("NICHTECHT"), "{text}");
    }

    #[test]
    fn freellm_env_sets_token_and_base_url_and_removes_api_key() {
        let spec = LaunchSpec {
            mode: Mode::FreeLlm,
            key: Some("k"),
            base_url: Some("http://127.0.0.1:31415"),
            vault: None,
        };
        assert_eq!(
            child_env_ops(&spec),
            vec![
                EnvOp::Remove("ANTHROPIC_API_KEY"),
                EnvOp::Set("ANTHROPIC_AUTH_TOKEN", "k".into()),
                EnvOp::Set("ANTHROPIC_BASE_URL", "http://127.0.0.1:31415".into()),
            ]
        );
    }

    #[test]
    fn max_and_api_key_env_leave_base_url_alone() {
        let specs = [
            LaunchSpec { mode: Mode::Max, key: None, base_url: None, vault: None },
            LaunchSpec { mode: Mode::ApiKey, key: Some(FAKE_KEY), base_url: None, vault: None },
        ];
        for spec in specs {
            for op in child_env_ops(&spec) {
                let name = match op {
                    EnvOp::Set(name, _) => name,
                    EnvOp::Remove(name) => name,
                };
                assert_ne!(
                    name, "ANTHROPIC_BASE_URL",
                    "{:?} must leave ANTHROPIC_BASE_URL alone",
                    spec.mode
                );
            }
        }
    }

    #[test]
    fn spec_and_ops_debug_never_show_the_key() {
        let spec = LaunchSpec {
            mode: Mode::FreeLlm,
            key: Some("sk-test-should-never-appear"),
            base_url: Some("http://127.0.0.1:31415"),
            vault: None,
        };
        let spec_text = format!("{spec:?}");
        assert!(!spec_text.contains("sk-test"), "{spec_text}");
        let ops_text = format!("{:?}", child_env_ops(&spec));
        assert!(!ops_text.contains("sk-test"), "{ops_text}");

        // The test double's own recording must redact the key too: a future edit to
        // `RecordedSpec`'s Debug impl (or swapping the manual one for a derive) must not
        // silently start leaking it into test/debug output.
        let sys = FakeSystem::new(true, 0);
        sys.spawn(Path::new(r"C:\Obsidian\Obsidian.exe"), &spec).unwrap();
        let recorded_text = format!("{:?}", sys.last_spec());
        assert!(!recorded_text.contains("sk-test"), "{recorded_text}");
    }

    #[test]
    fn own_env_is_not_changed_by_freellm_start() {
        use std::collections::HashMap;

        // Stand-in for this process's own environment. It lacks ANTHROPIC_BASE_URL, matching a
        // normal install that has not set any routing variable itself.
        let own_env: HashMap<&str, String> = HashMap::new();
        let read_own_env = |n: &str| own_env.get(n).cloned();
        assert!(routing_env_names(&read_own_env).is_empty());

        let spec = LaunchSpec {
            mode: Mode::FreeLlm,
            key: Some(FAKE_KEY),
            base_url: Some("http://127.0.0.1:31415"),
            vault: None,
        };

        // Apply the FreeLlm ops to a simulated *child* environment, never to `own_env`.
        let mut child_env: HashMap<&str, String> = HashMap::new();
        for op in child_env_ops(&spec) {
            match op {
                EnvOp::Set(name, value) => {
                    child_env.insert(name, value);
                }
                EnvOp::Remove(name) => {
                    child_env.remove(name);
                }
            }
        }
        assert_eq!(
            child_env.get("ANTHROPIC_BASE_URL"),
            Some(&"http://127.0.0.1:31415".to_string())
        );

        // Read through the same helper the routing-warning banner uses: this process's own
        // environment is still untouched by computing or applying the FreeLlm child env ops.
        assert!(routing_env_names(&read_own_env).is_empty());
    }

    #[test]
    fn vault_arg_is_added_once_when_present_using_the_real_encoder() {
        // Encoding details (percent-escaping, slashes, …) are covered by vaults.rs's own
        // `build_obsidian_uri_*` tests. This test only guards the call site: the vault path
        // must actually go through `vaults::build_obsidian_uri`, not some stand-in.
        let spec = LaunchSpec { mode: Mode::Max, key: None, base_url: None, vault: Some(r"C:\My Vault") };
        let cmd = obsidian_command(Path::new(r"C:\Apps\Obsidian.exe"), &spec);
        let args: Vec<_> = cmd.get_args().collect();
        let expected = crate::vaults::build_obsidian_uri(Path::new(r"C:\My Vault"));
        assert_eq!(args, vec![std::ffi::OsStr::new(&expected)]);
    }

    #[test]
    fn routing_vars_are_reported_by_name_only() {
        let env = |n: &str| match n {
            "ANTHROPIC_BASE_URL" => Some("https://proxy.example/SECRET-VALUE".to_string()),
            "CLAUDE_CODE_USE_VERTEX" => Some("1".to_string()),
            "CLAUDE_CODE_USE_BEDROCK" => Some("  ".to_string()),
            _ => None,
        };
        let names = routing_env_names(&env);
        assert_eq!(names, vec!["ANTHROPIC_BASE_URL", "CLAUDE_CODE_USE_VERTEX"]);
        assert!(!format!("{names:?}").contains("SECRET-VALUE"));
        assert!(routing_env_names(&|_| None).is_empty());
    }
}
