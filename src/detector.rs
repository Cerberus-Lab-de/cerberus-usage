//! Finds out how the Claude processes of a running Obsidian are billed, also when this app did not
//! start Obsidian. Sources, per the design: the environment of every `claude.exe` below Obsidian
//! (else of Obsidian itself plus Claudian's environment texts), Claude's settings files, and only
//! when none of these changes the route, `claude auth status` for the account.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::detect::{
    Detected, Traits, account_from_auth_status, combine, traits_from_claudian, traits_from_settings,
};
use crate::freellm::LocalUrl;
use crate::proc_env::Proc;

const CLI_NAME: &str = "claude.exe";
/// How long an answer of the CLI is reused while the sign-in file does not change.
const ACCOUNT_TTL: Duration = Duration::from_secs(5 * 60);

/// The file is there but cannot be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unreadable;

/// The OS, abstracted so the decision is testable without real processes or the real Claude files.
pub trait Source {
    fn processes(&self) -> Vec<Proc>;
    fn created(&self, pid: u32) -> u64;
    /// Variables go to `var`; the result says whether the command line passes `--settings`.
    fn read(&self, pid: u32, var: &mut dyn FnMut(&str, &str)) -> Option<bool>;
    fn exe(&self, pid: u32) -> Option<PathBuf>;
    fn auth_status(&self, exe: &Path, config_dir: Option<&Path>) -> Option<String>;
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
}

type AccountKey = (PathBuf, Option<PathBuf>, Option<SystemTime>);

#[derive(Default)]
pub struct Detector {
    /// Per process id and creation time: a process keeps its environment, so it is read once.
    seen: HashMap<(u32, u64), Read>,
    account: Option<(AccountKey, Instant, Detected)>,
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
        let procs = src.processes();
        let (roots, clis) = below(&procs, image);
        if roots.is_empty() {
            self.seen.clear();
            return None;
        }
        let no_cli = clis.is_empty();
        let targets = if no_cli { roots } else { clis };
        let vaults = open_vaults(src, places);
        let mut alive = HashSet::new();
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
                        results.push(Detected::Unverified);
                        continue;
                    }
                },
            };
            let config_dir = read
                .config_dir
                .clone()
                .or_else(|| places.user_profile.as_ref().map(|p| p.join(".claude")));
            let mut traits = read.traits.merge(file_traits(src, places, config_dir.as_deref(), &vaults, freellm));
            if no_cli {
                for vault in &vaults {
                    let path = vault.join(".claudian").join("claudian-settings.json");
                    traits = traits.merge(read_file_traits(src, &path, |t| traits_from_claudian(t, freellm)));
                }
            }
            results.push(match traits.route() {
                Some(route) => route,
                None => {
                    let exe = if no_cli { installed_cli(src, places) } else { src.exe(proc.pid) };
                    match exe {
                        Some(exe) => self.account(src, exe, read.config_dir.clone(), config_dir.as_deref(), now),
                        None => Detected::Unverified,
                    }
                }
            });
        }
        self.seen.retain(|key, _| alive.contains(key));
        combine(results)
    }

    fn account(
        &mut self,
        src: &dyn Source,
        exe: PathBuf,
        config_env: Option<PathBuf>,
        config_dir: Option<&Path>,
        now: Instant,
    ) -> Detected {
        let signed_in = config_dir.and_then(|d| src.modified(&d.join(".credentials.json")));
        let key: AccountKey = (exe, config_env, signed_in);
        if let Some((cached, at, account)) = &self.account
            && *cached == key
            && now.saturating_duration_since(*at) < ACCOUNT_TTL
        {
            return *account;
        }
        let account = src
            .auth_status(&key.0, key.1.as_deref())
            .map_or(Detected::Unverified, |answer| account_from_auth_status(&answer));
        self.account = Some((key, now, account));
        account
    }
}

/// The Obsidian processes without an Obsidian parent, and every Claude CLI below any of them.
fn below<'a>(procs: &'a [Proc], image: &str) -> (Vec<&'a Proc>, Vec<&'a Proc>) {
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
        for p in procs.iter().filter(|p| p.parent == parent) {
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

fn read_target(src: &dyn Source, pid: u32, freellm: &LocalUrl) -> Option<Read> {
    let mut read = Read::default();
    let settings_flag = src.read(pid, &mut |name, value| {
        if name.eq_ignore_ascii_case("CLAUDE_CONFIG_DIR") {
            let dir = PathBuf::from(value.trim());
            read.config_dir = dir.is_absolute().then_some(dir);
        } else {
            read.traits.add(name, value, freellm);
        }
    })?;
    read.traits.other |= settings_flag;
    Some(read)
}

fn read_file_traits(src: &dyn Source, path: &Path, parse: impl Fn(&str) -> Traits) -> Traits {
    match src.file(path) {
        Ok(Some(text)) => parse(&text),
        Ok(None) => Traits::default(),
        Err(Unreadable) => Traits { other: true, ..Traits::default() },
    }
}

/// The settings files Claude Code reads for these processes: managed, user and the open vaults.
fn file_traits(
    src: &dyn Source,
    places: &Places,
    config_dir: Option<&Path>,
    vaults: &[PathBuf],
    freellm: &LocalUrl,
) -> Traits {
    let mut paths = Vec::new();
    if let Some(dir) = &places.program_files {
        paths.push(dir.join("ClaudeCode").join("managed-settings.json"));
    }
    if let Some(dir) = config_dir {
        paths.push(dir.join("settings.json"));
    }
    for vault in vaults {
        paths.push(vault.join(".claude").join("settings.json"));
        paths.push(vault.join(".claude").join("settings.local.json"));
    }
    paths.iter().fold(Traits::default(), |all, path| {
        all.merge(read_file_traits(src, path, |t| traits_from_settings(t, freellm)))
    })
}

/// The vaults Obsidian marks as open; all of them when none is marked.
fn open_vaults(src: &dyn Source, places: &Places) -> Vec<PathBuf> {
    let Some(Ok(Some(text))) = places.obsidian_json.as_deref().map(|p| src.file(p)) else {
        return Vec::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    let Some(vaults) = value.get("vaults").and_then(Value::as_object) else { return Vec::new() };
    let path = |v: &Value| v.get("path").and_then(Value::as_str).map(PathBuf::from);
    let open: Vec<PathBuf> = vaults
        .values()
        .filter(|v| v.get("open").and_then(Value::as_bool) == Some(true))
        .filter_map(path)
        .collect();
    if open.is_empty() { vaults.values().filter_map(path).collect() } else { open }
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

    fn read(&self, pid: u32, var: &mut dyn FnMut(&str, &str)) -> Option<bool> {
        crate::proc_env::read_process(pid, var).ok()
    }

    fn exe(&self, pid: u32) -> Option<PathBuf> {
        crate::proc_env::exe_path(pid)
    }

    fn auth_status(&self, exe: &Path, config_dir: Option<&Path>) -> Option<String> {
        crate::proc_env::auth_status(exe, config_dir)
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
    }

    impl Source for Fake {
        fn processes(&self) -> Vec<Proc> {
            self.procs.clone()
        }
        fn created(&self, pid: u32) -> u64 {
            u64::from(pid)
        }
        fn read(&self, pid: u32, var: &mut dyn FnMut(&str, &str)) -> Option<bool> {
            self.reads.set(self.reads.get() + 1);
            if self.unreadable.contains(&pid) {
                return None;
            }
            for (n, v) in self.env.get(&pid).into_iter().flatten() {
                var(n, v);
            }
            Some(false)
        }
        fn exe(&self, _: u32) -> Option<PathBuf> {
            Some(PathBuf::from(r"C:\u\.local\bin\claude.exe"))
        }
        fn auth_status(&self, _: &Path, _: Option<&Path>) -> Option<String> {
            self.asked.set(self.asked.get() + 1);
            Some(MAX.to_string())
        }
        fn file(&self, path: &Path) -> Result<Option<String>, Unreadable> {
            Ok(self.files.get(path).cloned())
        }
        fn modified(&self, _: &Path) -> Option<SystemTime> {
            None
        }
        fn is_file(&self, _: &Path) -> bool {
            self.installed
        }
    }

    fn proc(pid: u32, parent: u32, name: &str) -> Proc {
        Proc { pid, parent, name: name.to_string(), created: 0 }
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

    #[test]
    fn no_obsidian_means_nothing_to_say() {
        let fake = Fake { procs: vec![proc(90, 1, "claude.exe")], ..Fake::default() };
        assert_eq!(run(&fake), None);
    }

    #[test]
    fn a_clean_cli_below_obsidian_is_max_and_foreign_claude_exes_are_ignored() {
        assert_eq!(run(&obsidian_with_cli()), Some((Detected::Max, false)));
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
    fn a_key_in_an_open_vaults_settings_counts() {
        let mut fake = obsidian_with_cli();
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
        assert_eq!((fake.reads.get(), fake.asked.get()), (1, 1));
    }
}
