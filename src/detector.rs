//! Finds out how the Claude processes of a running Obsidian are billed, also when this app did not
//! start Obsidian. Sources, per the design: the environment of every `claude.exe` below Obsidian
//! (else of Obsidian itself plus Claudian's environment texts), Claude's settings files, and only
//! when none of these changes the route, `claude auth status` for the account.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::detect::{
    Detected, Plan, Traits, account_from_auth_status, combine, plan_from_auth_status, traits_from_claudian,
    traits_from_settings,
};
use crate::freellm::LocalUrl;
use crate::proc_env::{Proc, Started};

const CLI_NAME: &str = "claude.exe";
/// An Electron app's code. In two parts so the language-key test does not take it for a text key.
const ELECTRON_BUNDLE: &str = concat!("app", ".asar");
/// How long an answer of the CLI is reused while the sign-in file does not change.
const ACCOUNT_TTL: Duration = Duration::from_secs(5 * 60);

/// The file is there but cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unreadable;

/// The OS, abstracted so the decision is testable without real processes or the real Claude files.
pub trait Source {
    fn processes(&self) -> Vec<Proc>;
    fn created(&self, pid: u32) -> u64;
    /// Variables go to `var`; `None` when the process cannot be read.
    fn read(&self, pid: u32, var: &mut dyn FnMut(&str, &str)) -> Option<Started>;
    fn exe(&self, pid: u32) -> Option<PathBuf>;
    fn auth_status(&self, exe: &Path, config_dir: Option<&Path>) -> Option<String>;
    /// This process holds administrator rights that the user's own programs do not have.
    fn elevated(&self) -> bool;
    /// `Ok(None)`: no such file.
    fn file(&self, path: &Path) -> Result<Option<String>, Unreadable>;
    fn modified(&self, path: &Path) -> Option<SystemTime>;
    fn is_file(&self, path: &Path) -> bool;
}

/// Folders of this machine.
#[derive(Debug, Clone, Default)]
pub struct Places {
    pub user_profile: Option<PathBuf>,
    pub program_files: Option<PathBuf>,
    pub obsidian_json: Option<PathBuf>,
}

#[derive(Debug, Clone, Default)]
struct Read {
    traits: Traits,
    config_dir: Option<PathBuf>,
    cwd: Option<PathBuf>,
}

type AccountKey = (PathBuf, Option<PathBuf>, Option<SystemTime>);

/// What a search saw besides the billing route.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scan {
    /// The subscription plan, when all subscription sign-ins agree.
    pub plan: Option<Plan>,
    /// Sessions run on different plans, so no single name is true.
    pub plans_differ: bool,
    /// The working folder of each Claude process; `None` where it could not be read.
    pub cli_folders: Vec<Option<PathBuf>>,
    /// What Obsidian's own environment points to; a new window inherits it. `None`: nothing
    /// speaks against the subscription.
    pub own_route: Option<Detected>,
}

#[derive(Default)]
pub struct Detector {
    /// Per process id and creation time: a process keeps its environment, so it is read once.
    seen: HashMap<(u32, u64), Read>,
    /// One entry per program, config folder and sign-in: sessions may use several.
    accounts: HashMap<AccountKey, (Instant, Detected, Option<Plan>)>,
    /// Belongs to the latest `detect`.
    pub last: Scan,
}

impl Detector {
    /// `None` when Obsidian does not run. The flag says that the processes differ.
    pub fn detect(
        &mut self,
        src: &dyn Source,
        places: &Places,
        image: &str,
        freellm: &LocalUrl,
        now: Instant,
    ) -> Option<(Detected, bool)> {
        self.last = Scan::default();
        // One entry per session judged by its account; `None` where no plan is known.
        let mut plans: Vec<Option<Plan>> = Vec::new();
        let procs = src.processes();
        let (roots, mut clis) = below(src, &procs, image);
        clis.retain(|p| !is_desktop_app(src, p.pid));
        if roots.is_empty() {
            self.seen.clear();
            return None;
        }
        // The CLIs decide the display, but a new window starts from Obsidian's own environment.
        for root in &roots {
            let key = (root.pid, src.created(root.pid));
            let read = self.seen.get(&key).cloned().or_else(|| read_target(src, root.pid, freellm));
            let route = match &read {
                Some(read) => read.traits.route(),
                None => Some(Detected::Unverified),
            };
            self.last.own_route = self.last.own_route.or(route);
            if let Some(read) = read {
                self.seen.insert(key, read);
            }
        }
        let root_keys: Vec<(u32, u64)> = roots.iter().map(|p| (p.pid, src.created(p.pid))).collect();
        let no_cli = clis.is_empty();
        let targets = if no_cli { roots } else { clis };
        // Without a CLI there is no working folder to go by, so the open vaults stand in for it.
        let (vaults, vaults_unreadable) = if no_cli { open_vaults(src, places) } else { (Vec::new(), false) };
        let mut alive: HashSet<(u32, u64)> = root_keys.into_iter().collect();
        let mut results = Vec::new();
        for proc in targets {
            let key = (proc.pid, src.created(proc.pid));
            alive.insert(key);
            let read = match self.seen.get(&key) {
                Some(read) => read.clone(),
                None => match read_target(src, proc.pid, freellm) {
                    Some(read) => {
                        self.seen.insert(key, read.clone());
                        read
                    }
                    // Not readable (elevated Obsidian, or the process just ended).
                    None => {
                        if !no_cli {
                            self.last.cli_folders.push(None);
                        }
                        plans.push(None);
                        results.push(Detected::Unverified);
                        continue;
                    }
                },
            };
            if !no_cli {
                self.last.cli_folders.push(read.cwd.clone());
            }
            let config_dir = read
                .config_dir
                .clone()
                .or_else(|| places.user_profile.as_ref().map(|p| p.join(".claude")));
            let folders: Vec<&PathBuf> = if no_cli { vaults.iter().collect() } else { read.cwd.iter().collect() };
            let mut traits = read.traits.merge(file_traits(src, places, config_dir.as_deref(), &folders, freellm));
            if no_cli {
                for vault in &vaults {
                    let path = vault.join(".claudian").join("claudian-settings.json");
                    traits = traits.merge(read_file_traits(src, &path, |t| traits_from_claudian(t, freellm)));
                }
            }
            results.push(match traits.route() {
                Some(route) => route,
                // A vault whose settings are unknown might hold a key.
                None if vaults_unreadable => Detected::Unverified,
                None => {
                    let exe = if no_cli { installed_cli(src, places) } else { src.exe(proc.pid) };
                    match exe {
                        Some(exe) => {
                            let (account, plan) =
                                self.account(src, exe, read.config_dir.clone(), config_dir.as_deref(), now);
                            plans.push(plan);
                            account
                        }
                        None => {
                            plans.push(None);
                            Detected::Unverified
                        }
                    }
                }
            });
        }
        self.seen.retain(|key, _| alive.contains(key));
        self.accounts.retain(|_, (at, ..)| now.saturating_duration_since(*at) < ACCOUNT_TTL);
        // One name only if every such session reports it; with no plan at all the last one stays.
        if let Some(first) = plans.iter().copied().flatten().next() {
            self.last.plans_differ = plans.iter().any(|&p| p != Some(first));
            self.last.plan = (!self.last.plans_differ).then_some(first);
        }
        combine(results)
    }

    fn account(
        &mut self,
        src: &dyn Source,
        exe: PathBuf,
        config_env: Option<PathBuf>,
        config_dir: Option<&Path>,
        now: Instant,
    ) -> (Detected, Option<Plan>) {
        // The CLI lies where the user can write: running it would hand it our administrator rights.
        if src.elevated() {
            return (Detected::Unverified, None);
        }
        let signed_in = config_dir.and_then(|d| src.modified(&d.join(".credentials.json")));
        let key: AccountKey = (exe, config_env, signed_in);
        if let Some(&(at, account, plan)) = self.accounts.get(&key)
            && now.saturating_duration_since(at) < ACCOUNT_TTL
        {
            return (account, plan);
        }
        let answer = src.auth_status(&key.0, key.1.as_deref());
        let account = answer.as_deref().map_or(Detected::Unverified, account_from_auth_status);
        let plan = answer.as_deref().and_then(plan_from_auth_status);
        self.accounts.insert(key, (now, account, plan));
        (account, plan)
    }
}

/// Whether the settings files of `vault` point away from the subscription, before anything runs
/// in it. `None`: nothing speaks against it.
pub fn vault_route(src: &dyn Source, places: &Places, vault: &Path, freellm: &LocalUrl) -> Option<Detected> {
    let config_dir = places.user_profile.as_ref().map(|p| p.join(".claude"));
    let folder = vault.to_path_buf();
    let claudian = vault.join(".claudian").join("claudian-settings.json");
    file_traits(src, places, config_dir.as_deref(), &[&folder], freellm)
        .merge(read_file_traits(src, &claudian, |t| traits_from_claudian(t, freellm)))
        .route()
}

/// The Obsidian processes without an Obsidian parent, and every Claude CLI below any of them.
fn below<'a>(src: &dyn Source, procs: &'a [Proc], image: &str) -> (Vec<&'a Proc>, Vec<&'a Proc>) {
    let obsidian: HashSet<u32> =
        procs.iter().filter(|p| p.name.eq_ignore_ascii_case(image)).map(|p| p.pid).collect();
    let roots = procs
        .iter()
        .filter(|p| obsidian.contains(&p.pid) && !obsidian.contains(&p.parent))
        .collect();
    let mut inside = obsidian.clone();
    let mut queue: Vec<u32> = obsidian.iter().copied().collect();
    let mut clis = Vec::new();
    while let Some(parent) = queue.pop() {
        let parent_created = src.created(parent);
        for p in procs.iter().filter(|p| p.parent == parent) {
            // A "child" that is older than its parent belongs to an earlier owner of that id.
            let created = src.created(p.pid);
            if created != 0 && created < parent_created {
                continue;
            }
            if inside.insert(p.pid) {
                queue.push(p.pid);
                if p.name.eq_ignore_ascii_case(CLI_NAME) {
                    clis.push(p);
                }
            }
        }
    }
    (roots, clis)
}

/// The Claude desktop app is also named `claude.exe`. It is not Claude Code and is never run.
fn is_desktop_app(src: &dyn Source, pid: u32) -> bool {
    src.exe(pid).is_some_and(|exe| {
        exe.components().any(|c| c.as_os_str().eq_ignore_ascii_case("WindowsApps"))
            || exe.parent().is_some_and(|d| src.is_file(&d.join("resources").join(ELECTRON_BUNDLE)))
    })
}

fn read_target(src: &dyn Source, pid: u32, freellm: &LocalUrl) -> Option<Read> {
    let mut read = Read::default();
    let started = src.read(pid, &mut |name, value| {
        if name.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR") {
            let dir = PathBuf::from(value.trim());
            // A relative folder cannot be followed, and the default one would be the wrong account.
            read.traits.other |= !value.trim().is_empty() && !dir.is_absolute();
            read.config_dir = dir.is_absolute().then_some(dir);
        } else {
            read.traits.add(name, value, freellm);
        }
    })?;
    read.traits.other |= started.settings_flag;
    read.cwd = started.cwd;
    Some(read)
}

fn read_file_traits(src: &dyn Source, path: &Path, parse: impl Fn(&str) -> Traits) -> Traits {
    match src.file(path) {
        Ok(Some(text)) => parse(&text),
        Ok(None) => Traits::default(),
        Err(Unreadable) => Traits { other: true, ..Traits::default() },
    }
}

/// The settings files Claude Code reads for a process: managed, user and those of the folders it
/// works in.
fn file_traits(
    src: &dyn Source,
    places: &Places,
    config_dir: Option<&Path>,
    folders: &[&PathBuf],
    freellm: &LocalUrl,
) -> Traits {
    let mut paths = Vec::new();
    if let Some(dir) = &places.program_files {
        paths.push(dir.join("ClaudeCode").join("managed-settings.json"));
    }
    if let Some(dir) = config_dir {
        paths.push(dir.join("settings.json"));
    }
    for folder in folders {
        paths.push(folder.join(".claude").join("settings.json"));
        paths.push(folder.join(".claude").join("settings.local.json"));
    }
    paths.iter().fold(Traits::default(), |all, path| {
        all.merge(read_file_traits(src, path, |t| traits_from_settings(t, freellm)))
    })
}

/// The vaults Obsidian marks as open (all of them when none is marked), and whether the list
/// could not be read. No list at all means no vaults.
fn open_vaults(src: &dyn Source, places: &Places) -> (Vec<PathBuf>, bool) {
    let text = match places.obsidian_json.as_deref().map(|p| src.file(p)) {
        None | Some(Ok(None)) => return (Vec::new(), false),
        Some(Err(Unreadable)) => return (Vec::new(), true),
        Some(Ok(Some(text))) => text,
    };
    let value = serde_json::from_str::<Value>(&text).ok();
    let Some(vaults) = value.as_ref().and_then(|v| v.get("vaults")).and_then(Value::as_object) else {
        return (Vec::new(), true);
    };
    let path = |v: &Value| v.get("path").and_then(Value::as_str).map(PathBuf::from);
    let open: Vec<PathBuf> = vaults
        .values()
        .filter(|v| v.get("open").and_then(Value::as_bool) == Some(true))
        .filter_map(path)
        .collect();
    (if open.is_empty() { vaults.values().filter_map(path).collect() } else { open }, false)
}

/// The native install of Claude Code, used while no CLI runs below Obsidian.
fn installed_cli(src: &dyn Source, places: &Places) -> Option<PathBuf> {
    let exe = places.user_profile.as_ref()?.join(".local").join("bin").join(CLI_NAME);
    src.is_file(&exe).then_some(exe)
}

/// The real system.
#[cfg(windows)]
pub struct WindowsSource;

#[cfg(windows)]
impl Source for WindowsSource {
    fn processes(&self) -> Vec<Proc> {
        crate::proc_env::list().unwrap_or_default()
    }

    fn created(&self, pid: u32) -> u64 {
        crate::proc_env::created(pid)
    }

    fn read(&self, pid: u32, var: &mut dyn FnMut(&str, &str)) -> Option<Started> {
        crate::proc_env::read_process(pid, var).ok()
    }

    fn exe(&self, pid: u32) -> Option<PathBuf> {
        crate::proc_env::exe_path(pid)
    }

    fn auth_status(&self, exe: &Path, config_dir: Option<&Path>) -> Option<String> {
        crate::proc_env::auth_status(exe, config_dir)
    }

    fn elevated(&self) -> bool {
        crate::proc_env::elevated()
    }

    fn file(&self, path: &Path) -> Result<Option<String>, Unreadable> {
        use std::io::Read as _;
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Unreadable),
        };
        let mut text = String::new();
        file.take(1024 * 1024).read_to_string(&mut text).map_err(|_| Unreadable)?;
        Ok(Some(text))
    }

    fn modified(&self, path: &Path) -> Option<SystemTime> {
        std::fs::metadata(path).and_then(|m| m.modified()).ok()
    }

    fn is_file(&self, path: &Path) -> bool {
        path.is_file()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::freellm::parse_local_url;

    const MAX: &str = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"max"}"#;

    #[derive(Default)]
    struct Fake {
        procs: Vec<Proc>,
        env: HashMap<u32, Vec<(&'static str, &'static str)>>,
        unreadable: Vec<u32>,
        files: HashMap<PathBuf, String>,
        asked: Cell<u32>,
        reads: Cell<u32>,
        installed: bool,
        exes: HashMap<u32, &'static str>,
        cwds: HashMap<u32, &'static str>,
        born: HashMap<u32, u64>,
        answer: Option<&'static str>,
        /// Answer per program, overriding `answer`.
        answers: HashMap<PathBuf, &'static str>,
        elevated: bool,
    }

    impl Source for Fake {
        fn processes(&self) -> Vec<Proc> {
            self.procs.clone()
        }
        fn created(&self, pid: u32) -> u64 {
            self.born.get(&pid).copied().unwrap_or(u64::from(pid))
        }
        fn read(&self, pid: u32, var: &mut dyn FnMut(&str, &str)) -> Option<Started> {
            self.reads.set(self.reads.get() + 1);
            if self.unreadable.contains(&pid) {
                return None;
            }
            for (n, v) in self.env.get(&pid).into_iter().flatten() {
                var(n, v);
            }
            Some(Started { settings_flag: false, cwd: self.cwds.get(&pid).map(PathBuf::from) })
        }
        fn exe(&self, pid: u32) -> Option<PathBuf> {
            Some(PathBuf::from(self.exes.get(&pid).copied().unwrap_or(r"C:\u\.local\bin\claude.exe")))
        }
        fn elevated(&self) -> bool {
            self.elevated
        }
        fn auth_status(&self, exe: &Path, _: Option<&Path>) -> Option<String> {
            self.asked.set(self.asked.get() + 1);
            Some(self.answers.get(exe).copied().or(self.answer).unwrap_or(MAX).to_string())
        }
        fn file(&self, path: &Path) -> Result<Option<String>, Unreadable> {
            Ok(self.files.get(path).cloned())
        }
        fn modified(&self, _: &Path) -> Option<SystemTime> {
            None
        }
        fn is_file(&self, path: &Path) -> bool {
            if path.ends_with("app.asar") { self.files.contains_key(path) } else { self.installed }
        }
    }

    fn proc(pid: u32, parent: u32, name: &str) -> Proc {
        Proc { pid, parent, name: name.to_string() }
    }

    /// Obsidian (10, with a renderer 11), a CLI (20) below it, and the desktop app's own claude.exe.
    fn obsidian_with_cli() -> Fake {
        Fake {
            procs: vec![
                proc(10, 1, "Obsidian.exe"),
                proc(11, 10, "Obsidian.exe"),
                proc(20, 11, "claude.exe"),
                proc(90, 1, "claude.exe"),
            ],
            env: HashMap::from([(90, vec![("ANTHROPIC_API_KEY", "desktop-app")])]),
            ..Fake::default()
        }
    }

    fn places() -> Places {
        Places {
            user_profile: Some(PathBuf::from(r"C:\u")),
            program_files: Some(PathBuf::from(r"C:\pf")),
            obsidian_json: Some(PathBuf::from(r"C:\o\obsidian.json")),
        }
    }

    fn run(fake: &Fake) -> Option<(Detected, bool)> {
        run_with(&mut Detector::default(), fake)
    }

    fn run_with(detector: &mut Detector, fake: &Fake) -> Option<(Detected, bool)> {
        let url = parse_local_url("http://127.0.0.1:31415").unwrap();
        detector.detect(fake, &places(), "Obsidian.exe", &url, Instant::now())
    }

    fn route_of(fake: &Fake) -> Option<Detected> {
        let url = parse_local_url("http://127.0.0.1:31415").unwrap();
        vault_route(fake, &places(), Path::new(r"C:\Vaults\Shop"), &url)
    }

    fn with_file(folder: &str, name: &str, text: &str) -> Fake {
        let path = Path::new(r"C:\Vaults\Shop").join(folder).join(name);
        Fake { files: HashMap::from([(path, text.to_string())]), ..Fake::default() }
    }

    #[test]
    fn a_vault_with_its_own_key_is_flagged() {
        let claude = with_file(".claude", "settings.local.json", r#"{"env":{"ANTHROPIC_API_KEY":"x"}}"#);
        assert_eq!(route_of(&claude), Some(Detected::ApiKey));
        let claudian = with_file(
            ".claudian",
            "claudian-settings.json",
            r#"{"sharedEnvironmentVariables":"ANTHROPIC_API_KEY=x"}"#,
        );
        assert_eq!(route_of(&claudian), Some(Detected::ApiKey));
    }

    #[test]
    fn unreadable_settings_are_flagged() {
        let fake = with_file(".claude", "settings.json", "not json");
        assert_eq!(route_of(&fake), Some(Detected::Unknown));
    }

    #[test]
    fn a_plain_vault_is_clean() {
        assert_eq!(route_of(&Fake::default()), None);
    }

    #[test]
    fn no_obsidian_means_nothing_to_say() {
        let fake = Fake { procs: vec![proc(90, 1, "claude.exe")], ..Fake::default() };
        assert_eq!(run(&fake), None);
    }

    const PRO: &str = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"pro"}"#;

    fn scanned(fake: &Fake) -> (Option<(Detected, bool)>, Scan) {
        let mut detector = Detector::default();
        let url = parse_local_url("http://127.0.0.1:31415").unwrap();
        let found = detector.detect(fake, &places(), "Obsidian.exe", &url, Instant::now());
        (found, detector.last.clone())
    }

    #[test]
    fn a_pro_sign_in_reports_pro() {
        let fake = Fake { answer: Some(PRO), ..obsidian_with_cli() };
        let (found, scan) = scanned(&fake);
        assert_eq!(found, Some((Detected::Max, false)));
        assert_eq!((scan.plan, scan.plans_differ), (Some(Plan::Pro), false));
    }

    #[test]
    fn obsidians_own_key_is_reported_although_the_cli_is_clean() {
        let mut fake = obsidian_with_cli();
        assert_eq!(scanned(&fake).1.own_route, None);
        fake.env.insert(10, vec![("ANTHROPIC_API_KEY", "x")]);
        let (found, scan) = scanned(&fake);
        assert_eq!(found, Some((Detected::Max, false)), "the CLI alone decides the display");
        assert_eq!(scan.own_route, Some(Detected::ApiKey));
    }

    #[test]
    fn an_unreadable_obsidian_is_not_taken_as_clean() {
        let mut fake = obsidian_with_cli();
        fake.unreadable.push(10);
        assert_eq!(scanned(&fake).1.own_route, Some(Detected::Unverified));
    }

    #[test]
    fn a_session_without_a_plan_hides_the_plan() {
        let mut fake = obsidian_with_cli();
        fake.procs.push(proc(21, 11, "claude.exe"));
        fake.exes.insert(21, r"C:\other\claude.exe");
        fake.answers.insert(
            PathBuf::from(r"C:\other\claude.exe"),
            r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","subscriptionType":"enterprise"}"#,
        );
        let scan = scanned(&fake).1;
        assert_eq!(scan.plan, None);
        assert!(scan.plans_differ);
    }

    #[test]
    fn differing_plans_report_none() {
        let mut fake = obsidian_with_cli();
        fake.procs.push(proc(21, 10, "claude.exe"));
        fake.exes.insert(21, r"C:\other\claude.exe");
        fake.answers.insert(PathBuf::from(r"C:\other\claude.exe"), PRO);
        let (_, scan) = scanned(&fake);
        assert_eq!((scan.plan, scan.plans_differ), (None, true));
    }

    #[test]
    fn every_cli_folder_is_listed() {
        let mut fake = obsidian_with_cli();
        fake.cwds.insert(20, r"C:\project");
        fake.procs.push(proc(21, 10, "claude.exe"));
        fake.unreadable.push(21);
        let (_, scan) = scanned(&fake);
        let mut folders = scan.cli_folders.clone();
        folders.sort();
        assert_eq!(folders, vec![None, Some(PathBuf::from(r"C:\project"))]);
    }

    #[test]
    fn a_clean_cli_below_obsidian_is_max_and_foreign_claude_exes_are_ignored() {
        assert_eq!(run(&obsidian_with_cli()), Some((Detected::Max, false)));
    }

    #[test]
    fn an_app_run_as_administrator_never_runs_the_cli() {
        let fake = Fake { elevated: true, ..obsidian_with_cli() };
        assert_eq!(run(&fake), Some((Detected::Unverified, false)));
        assert_eq!(fake.asked.get(), 0, "a user-writable exe would run with administrator rights");
        // What can be told without running it is still told.
        let mut fake = Fake { elevated: true, ..obsidian_with_cli() };
        fake.env.insert(20, vec![("ANTHROPIC_API_KEY", "x")]);
        assert_eq!(run(&fake), Some((Detected::ApiKey, false)));
    }

    #[test]
    fn a_key_in_the_cli_wins_without_asking_it() {
        let mut fake = obsidian_with_cli();
        fake.env.insert(20, vec![("ANTHROPIC_API_KEY", "x")]);
        assert_eq!(run(&fake), Some((Detected::ApiKey, false)));
        assert_eq!(fake.asked.get(), 0);
    }

    #[test]
    fn differing_processes_report_the_expensive_one_as_mixed() {
        let mut fake = obsidian_with_cli();
        fake.procs.push(proc(21, 10, "claude.exe"));
        fake.env.insert(21, vec![("ANTHROPIC_API_KEY", "x")]);
        assert_eq!(run(&fake), Some((Detected::ApiKey, true)));
    }

    #[test]
    fn an_unreadable_process_is_never_max() {
        let mut fake = obsidian_with_cli();
        fake.unreadable.push(20);
        assert_eq!(run(&fake), Some((Detected::Unverified, false)));
    }

    #[test]
    fn a_key_in_the_folder_a_session_works_in_counts_for_that_session_only() {
        let mut fake = obsidian_with_cli();
        fake.cwds.insert(20, r"C:\project");
        fake.files.insert(
            PathBuf::from(r"C:\project").join(".claude").join("settings.local.json"),
            r#"{"apiKeyHelper":"k.cmd"}"#.to_string(),
        );
        assert_eq!(run(&fake), Some((Detected::ApiKey, false)));
        fake.cwds.insert(20, r"C:\elsewhere");
        assert_eq!(run(&fake), Some((Detected::Max, false)));
    }

    #[test]
    fn an_unreadable_vault_list_is_never_max() {
        let mut fake = Fake { procs: vec![proc(10, 1, "Obsidian.exe")], installed: true, ..Fake::default() };
        fake.files.insert(PathBuf::from(r"C:\o\obsidian.json"), "{ half written".to_string());
        assert_eq!(run(&fake), Some((Detected::Unverified, false)));
    }

    #[test]
    fn several_clis_are_each_asked_once() {
        let mut fake = obsidian_with_cli();
        fake.procs.push(proc(21, 10, "claude.exe"));
        fake.exes.insert(21, r"C:\other\claude.exe");
        let mut detector = Detector::default();
        run_with(&mut detector, &fake);
        run_with(&mut detector, &fake);
        assert_eq!(fake.asked.get(), 2);
    }

    #[test]
    fn the_desktop_app_below_obsidian_is_neither_read_nor_run() {
        for (exe, asar) in [
            (r"C:\Program Files\WindowsApps\Claude_1\app\claude.exe", None),
            (r"C:\u\AppData\Local\AnthropicClaude\claude.exe", Some(r"C:\u\AppData\Local\AnthropicClaude")),
        ] {
            let mut fake = obsidian_with_cli();
            fake.exes.insert(20, exe);
            fake.env.insert(20, vec![("ANTHROPIC_API_KEY", "x")]);
            if let Some(dir) = asar {
                fake.files.insert(PathBuf::from(dir).join("resources").join("app.asar"), String::new());
            }
            fake.installed = true;
            assert_eq!(run(&fake), Some((Detected::Max, false)), "{exe}");
        }
    }

    #[test]
    fn a_process_older_than_its_parent_is_not_a_child() {
        let mut fake = obsidian_with_cli();
        fake.born.insert(20, 3);
        fake.env.insert(20, vec![("ANTHROPIC_API_KEY", "x")]);
        fake.installed = true;
        assert_eq!(run(&fake), Some((Detected::Max, false)));
    }

    #[test]
    fn a_relative_config_folder_is_unknown() {
        let mut fake = obsidian_with_cli();
        fake.env.insert(20, vec![("CLAUDE_CONFIG_DIR", "rel")]);
        assert_eq!(run(&fake), Some((Detected::Unknown, false)));
    }

    #[test]
    fn a_key_in_an_open_vaults_settings_counts() {
        let mut fake = Fake { procs: vec![proc(10, 1, "Obsidian.exe")], installed: true, ..Fake::default() };
        let json = r#"{"vaults":{"a":{"path":"C:\\v","open":true},"b":{"path":"C:\\w"}}}"#;
        fake.files.insert(PathBuf::from(r"C:\o\obsidian.json"), json.to_string());
        fake.files.insert(
            PathBuf::from(r"C:\v").join(".claude").join("settings.local.json"),
            r#"{"apiKeyHelper":"k.cmd"}"#.to_string(),
        );
        assert_eq!(run(&fake), Some((Detected::ApiKey, false)));
    }

    #[test]
    fn without_a_cli_obsidian_and_claudians_text_decide() {
        let mut fake = Fake { procs: vec![proc(10, 1, "Obsidian.exe")], installed: true, ..Fake::default() };
        assert_eq!(run(&fake), Some((Detected::Max, false)));
        let json = r#"{"vaults":{"a":{"path":"C:\\v","open":true}}}"#;
        fake.files.insert(PathBuf::from(r"C:\o\obsidian.json"), json.to_string());
        fake.files.insert(
            PathBuf::from(r"C:\v").join(".claudian").join("claudian-settings.json"),
            r#"{"sharedEnvironmentVariables":"ANTHROPIC_API_KEY=x"}"#.to_string(),
        );
        assert_eq!(run(&fake), Some((Detected::ApiKey, false)));
    }

    #[test]
    fn without_any_cli_the_account_stays_unknown() {
        let fake = Fake { procs: vec![proc(10, 1, "Obsidian.exe")], ..Fake::default() };
        assert_eq!(run(&fake), Some((Detected::Unverified, false)));
    }

    #[test]
    fn each_process_is_read_once_and_the_cli_answer_is_reused() {
        let fake = obsidian_with_cli();
        let mut detector = Detector::default();
        run_with(&mut detector, &fake);
        run_with(&mut detector, &fake);
        // The CLI and Obsidian's own process, each once.
        assert_eq!((fake.reads.get(), fake.asked.get()), (2, 1));
    }
}
