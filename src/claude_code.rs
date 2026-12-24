//! Claude Code itself: which version is installed, whether a newer one exists, updating it and
//! opening it in a terminal.
//!
//! Only the native installation below the user's home folder counts, like in [`crate::detector`];
//! nothing is searched on `PATH`. The newest version comes from the text file Anthropic's installer
//! reads. `claude update` has no check-only mode, so it only ever runs on a click.

use std::io;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};

use semver::Version;

use crate::analytics::Http;

const FEED: &str = "https://downloads.claude.ai/claude-code-releases/";
const USER_AGENT: &str = concat!("cerberus-usage/", env!("CARGO_PKG_VERSION"));
/// A version number is a few bytes; anything longer is not one.
const MAX_FEED_BYTES: usize = 64;
const MAX_CLAUDE_SETTINGS: u64 = 1024 * 1024;
pub const CHECK_INTERVAL: Duration = Duration::from_secs(4 * 60 * 60);
pub const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(60 * 60);
/// How often the setting and the program file are looked at.
const TICK: Duration = Duration::from_secs(60);
/// Below the home folder. Relative, so no character of the user's name reaches a command line.
const CLI: &str = r".local\bin\claude.exe";
/// Below the home folder, where the terminal opens.
const TERMINAL_FOLDER: &str = "Claude-Terminal";
const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Channel {
    Latest,
    Stable,
}

impl Channel {
    pub fn name(self) -> &'static str {
        match self {
            Channel::Latest => "latest",
            Channel::Stable => "stable",
        }
    }
}

/// Why the newest version is not known.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fail {
    Offline,
    Status(u16),
    /// The answer is not a version number.
    Answer,
    /// The installed program did not tell its version.
    Version,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Check {
    #[default]
    Checking,
    Current,
    Available(Version),
    Unknown(Fail),
    /// Switched off, or the settings file cannot be read.
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeState {
    /// The program file is there.
    pub present: bool,
    pub installed: Option<Version>,
    pub check: Check,
    pub updating: bool,
}

impl Default for ClaudeState {
    /// Before the first look: nothing is offered and nothing is called missing.
    fn default() -> Self {
        Self { present: true, installed: None, check: Check::Checking, updating: false }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaudeEvent {
    State(ClaudeState),
    Checked { installed: Version, latest: Version, channel: Channel },
    CheckFailed(Fail),
    UpdateStarted,
    UpdateDone { exit: Option<i32>, installed: Option<Version> },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeCmd {
    Update,
    SettingsChanged,
}

/// Waits for the update window to close and tells its exit code.
pub type UpdateWait = Box<dyn FnOnce() -> Option<i32> + Send>;

/// The installed program, injectable for tests.
pub trait Cli: Send + Sync {
    /// Changes when the program file does; `None`: not installed.
    fn stamp(&self) -> Option<(SystemTime, u64)>;
    fn version(&self) -> Option<String>;
    fn start_update(&self) -> io::Result<UpdateWait>;
    fn open_terminal(&self) -> io::Result<()>;
}

pub fn parse_feed(body: &[u8]) -> Option<Version> {
    if body.len() > MAX_FEED_BYTES {
        return None;
    }
    plain(std::str::from_utf8(body).ok()?.trim())
}

/// `x.y.z` and nothing else.
fn plain(text: &str) -> Option<Version> {
    Version::parse(text).ok().filter(|v| v.pre.is_empty() && v.build.is_empty())
}

/// The answer of `claude --version`, such as `2.1.356 (Claude Code)`.
pub fn parse_installed(answer: &str) -> Option<Version> {
    plain(answer.split_whitespace().next()?)
}

/// `autoUpdatesChannel` of Claude's `settings.json`.
pub fn channel(settings: Option<&str>) -> Channel {
    let value = settings.and_then(|text| serde_json::from_str::<serde_json::Value>(text.trim_start_matches('\u{feff}')).ok());
    match value.as_ref().and_then(|v| v.get("autoUpdatesChannel")).and_then(|v| v.as_str()) {
        Some("stable") => Channel::Stable,
        _ => Channel::Latest,
    }
}

fn read_capped(path: &Path) -> Option<String> {
    use std::io::Read;
    let mut text = String::new();
    std::fs::File::open(path).ok()?.take(MAX_CLAUDE_SETTINGS).read_to_string(&mut text).ok()?;
    Some(text)
}

/// What the checker thread knows. Driven by `tick` and the two events of an update.
pub struct Checker {
    http: Arc<dyn Http + Send + Sync>,
    cli: Arc<dyn Cli>,
    /// Our `settings.json`.
    settings: Option<PathBuf>,
    claude_settings: Option<PathBuf>,
    state: ClaudeState,
    sent: Option<ClaudeState>,
    stamp: Option<(SystemTime, u64)>,
    latest: Option<Result<Version, Fail>>,
    next_check: Option<Instant>,
    /// When to ask a program that did not tell its version again.
    next_read: Option<Instant>,
}

impl Checker {
    pub fn new(
        http: Arc<dyn Http + Send + Sync>,
        cli: Arc<dyn Cli>,
        settings: Option<PathBuf>,
        claude_settings: Option<PathBuf>,
    ) -> Self {
        Self {
            http,
            cli,
            settings,
            claude_settings,
            state: ClaudeState::default(),
            sent: None,
            stamp: None,
            latest: None,
            next_check: None,
            next_read: None,
        }
    }

    pub fn tick(&mut self, now: Instant, emit: &mut dyn FnMut(ClaudeEvent)) {
        // While the update runs, the program file is being replaced.
        if self.state.updating {
            return;
        }
        let stamp = self.cli.stamp();
        self.state.present = stamp.is_some();
        let retry = self.state.installed.is_none() && self.next_read.is_some_and(|at| now >= at);
        if stamp != self.stamp || retry {
            self.stamp = stamp;
            self.refresh_installed(now);
        }
        if !self.enabled() {
            self.latest = None;
            self.next_check = None;
            self.state.check = Check::Off;
        } else if self.state.present && self.due(now) {
            self.check(now, emit);
        } else {
            self.state.check = self.verdict();
        }
        self.publish(emit);
    }

    fn due(&self, now: Instant) -> bool {
        self.next_check.is_none_or(|at| now >= at)
    }

    fn refresh_installed(&mut self, now: Instant) {
        self.state.installed = self.stamp.and_then(|_| self.cli.version().as_deref().and_then(parse_installed));
        self.next_read = self.state.installed.is_none().then(|| now + RETRY_AFTER_FAILURE);
    }

    /// Switched on in a settings file that can be read (a missing one means the default).
    fn enabled(&self) -> bool {
        let Some(path) = &self.settings else { return false };
        let (settings, error) = crate::settings::load(path);
        error.is_none() && settings.check_claude_updates
    }

    fn check(&mut self, now: Instant, emit: &mut dyn FnMut(ClaudeEvent)) {
        self.state.check = Check::Checking;
        self.publish(emit);
        let channel = channel(self.claude_settings.as_deref().and_then(read_capped).as_deref());
        let latest = self.fetch(channel);
        match (&latest, &self.state.installed) {
            (Ok(latest), Some(installed)) => emit(ClaudeEvent::Checked {
                installed: installed.clone(),
                latest: latest.clone(),
                channel,
            }),
            (Err(why), _) => emit(ClaudeEvent::CheckFailed(*why)),
            (Ok(_), None) => emit(ClaudeEvent::CheckFailed(Fail::Version)),
        }
        let failed = latest.is_err() || self.state.installed.is_none();
        self.next_check = Some(now + if failed { RETRY_AFTER_FAILURE } else { CHECK_INTERVAL });
        self.latest = Some(latest);
        self.state.check = self.verdict();
    }

    fn fetch(&self, channel: Channel) -> Result<Version, Fail> {
        let url = format!("{FEED}{}", channel.name());
        let (status, body) = self
            .http
            .get_capped(&url, &[("user-agent", USER_AGENT)], MAX_FEED_BYTES)
            .map_err(|_| Fail::Offline)?;
        if status != 200 {
            return Err(Fail::Status(status));
        }
        body.as_deref().and_then(parse_feed).ok_or(Fail::Answer)
    }

    fn verdict(&self) -> Check {
        match (&self.latest, &self.state.installed) {
            (Some(Err(why)), _) => Check::Unknown(*why),
            (Some(Ok(latest)), Some(installed)) if latest > installed => Check::Available(latest.clone()),
            (Some(Ok(_)), Some(_)) => Check::Current,
            (Some(Ok(_)), None) => Check::Unknown(Fail::Version),
            (None, _) => Check::Checking,
        }
    }

    fn publish(&mut self, emit: &mut dyn FnMut(ClaudeEvent)) {
        if self.sent.as_ref() != Some(&self.state) {
            self.sent = Some(self.state.clone());
            emit(ClaudeEvent::State(self.state.clone()));
        }
    }

    /// Opens the update window. `None`: nothing was started.
    pub fn start_update(&mut self, emit: &mut dyn FnMut(ClaudeEvent)) -> Option<UpdateWait> {
        if self.state.updating || !self.state.present {
            return None;
        }
        emit(ClaudeEvent::UpdateStarted);
        match self.cli.start_update() {
            Ok(wait) => {
                self.state.updating = true;
                self.publish(emit);
                Some(wait)
            }
            Err(_) => {
                emit(ClaudeEvent::UpdateDone { exit: None, installed: self.state.installed.clone() });
                None
            }
        }
    }

    pub fn update_finished(&mut self, exit: Option<i32>, now: Instant, emit: &mut dyn FnMut(ClaudeEvent)) {
        self.state.updating = false;
        self.stamp = self.cli.stamp();
        self.refresh_installed(now);
        emit(ClaudeEvent::UpdateDone { exit, installed: self.state.installed.clone() });
        self.next_check = None;
        self.tick(now, emit);
    }
}

enum Msg {
    Cmd(ClaudeCmd),
    Finished(Option<i32>),
}

/// The window's end of the checker thread.
pub struct ClaudeHandle {
    tx: Sender<Msg>,
    cli: Arc<dyn Cli>,
}

impl ClaudeHandle {
    pub fn send(&self, cmd: ClaudeCmd) {
        let _ = self.tx.send(Msg::Cmd(cmd));
    }

    /// Only spawns, so it runs on the caller's thread and works while a check is under way.
    pub fn open_terminal(&self) -> io::Result<()> {
        self.cli.open_terminal()
    }
}

pub fn spawn_claude(
    mut checker: Checker,
    notify: impl Fn() + Send + 'static,
) -> (ClaudeHandle, Receiver<ClaudeEvent>) {
    let (tx, rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    let handle = ClaudeHandle { tx: tx.clone(), cli: Arc::clone(&checker.cli) };
    std::thread::spawn(move || {
        let mut emit = |event| {
            let _ = event_tx.send(event);
            notify();
        };
        loop {
            checker.tick(Instant::now(), &mut emit);
            match rx.recv_timeout(TICK) {
                Ok(Msg::Cmd(ClaudeCmd::Update)) => {
                    if let Some(wait) = checker.start_update(&mut emit) {
                        let tx = tx.clone();
                        std::thread::spawn(move || {
                            let _ = tx.send(Msg::Finished(wait()));
                        });
                    }
                }
                Ok(Msg::Finished(exit)) => checker.update_finished(exit, Instant::now(), &mut emit),
                Ok(Msg::Cmd(ClaudeCmd::SettingsChanged)) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    });
    (handle, event_rx)
}

/// `cmd /d /k <cli>` in [`TERMINAL_FOLDER`] below home, which is created when missing. Claude Code
/// remembers a trusted folder, but never the home folder itself. The window stays when it is left.
pub fn terminal_in(cmd_exe: &Path, home: &Path, cli: &str) -> io::Result<Command> {
    let folder = home.join(TERMINAL_FOLDER);
    std::fs::create_dir_all(&folder)?;
    let mut command = Command::new(cmd_exe);
    // One level down, so the program is one level up.
    command.current_dir(folder).args(["/d", "/k"]).arg(format!(r"..\{cli}"));
    Ok(command)
}

/// Runs the update and ends with its exit code. A success closes the window after a few seconds, a
/// failure keeps it until a key is pressed.
pub fn update_command(cmd_exe: &Path, home: &Path, cli: &str) -> Command {
    let timeout = cmd_exe.with_file_name("timeout.exe");
    let timeout = timeout.display();
    let mut command = Command::new(cmd_exe);
    command.current_dir(home).args(["/d", "/v:on", "/c"]);
    // `cmd` has its own quoting, so the script is passed as written.
    command.raw_arg(format!(
        "call {cli} update & set e=!errorlevel!& (if !e!==0 (call {cli} --version & \"{timeout}\" /t 5 >nul) \
         else (echo. & pause)) & exit !e!"
    ));
    command
}

pub struct WindowsCli {
    /// `None`: no usable home folder, so nothing is installed.
    pub home: Option<PathBuf>,
}

impl WindowsCli {
    fn exe(&self) -> Option<(&Path, PathBuf)> {
        let home = self.home.as_deref()?;
        let exe = home.join(CLI);
        exe.is_file().then_some((home, exe))
    }

    fn cmd_exe() -> PathBuf {
        crate::proc_env::windows_dir().unwrap_or_else(|| PathBuf::from(r"C:\Windows")).join(r"System32\cmd.exe")
    }
}

impl Cli for WindowsCli {
    fn stamp(&self) -> Option<(SystemTime, u64)> {
        let meta = std::fs::metadata(self.exe()?.1).ok()?;
        Some((meta.modified().ok()?, meta.len()))
    }

    fn version(&self) -> Option<String> {
        let (home, exe) = self.exe()?;
        let mut cmd = Command::new(exe);
        cmd.arg("--version").current_dir(home);
        crate::proc_env::answer_of(&mut cmd)
    }

    fn start_update(&self) -> io::Result<UpdateWait> {
        let (home, _) = self.exe().ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        let mut child = update_command(&Self::cmd_exe(), home, CLI).creation_flags(CREATE_NEW_CONSOLE).spawn()?;
        Ok(Box::new(move || child.wait().ok().and_then(|status| status.code())))
    }

    fn open_terminal(&self) -> io::Result<()> {
        let (home, _) = self.exe().ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
        terminal_in(&Self::cmd_exe(), home, CLI)?.creation_flags(CREATE_NEW_CONSOLE).spawn().map(drop)
    }
}

#[cfg(test)]
mod tests;
