//! Claude Code status line bridge: reads the status line JSON on stdin, stores the Max limit windows
//! for the tray app and prints one short line.
//!
//! `cerberus-usage-statusline.exe [--data-dir <path>]`, default `<exe dir>\config`.
//!
//! It always exits with code 0 and prints nothing but that line, so Claude Code never shows an error.
//! The input is never logged.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;

use cerberus_usage::limits::run_statusline;

/// Claude Code sends a few KiB; anything beyond this is not read.
const MAX_INPUT: u64 = 1024 * 1024;

fn main() {
    // A panic message would end up in the terminal.
    std::panic::set_hook(Box::new(|_| {}));
    let line = std::panic::catch_unwind(run)
        .ok()
        .flatten()
        // Input with no windows: the dashes line, and nothing is written.
        .unwrap_or_else(|| run_statusline("", &PathBuf::new(), 0));
    // Not `println!`: it panics when the reader is already gone.
    let _ = writeln!(std::io::stdout(), "{line}");
}

fn run() -> Option<String> {
    let data_dir = data_dir(std::env::args_os().skip(1))?;
    let mut input = Vec::new();
    std::io::stdin().take(MAX_INPUT).read_to_end(&mut input).ok()?;
    let now = chrono::Utc::now().timestamp();
    Some(run_statusline(&String::from_utf8_lossy(&input), &data_dir, now))
}

fn data_dir(mut args: impl Iterator<Item = OsString>) -> Option<PathBuf> {
    while let Some(arg) = args.next() {
        if arg == "--data-dir" {
            return args.next().filter(|v| !v.is_empty()).map(PathBuf::from);
        }
    }
    Some(std::env::current_exe().ok()?.parent()?.join("config"))
}
