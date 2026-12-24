//! Reads, from processes of the same user, what [`crate::detector`] needs: the process tree, the
//! environment and command line of a process, and the answer of `claude auth status`.
//!
//! The environment of a process can hold keys. Each variable is handed to a callback and the
//! buffers are wiped afterwards; nothing here stores, prints or logs a value.

use std::ffi::{OsString, c_void};
use std::io::{self, Read};
use std::mem::{size_of, zeroed};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::{
    GetTokenInformation, TOKEN_ELEVATION_TYPE, TOKEN_QUERY, TokenElevationType, TokenElevationTypeFull,
};
use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows_sys::Win32::System::Threading::{
    GetCurrentProcess, OpenProcessToken,
    GetProcessTimes, IsWow64Process, OpenProcess, PROCESS_BASIC_INFORMATION, PROCESS_QUERY_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ, QueryFullProcessImageNameW,
};
use zeroize::Zeroizing;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Larger environments or command lines are not real ones.
const MAX_ENV_BYTES: usize = 1024 * 1024;
const MAX_ANSWER_BYTES: u64 = 64 * 1024;
const CLI_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proc {
    pub pid: u32,
    pub parent: u32,
    pub name: String,
}

/// What a process was started with, besides its variables.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Started {
    /// The command line passes `--settings`.
    pub settings_flag: bool,
    /// The folder it works in, whose project settings Claude Code reads.
    pub cwd: Option<PathBuf>,
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by this module and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

fn open(pid: u32, access: u32) -> io::Result<Handle> {
    // SAFETY: plain call; a null handle is checked.
    let h = unsafe { OpenProcess(access, 0, pid) };
    if h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Handle(h)) }
}

/// All processes, with their parent and image name.
pub fn list() -> io::Result<Vec<Proc>> {
    // SAFETY: the snapshot handle is checked and closed; the entry is sized as the API demands.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snapshot = Handle(snapshot);
        let mut entry: PROCESSENTRY32W = zeroed();
        entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
        let mut out = Vec::new();
        let mut more = Process32FirstW(snapshot.0, &mut entry);
        while more != 0 {
            let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
            out.push(Proc {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                name: String::from_utf16_lossy(&entry.szExeFile[..len]),
            });
            more = Process32NextW(snapshot.0, &mut entry);
        }
        Ok(out)
    }
}

pub fn created(pid: u32) -> u64 {
    let Ok(h) = open(pid, PROCESS_QUERY_LIMITED_INFORMATION) else { return 0 };
    // SAFETY: four valid out pointers.
    unsafe {
        let (mut c, mut e, mut k, mut u): (FILETIME, FILETIME, FILETIME, FILETIME) =
            (zeroed(), zeroed(), zeroed(), zeroed());
        if GetProcessTimes(h.0, &mut c, &mut e, &mut k, &mut u) == 0 {
            return 0;
        }
        (u64::from(c.dwHighDateTime) << 32) | u64::from(c.dwLowDateTime)
    }
}

pub fn exe_path(pid: u32) -> Option<PathBuf> {
    let h = open(pid, PROCESS_QUERY_LIMITED_INFORMATION).ok()?;
    let mut buf = vec![0u16; 32 * 1024];
    let mut len = buf.len() as u32;
    // SAFETY: `len` is the buffer length going in and the used length coming out.
    let ok = unsafe { QueryFullProcessImageNameW(h.0, 0, buf.as_mut_ptr(), &mut len) };
    (ok != 0).then(|| PathBuf::from(std::ffi::OsString::from_wide(&buf[..len as usize])))
}

fn read_bytes(h: &Handle, address: usize, len: usize) -> io::Result<Zeroizing<Vec<u8>>> {
    let mut buf = Zeroizing::new(vec![0u8; len]);
    let mut read = 0usize;
    // SAFETY: the buffer has `len` bytes; the address belongs to the other process and is only
    // dereferenced by the system, which fails on an invalid one.
    let ok = unsafe {
        ReadProcessMemory(h.0, address as *const c_void, buf.as_mut_ptr().cast(), len, &mut read)
    };
    if ok == 0 || read != len {
        return Err(io::Error::other("process memory cannot be read"));
    }
    Ok(buf)
}

fn read_usize(h: &Handle, address: usize) -> io::Result<usize> {
    let bytes = read_bytes(h, address, size_of::<usize>())?;
    Ok(usize::from_le_bytes(bytes[..].try_into().map_err(|_| io::Error::other("short read"))?))
}

fn read_utf16(h: &Handle, address: usize, len: usize) -> io::Result<Zeroizing<Vec<u16>>> {
    if len > MAX_ENV_BYTES {
        return Err(io::Error::other("unreasonable size"));
    }
    let bytes = read_bytes(h, address, len)?;
    Ok(Zeroizing::new(bytes.as_chunks::<2>().0.iter().map(|&c| u16::from_le_bytes(c)).collect()))
}

/// An `EnvironmentSize` or pointer that cannot be right means the layout was read wrongly; taking
/// that for "no variables" would report "Max".
fn plausible_block(address: usize, len: usize) -> bool {
    address != 0 && len >= 4 && len.is_multiple_of(2)
}

/// Calls `var` for every `ANTHROPIC_*` and `CLAUDE_*` variable of the process. The other variables
/// are only looked at by name and never copied.
///
/// The offsets are those of 64-bit Windows; a 32-bit process is refused.
pub fn read_process(pid: u32, var: &mut dyn FnMut(&str, &str)) -> io::Result<Started> {
    if !cfg!(target_pointer_width = "64") {
        return Err(io::Error::other("needs a 64-bit build"));
    }
    let h = open(pid, PROCESS_QUERY_INFORMATION | PROCESS_VM_READ)?;
    let mut wow64 = 0;
    // SAFETY: valid handle and out pointer.
    if unsafe { IsWow64Process(h.0, &mut wow64) } == 0 || wow64 != 0 {
        return Err(io::Error::other("32-bit process"));
    }
    // SAFETY: the structure and its size match the requested information class.
    let peb = unsafe {
        let mut info: PROCESS_BASIC_INFORMATION = zeroed();
        let status = NtQueryInformationProcess(
            h.0,
            ProcessBasicInformation,
            (&mut info as *mut PROCESS_BASIC_INFORMATION).cast(),
            size_of::<PROCESS_BASIC_INFORMATION>() as u32,
            std::ptr::null_mut(),
        );
        if status < 0 {
            return Err(io::Error::other("process information not available"));
        }
        info.PebBaseAddress as usize
    };
    // PEB.ProcessParameters, then CurrentDirectory, CommandLine, Environment and EnvironmentSize.
    let params = read_usize(&h, peb + 0x20)?;
    let cmd_len = read_bytes(&h, params + 0x70, 2)?;
    let cmd_len = usize::from(u16::from_le_bytes([cmd_len[0], cmd_len[1]]));
    let cmd = read_utf16(&h, read_usize(&h, params + 0x78)?, cmd_len)?;
    let cwd_len = read_bytes(&h, params + 0x38, 2)?;
    let cwd_len = usize::from(u16::from_le_bytes([cwd_len[0], cwd_len[1]]));
    let cwd = String::from_utf16_lossy(&read_utf16(&h, read_usize(&h, params + 0x40)?, cwd_len)?);
    let cwd = PathBuf::from(cwd);
    if !cwd.is_absolute() {
        return Err(io::Error::other("working folder cannot be read"));
    }
    let env = read_usize(&h, params + 0x80)?;
    let env_len = read_usize(&h, params + 0x3F0)?;
    if !plausible_block(env, env_len) {
        return Err(io::Error::other("environment cannot be read"));
    }
    let block = read_utf16(&h, env, env_len)?;
    let mut looks_like_environment = false;
    for entry in block.split(|&c| c == 0).filter(|e| e.len() > 1) {
        // Names may start with `=` (drive folders), so the separator is searched from the second unit.
        let Some(eq) = entry[1..].iter().position(|&c| c == u16::from(b'=')) else { continue };
        let (name, value) = entry.split_at(eq + 1);
        let name = String::from_utf16_lossy(name).to_ascii_uppercase();
        looks_like_environment |= name == "PATH" || name == "SYSTEMROOT";
        if !(name.starts_with("ANTHROPIC_") || name.starts_with("CLAUDE_")) {
            continue;
        }
        // Sized up front, so that no half-built copy of a key is left behind by growing.
        let value = &value[1..];
        let mut text = Zeroizing::new(String::with_capacity(value.len() * 3));
        text.extend(char::decode_utf16(value.iter().copied()).map(|c| c.unwrap_or('\u{fffd}')));
        var(&name, &text);
    }
    if !looks_like_environment {
        return Err(io::Error::other("environment cannot be read"));
    }
    Ok(Started {
        settings_flag: has_settings_flag(&cmd),
        cwd: Some(cwd),
    })
}

/// Whether the command line brings settings of its own. Searched in place: it may hold a key, so no
/// further copy of it is made.
fn has_settings_flag(cmd: &[u16]) -> bool {
    [" --settings ", " --settings=", " --managed-settings ", " --managed-settings="].iter().any(|flag| {
        cmd.windows(flag.len()).any(|w| w.iter().copied().eq(flag.encode_utf16()))
    })
}

/// Whether this process runs "as administrator" while the user's other programs do not. With user
/// account control off there is no such split and `false` is returned. An unanswered question
/// counts as elevated.
pub fn elevated() -> bool {
    let mut token = std::ptr::null_mut();
    // SAFETY: the pseudo handle of this process is always valid; `token` receives a handle.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return true;
    }
    let mut kind: TOKEN_ELEVATION_TYPE = 0;
    let mut length = 0;
    // SAFETY: `kind` is as large as the size passed; the token is closed once.
    let answered = unsafe {
        let answered = GetTokenInformation(
            token,
            TokenElevationType,
            (&raw mut kind).cast(),
            size_of::<TOKEN_ELEVATION_TYPE>() as u32,
            &mut length,
        ) != 0;
        CloseHandle(token);
        answered
    };
    !answered || kind == TokenElevationTypeFull
}

/// The Windows folder as the system knows it, never from the environment: a program of the same
/// user can change `%SystemRoot%` for an app that is later run as administrator.
pub fn windows_dir() -> Option<PathBuf> {
    let mut buffer = [0u16; 260];
    // SAFETY: the buffer is as long as the size passed.
    let length = unsafe { GetSystemWindowsDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    (length > 0 && length < buffer.len()).then(|| PathBuf::from(OsString::from_wide(&buffer[..length])))
}

/// The answer of `<exe> auth status`. The CLI sees none of this app's `ANTHROPIC_*` or
/// `CLAUDE_*` variables, only the config folder of the process asked about.
pub fn auth_status(exe: &Path, config_dir: Option<&Path>) -> Option<String> {
    let mut cmd = Command::new(exe);
    cmd.args(["auth", "status"]);
    for (name, _) in std::env::vars_os() {
        let upper = name.to_string_lossy().to_ascii_uppercase();
        if upper.starts_with("ANTHROPIC_") || upper.starts_with("CLAUDE") {
            cmd.env_remove(&name);
        }
    }
    if let Some(dir) = config_dir {
        cmd.env("CLAUDE_CONFIG_DIR", dir);
    }
    // The exe's own folder holds no project settings.
    if let Some(dir) = exe.parent().filter(|d| !d.as_os_str().is_empty()) {
        cmd.current_dir(dir);
    }
    answer_of(&mut cmd)
}

/// What a console program prints, without a window, bounded in size and time.
pub(crate) fn answer_of(cmd: &mut Command) -> Option<String> {
    let mut child = cmd
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let answer = read_in_background(stdout.take(MAX_ANSWER_BYTES));
    let deadline = Instant::now() + CLI_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    await_answer(&answer, deadline.saturating_duration_since(Instant::now()))
}

/// Reads to the end on a thread of its own. A process the CLI leaves behind can keep the pipe open
/// for good; the thread then stays behind, but nobody waits for it.
fn read_in_background(mut source: impl Read + Send + 'static) -> Receiver<Option<String>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut text = String::new();
        let _ = tx.send(source.read_to_string(&mut text).ok().map(|_| text));
    });
    rx
}

fn await_answer(answer: &Receiver<Option<String>>, budget: Duration) -> Option<String> {
    answer.recv_timeout(budget).ok().flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_that_bring_their_own_settings_are_found() {
        let found = |cmd: &str| has_settings_flag(&cmd.encode_utf16().collect::<Vec<_>>());
        for cmd in ["claude --settings x.json", "claude --settings={}", "claude --managed-settings {}"] {
            assert!(found(cmd), "{cmd}");
        }
        assert!(!found("claude --setting-sources user,project,local"));
        assert!(!found(""));
    }

    #[test]
    fn reads_the_environment_and_parent_of_an_own_child() {
        let mut child = Command::new("cmd.exe")
            .args(["/c", "ping -n 20 127.0.0.1"])
            .env("ANTHROPIC_API_KEY", "placeholder-value")
            .env("CU_EMPTY_TEST", "")
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let listed = list().unwrap().into_iter().find(|p| p.pid == child.id());
        let mut seen = None;
        let mut started = None;
        // A freshly created process may not have its parameters set up yet.
        for _ in 0..50 {
            match read_process(child.id(), &mut |name, value| {
                if name == "ANTHROPIC_API_KEY" {
                    seen = Some(value == "placeholder-value");
                }
            }) {
                Ok(info) => {
                    started = Some(info);
                    break;
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        let exe = exe_path(child.id());
        let born = created(child.id());
        let own = created(std::process::id());
        let _ = child.kill();
        let _ = child.wait();
        let listed = listed.expect("child is listed");
        assert_eq!(listed.parent, std::process::id());
        assert_eq!(listed.name.to_ascii_lowercase(), "cmd.exe");
        assert_eq!(seen, Some(true));
        let started = started.expect("child can be read");
        assert!(!started.settings_flag);
        let cwd = started.cwd.expect("working folder");
        assert_eq!(cwd.canonicalize().unwrap(), std::env::current_dir().unwrap().canonicalize().unwrap());
        assert!(exe.unwrap().to_string_lossy().to_ascii_lowercase().ends_with("cmd.exe"));
        assert!(born >= own && own > 0);
    }

    #[test]
    fn an_impossible_environment_block_is_refused() {
        assert!(plausible_block(0x1000, 4));
        for (address, len) in [(0, 100), (0x1000, 0), (0x1000, 2), (0x1000, 5)] {
            assert!(!plausible_block(address, len), "{address} {len}");
        }
    }

    #[test]
    fn a_pipe_that_stays_open_does_not_block() {
        struct Never;
        impl Read for Never {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                std::thread::sleep(Duration::from_secs(30));
                Ok(0)
            }
        }
        let started = Instant::now();
        assert_eq!(await_answer(&read_in_background(Never), Duration::from_millis(50)), None);
        assert!(started.elapsed() < Duration::from_secs(5));
        let done = read_in_background(io::Cursor::new("ok"));
        assert_eq!(await_answer(&done, Duration::from_secs(5)).as_deref(), Some("ok"));
    }

    #[test]
    fn a_missing_process_is_an_error() {
        assert!(read_process(u32::MAX - 3, &mut |_, _| {}).is_err());
    }
}
