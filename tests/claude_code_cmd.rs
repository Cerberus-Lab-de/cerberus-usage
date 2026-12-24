//! The two command lines, run by the real `cmd.exe` in a home folder with a space and `&`.

use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::Stdio;

use cerberus_usage::claude_code::{terminal_in, update_command};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn cmd_exe() -> PathBuf {
    cerberus_usage::proc_env::windows_dir().unwrap().join(r"System32\cmd.exe")
}

/// A stand-in for `claude.exe` that answers `update` with `exit`.
fn home(exit: i32) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("Max & Mo (x)");
    std::fs::create_dir_all(home.join(r".local\bin")).unwrap();
    let script = format!("@echo off\r\nif \"%1\"==\"update\" (echo updating& exit /b {exit})\r\necho 9.9.9 %*\r\n");
    std::fs::write(home.join(r".local\bin\claude.cmd"), script).unwrap();
    (dir, home)
}

fn run(mut command: std::process::Command) -> (Option<i32>, String) {
    let out = command.creation_flags(CREATE_NO_WINDOW).stdin(Stdio::null()).output().unwrap();
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned())
}

#[test]
fn a_successful_update_shows_the_version_and_keeps_exit_0() {
    let (_dir, home) = home(0);
    let (code, out) = run(update_command(&cmd_exe(), &home, r".local\bin\claude.cmd"));
    assert_eq!(code, Some(0));
    assert!(out.contains("updating") && out.contains("9.9.9"), "{out}");
}

#[test]
fn a_failed_update_keeps_its_exit_code() {
    let (_dir, home) = home(3);
    let (code, out) = run(update_command(&cmd_exe(), &home, r".local\bin\claude.cmd"));
    assert_eq!(code, Some(3));
    assert!(!out.contains("9.9.9"), "{out}");
}

#[test]
fn the_terminal_starts_in_a_folder_of_its_own_below_home() {
    let (_dir, home) = home(0);
    assert!(!home.join("Claude-Terminal").exists());
    // Without input, `cmd /k` ends after the program.
    let (_, out) = run(terminal_in(&cmd_exe(), &home, r".local\bin\claude.cmd").unwrap());
    assert!(out.contains("9.9.9"), "{out}");
    assert!(out.contains(r"Max & Mo (x)\Claude-Terminal>"), "the prompt shows the folder: {out}");
    // A second start finds the folder there.
    assert!(terminal_in(&cmd_exe(), &home, r".local\bin\claude.cmd").is_ok());
}
