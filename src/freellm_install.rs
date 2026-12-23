//! Fetching the FreeLLMAPI setup from its GitHub releases and starting it, on the user's click.
//!
//! FreeLLMAPI is a third-party program and its setup is not signed by us. What is checked: the
//! file comes over https from that one repository, has the announced size and matches the SHA-256
//! that GitHub lists for the release asset. The setup then runs visibly, never silently.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::analytics::{Http, NetError};
use crate::i18n::{tr, tr_args};
use crate::update::{MAX_INSTALLER_BYTES, MAX_JSON_BYTES, UpdateError, UpdateHttp, hex_encode, recheck_installer};

pub const LATEST_URL: &str = "https://api.github.com/repos/tashfeenahmed/freellmapi/releases/latest";
pub const DOWNLOAD_PREFIX: &str = "https://github.com/tashfeenahmed/freellmapi/releases/download/";
const USER_AGENT: &str = concat!("cerberus-usage/", env!("CARGO_PKG_VERSION"));

/// The setup of the latest release, as GitHub describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub version: Version,
    pub url: String,
    pub size: u64,
    /// Lowercase hex.
    pub sha256: String,
}

impl Offer {
    pub fn file_name(&self) -> String {
        setup_name(&self.version)
    }
}

fn setup_name(version: &Version) -> String {
    format!("FreeLLMAPI-Setup-{version}.exe")
}

/// Streaming GET, so the download can show progress and be stopped.
pub trait Fetch {
    /// Feeds the body of a 200 answer to `sink` piece by piece and returns the status.
    fn fetch(&self, url: &str, sink: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> Result<u16, NetError>;
}

/// Asks GitHub for the latest release and returns its Windows setup.
pub fn latest_offer(http: &dyn Http) -> Result<Offer, UpdateError> {
    let headers = [("User-Agent", USER_AGENT), ("Accept", "application/vnd.github+json")];
    let (status, body) = http.get_bytes(LATEST_URL, &headers, MAX_JSON_BYTES).map_err(|e| UpdateError::Network(e.0))?;
    match status {
        200 => {}
        403 | 429 => return Err(UpdateError::Network(tr("update.github_limit"))),
        code => {
            return Err(UpdateError::Network(tr_args("update.github_http", &[("code", &code.to_string())])));
        }
    }
    let dto: ReleaseDto = serde_json::from_slice(&body).map_err(|_| bad_release())?;
    let tag = dto.tag_name.strip_prefix('v').unwrap_or(&dto.tag_name);
    let version = Version::parse(tag).map_err(|_| bad_release())?;
    if dto.draft || dto.prerelease || !version.pre.is_empty() || !version.build.is_empty() {
        return Err(bad_release());
    }
    let name = setup_name(&version);
    let wanted_url = format!("{DOWNLOAD_PREFIX}v{version}/{name}");
    let asset = dto.assets.into_iter().find(|a| a.name == name).ok_or_else(bad_release)?;
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .filter(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(bad_release)?
        .to_ascii_lowercase();
    if asset.browser_download_url != wanted_url || asset.size == 0 || asset.size > MAX_INSTALLER_BYTES as u64 {
        return Err(bad_release());
    }
    Ok(Offer { version, url: wanted_url, size: asset.size, sha256 })
}

#[derive(Deserialize)]
struct ReleaseDto {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<AssetDto>,
}

#[derive(Deserialize)]
struct AssetDto {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

fn bad_release() -> UpdateError {
    UpdateError::Malformed(tr("update.release_invalid"))
}

/// Downloads the offered setup into `dir`. The file only gets its real name after size and
/// checksum matched; on every failure nothing is left behind.
pub fn download(
    fetch: &dyn Fetch,
    offer: &Offer,
    dir: &Path,
    progress: &dyn Fn(u64),
    cancel: &AtomicBool,
) -> Result<PathBuf, UpdateError> {
    if !offer.url.starts_with(DOWNLOAD_PREFIX) {
        return Err(bad_release());
    }
    // A part file of its own: a cancelled download may still be running next to a new one.
    static PART: AtomicU64 = AtomicU64::new(0);
    let name = offer.file_name();
    let part = dir.join(format!("{name}.{}.part", PART.fetch_add(1, Ordering::Relaxed)));
    let target = dir.join(&name);
    let save_failed = |_: io::Error| UpdateError::Malformed(tr("update.save_failed"));
    std::fs::create_dir_all(dir).map_err(save_failed)?;

    let result = (|| {
        let mut file = std::fs::File::create(&part).map_err(save_failed)?;
        let mut hasher = Sha256::new();
        let mut done = 0u64;
        let status = fetch.fetch(&offer.url, &mut |chunk| {
            done += chunk.len() as u64;
            if cancel.load(Ordering::Relaxed) || done > offer.size {
                return Err(io::Error::other("stopped"));
            }
            hasher.update(chunk);
            file.write_all(chunk)?;
            progress(done);
            Ok(())
        });
        let status = status.map_err(|e| UpdateError::Network(e.0))?;
        if status != 200 {
            return Err(UpdateError::Network(tr_args("update.installer_http", &[("code", &status.to_string())])));
        }
        if cancel.load(Ordering::Relaxed) || done != offer.size || hex_encode(hasher.finalize().as_slice()) != offer.sha256 {
            return Err(UpdateError::ChecksumMismatch);
        }
        file.flush().map_err(save_failed)?;
        drop(file);
        crate::io_retry::retry_transient(|| std::fs::rename(&part, &target)).map_err(save_failed)?;
        Ok(target.clone())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    result
}

/// GitHub over [`UpdateHttp`]; the setup goes into the app's `updates` folder, which the next
/// app start empties.
pub struct RealBackend;

impl Backend for RealBackend {
    fn lookup(&self) -> Result<Offer, UpdateError> {
        latest_offer(&UpdateHttp::new())
    }

    fn download(&self, offer: &Offer, progress: &dyn Fn(u64), cancel: &AtomicBool) -> Result<PathBuf, UpdateError> {
        let dir = crate::update::default_update_dir().join("freellm");
        download(&UpdateHttp::new(), offer, &dir, progress, cancel)
    }

    fn start(&self, path: &Path, sha256: &str) -> Result<(), String> {
        let name_ok = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("FreeLLMAPI-Setup-") && n.ends_with(".exe"));
        if !path.is_absolute() || !name_ok {
            return Err(tr("freellm.install.start_failed"));
        }
        recheck_installer(path, sha256).map_err(|e| e.to_string())?;
        // No shell and no arguments: the user sees the setup and clicks through it.
        std::process::Command::new(path).spawn().map(drop).map_err(|_| tr("freellm.install.start_failed"))
    }
}

/// What the installer needs from the outside world.
pub trait Backend: Send + Sync {
    fn lookup(&self) -> Result<Offer, UpdateError>;
    fn download(&self, offer: &Offer, progress: &dyn Fn(u64), cancel: &AtomicBool) -> Result<PathBuf, UpdateError>;
    /// Checks the file once more and starts it.
    fn start(&self, path: &Path, sha256: &str) -> Result<(), String>;
}

/// Where the flow stands. The window draws a dialog for everything but `Idle`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Idle,
    Looking,
    /// Nothing is downloaded before the user agrees to this offer.
    Confirm(Offer),
    Downloading { offer: Offer, done: u64 },
    Started,
    Failed(String),
}

enum Event {
    Offer(Result<Offer, UpdateError>),
    Progress(u64),
    Downloaded(Result<PathBuf, UpdateError>),
}

pub type Notify = Arc<dyn Fn() + Send + Sync>;

/// The install flow: lookup, confirmation, download, start. Network work runs on a thread; the
/// setup is started from [`Installer::poll`], so a cancel is never overtaken by it.
pub struct Installer {
    backend: Arc<dyn Backend>,
    state: State,
    events: Option<Receiver<Event>>,
    cancel: Arc<AtomicBool>,
}

impl Installer {
    pub fn new(backend: Arc<dyn Backend>) -> Self {
        Self { backend, state: State::Idle, events: None, cancel: Arc::new(AtomicBool::new(false)) }
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    pub fn is_open(&self) -> bool {
        self.state != State::Idle
    }

    /// Looks up the latest release. Ignored while the flow is already open, except after a failure.
    pub fn ask(&mut self, notify: Notify) {
        if !matches!(self.state, State::Idle | State::Failed(_) | State::Started) {
            return;
        }
        self.state = State::Looking;
        self.run(notify, |backend, _, send| send(Event::Offer(backend.lookup())));
    }

    /// The user agreed to the offer.
    pub fn confirm(&mut self, notify: Notify) {
        let State::Confirm(offer) = &self.state else { return };
        let offer = offer.clone();
        self.state = State::Downloading { offer: offer.clone(), done: 0 };
        let repaint = notify.clone();
        self.run(notify, move |backend, cancel, send| {
            // At most one progress report per percent, so the window is not repainted per chunk.
            let step = (offer.size / 100).max(1);
            let last = AtomicU64::new(0);
            let progress = |done: u64| {
                if done / step != last.swap(done / step, Ordering::Relaxed) || done <= step {
                    send(Event::Progress(done));
                    repaint();
                }
            };
            send(Event::Downloaded(backend.download(&offer, &progress, cancel)));
        });
    }

    /// Runs `work` on a thread with a fresh cancel flag and event channel.
    fn run(
        &mut self,
        notify: Notify,
        work: impl FnOnce(&dyn Backend, &AtomicBool, &dyn Fn(Event)) + Send + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        self.events = Some(rx);
        self.cancel = cancel.clone();
        let backend = self.backend.clone();
        let spawned = std::thread::Builder::new().name("freellm-install".into()).spawn(move || {
            work(&*backend, &cancel, &|event| {
                let _ = tx.send(event);
            });
            notify();
        });
        if spawned.is_err() {
            self.events = None;
            self.state = State::Failed(tr("freellm.install.start_failed"));
        }
    }

    /// Closes the flow from any state. A running download stops and its result is dropped.
    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.events = None;
        self.state = State::Idle;
    }

    /// Takes over what the thread reported.
    pub fn poll(&mut self) {
        loop {
            let Some(events) = &self.events else { return };
            let event = match events.try_recv() {
                Ok(event) => event,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    self.events = None;
                    // The thread died without a result.
                    if matches!(self.state, State::Looking | State::Downloading { .. }) {
                        self.state = State::Failed(tr("freellm.install.start_failed"));
                    }
                    return;
                }
            };
            match event {
                Event::Offer(Ok(offer)) => self.state = State::Confirm(offer),
                Event::Offer(Err(e)) | Event::Downloaded(Err(e)) => self.state = State::Failed(e.to_string()),
                Event::Progress(now) => {
                    if let State::Downloading { done, .. } = &mut self.state {
                        *done = now;
                    }
                }
                Event::Downloaded(Ok(path)) => {
                    let State::Downloading { offer, .. } = &self.state else { continue };
                    self.state = match self.backend.start(&path, &offer.sha256) {
                        Ok(()) => State::Started,
                        Err(text) => State::Failed(text),
                    };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const BODY: &[u8] = b"pretend this is a setup";

    fn sha(bytes: &[u8]) -> String {
        hex_encode(Sha256::digest(bytes).as_slice())
    }

    fn url(version: &str) -> String {
        format!("{DOWNLOAD_PREFIX}v{version}/FreeLLMAPI-Setup-{version}.exe")
    }

    fn offer() -> Offer {
        Offer { version: Version::new(0, 16, 84), url: url("0.16.84"), size: BODY.len() as u64, sha256: sha(BODY) }
    }

    struct Api(u16, String);
    impl Http for Api {
        fn get(&self, url: &str, _headers: &[(&str, &str)]) -> Result<(u16, String), NetError> {
            assert_eq!(url, LATEST_URL);
            Ok((self.0, self.1.clone()))
        }
    }

    fn release(tag: &str, name: &str, link: &str, size: u64, digest: &str) -> String {
        serde_json::json!({
            "tag_name": tag,
            "assets": [
                { "name": "latest.yml", "browser_download_url": "https://x", "size": 1, "digest": null },
                { "name": name, "browser_download_url": link, "size": size, "digest": digest },
            ]
        })
        .to_string()
    }

    fn good_release() -> String {
        let digest = format!("sha256:{}", sha(BODY).to_uppercase());
        release("v0.16.84", "FreeLLMAPI-Setup-0.16.84.exe", &url("0.16.84"), BODY.len() as u64, &digest)
    }

    #[test]
    fn latest_offer_reads_the_windows_setup() {
        assert_eq!(latest_offer(&Api(200, good_release())), Ok(offer()));
    }

    #[test]
    fn latest_offer_refuses_anything_it_cannot_check() {
        let digest = format!("sha256:{}", sha(BODY));
        let name = "FreeLLMAPI-Setup-0.16.84.exe";
        let good = url("0.16.84");
        let too_big = MAX_INSTALLER_BYTES as u64 + 1;
        let cases = [
            ("foreign host", release("v0.16.84", name, "https://evil.example/FreeLLMAPI-Setup-0.16.84.exe", 5, &digest)),
            ("other version in url", release("v0.16.84", name, &url("0.16.83"), 5, &digest)),
            ("other asset name", release("v0.16.84", "setup.exe", &good, 5, &digest)),
            ("no digest", release("v0.16.84", name, &good, 5, "")),
            ("md5", release("v0.16.84", name, &good, 5, "md5:00")),
            ("short digest", release("v0.16.84", name, &good, 5, "sha256:abc")),
            ("empty file", release("v0.16.84", name, &good, 0, &digest)),
            ("too big", release("v0.16.84", name, &good, too_big, &digest)),
            ("pre-release tag", release("v0.16.84-beta.1", name, &good, 5, &digest)),
            ("odd tag", release("../x", name, &good, 5, &digest)),
            ("draft", r#"{"tag_name":"v0.16.84","draft":true,"assets":[]}"#.to_string()),
            ("not json", "<html>".to_string()),
        ];
        for (what, body) in cases {
            assert!(latest_offer(&Api(200, body)).is_err(), "{what}");
        }
        for status in [403, 404, 500] {
            assert!(latest_offer(&Api(status, good_release())).is_err(), "{status}");
        }
    }

    struct Stream {
        status: u16,
        parts: Vec<Vec<u8>>,
        asked: Cell<u32>,
        fed: RefCell<usize>,
    }

    impl Stream {
        fn new(status: u16, parts: &[&[u8]]) -> Self {
            Self { status, parts: parts.iter().map(|p| p.to_vec()).collect(), asked: Cell::new(0), fed: RefCell::new(0) }
        }
    }

    impl Fetch for Stream {
        fn fetch(&self, _url: &str, sink: &mut dyn FnMut(&[u8]) -> io::Result<()>) -> Result<u16, NetError> {
            self.asked.set(self.asked.get() + 1);
            if self.status == 200 {
                for part in &self.parts {
                    *self.fed.borrow_mut() += 1;
                    sink(part).map_err(|_| NetError("stopped".into()))?;
                }
            }
            Ok(self.status)
        }
    }

    fn temp(name: &str) -> PathBuf {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("cu-freellm-{}-{name}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn files(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|d| d.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect())
            .unwrap_or_default()
    }

    #[test]
    fn a_matching_download_is_saved_under_its_name_and_reports_progress() {
        let dir = temp("ok");
        let seen = RefCell::new(Vec::new());
        let stream = Stream::new(200, &[&BODY[..7], &BODY[7..]]);
        let path = download(&stream, &offer(), &dir, &|n| seen.borrow_mut().push(n), &AtomicBool::new(false)).unwrap();
        assert_eq!(path, dir.join("FreeLLMAPI-Setup-0.16.84.exe"));
        assert_eq!(std::fs::read(&path).unwrap(), BODY);
        assert_eq!(seen.borrow().last(), Some(&(BODY.len() as u64)));
        assert_eq!(files(&dir).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_download_leaves_nothing_behind() {
        let other = vec![b'x'; BODY.len()];
        let cases: [(&str, u16, Vec<&[u8]>); 4] = [
            ("wrong checksum", 200, vec![&other]),
            ("too short", 200, vec![&BODY[..5]]),
            ("too long", 200, vec![BODY, b"more", b"and more"]),
            ("not found", 404, vec![BODY]),
        ];
        for (what, status, parts) in cases {
            let dir = temp("bad");
            let stream = Stream::new(status, &parts);
            assert!(download(&stream, &offer(), &dir, &|_| {}, &AtomicBool::new(false)).is_err(), "{what}");
            assert!(files(&dir).is_empty(), "{what}: {:?}", files(&dir));
            assert!(*stream.fed.borrow() < 3, "{what}: the stream is cut as soon as it is too long");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn a_cancelled_download_stops_and_leaves_nothing_behind() {
        let dir = temp("cancel");
        let cancel = AtomicBool::new(false);
        let stream = Stream::new(200, &[&BODY[..7], &BODY[7..]]);
        let result = download(&stream, &offer(), &dir, &|_| cancel.store(true, Ordering::Relaxed), &cancel);
        assert!(result.is_err());
        assert!(files(&dir).is_empty(), "{:?}", files(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_foreign_address_is_never_requested() {
        let stream = Stream::new(200, &[BODY]);
        let foreign = Offer { url: "https://evil.example/x.exe".into(), ..offer() };
        assert!(download(&stream, &foreign, &temp("foreign"), &|_| {}, &AtomicBool::new(false)).is_err());
        assert_eq!(stream.asked.get(), 0);
    }

    #[test]
    fn the_setup_is_only_started_from_an_absolute_path_with_its_own_name() {
        for path in ["FreeLLMAPI-Setup-1.0.0.exe", r"C:\x\other.exe", r"C:\x\FreeLLMAPI-Setup-1.0.0.bat"] {
            assert!(RealBackend.start(Path::new(path), &sha(BODY)).is_err(), "{path}");
        }
        // Changed on disk after the download: refused and removed, never started.
        let dir = temp("changed");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("FreeLLMAPI-Setup-1.0.0.exe");
        std::fs::write(&path, b"swapped").unwrap();
        assert!(RealBackend.start(&path, &sha(BODY)).is_err());
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Against the real GitHub: run by hand with `--ignored`. Downloads about 120 MB into a temp
    /// folder and deletes it again. The setup is never started.
    #[test]
    #[ignore = "needs the network"]
    fn the_real_latest_release_can_be_downloaded_and_matches() {
        let offer = RealBackend.lookup().expect("lookup");
        let dir = temp("real");
        let path = download(&UpdateHttp::new(), &offer, &dir, &|_| {}, &AtomicBool::new(false)).expect("download");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), offer.size);
        println!("{} {} bytes sha256 {}", offer.file_name(), offer.size, offer.sha256);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[derive(Default)]
    struct Fake {
        lookup_fails: AtomicBool,
        /// Held by a test to keep the download running.
        gate: Mutex<()>,
        started: Mutex<Vec<PathBuf>>,
    }

    impl Backend for Fake {
        fn lookup(&self) -> Result<Offer, UpdateError> {
            if self.lookup_fails.load(Ordering::Relaxed) {
                return Err(UpdateError::Network("offline".into()));
            }
            Ok(offer())
        }
        fn download(&self, _o: &Offer, progress: &dyn Fn(u64), _c: &AtomicBool) -> Result<PathBuf, UpdateError> {
            progress(3);
            drop(self.gate.lock().unwrap());
            Ok(PathBuf::from(r"C:\x\FreeLLMAPI-Setup-0.16.84.exe"))
        }
        fn start(&self, path: &Path, _sha: &str) -> Result<(), String> {
            self.started.lock().unwrap().push(path.to_path_buf());
            Ok(())
        }
    }

    fn quiet() -> Notify {
        Arc::new(|| {})
    }

    fn wait(installer: &mut Installer, done: impl Fn(&State) -> bool) {
        let end = Instant::now() + Duration::from_secs(5);
        while !done(installer.state()) {
            assert!(Instant::now() < end, "stuck in {:?}", installer.state());
            std::thread::sleep(Duration::from_millis(2));
            installer.poll();
        }
    }

    #[test]
    fn nothing_is_downloaded_or_started_without_the_users_yes() {
        let fake = Arc::new(Fake::default());
        let mut installer = Installer::new(fake.clone());
        installer.confirm(quiet());
        assert_eq!(installer.state(), &State::Idle, "there is nothing to agree to yet");
        installer.ask(quiet());
        wait(&mut installer, |s| matches!(s, State::Confirm(_)));
        assert_eq!(installer.state(), &State::Confirm(offer()));
        assert!(fake.started.lock().unwrap().is_empty());
        installer.confirm(quiet());
        wait(&mut installer, |s| *s == State::Started);
        assert_eq!(fake.started.lock().unwrap().len(), 1);
    }

    #[test]
    fn a_cancelled_download_never_starts_the_setup() {
        let fake = Arc::new(Fake::default());
        let mut installer = Installer::new(fake.clone());
        installer.ask(quiet());
        wait(&mut installer, |s| matches!(s, State::Confirm(_)));
        let hold = fake.gate.lock().unwrap();
        installer.confirm(quiet());
        wait(&mut installer, |s| matches!(s, State::Downloading { done: 3, .. }));
        installer.cancel();
        assert_eq!(installer.state(), &State::Idle);
        drop(hold);
        std::thread::sleep(Duration::from_millis(50));
        installer.poll();
        assert_eq!(installer.state(), &State::Idle);
        assert!(fake.started.lock().unwrap().is_empty());
    }

    #[test]
    fn a_failed_lookup_is_shown_and_can_be_tried_again() {
        let fake = Arc::new(Fake::default());
        fake.lookup_fails.store(true, Ordering::Relaxed);
        let mut installer = Installer::new(fake.clone());
        installer.ask(quiet());
        wait(&mut installer, |s| matches!(s, State::Failed(_)));
        fake.lookup_fails.store(false, Ordering::Relaxed);
        installer.ask(quiet());
        wait(&mut installer, |s| matches!(s, State::Confirm(_)));
    }
}
