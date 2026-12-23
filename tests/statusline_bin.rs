//! Runs the real status line bridge exe the way Claude Code does: JSON on stdin, one line on stdout.
//! Every run gets its own temp data folder and config folder.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use cerberus_usage::limits::{STATUSLINE_FILE, read_statusline_file};

fn run_bridge(stdin: &[u8], data_dir: &Path) -> Output {
    let config = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cerberus-usage-statusline"))
        .arg("--data-dir")
        .arg(data_dir)
        .env("CLAUDE_CONFIG_DIR", config.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The bridge stops reading at its input cap, so a huge write may end in a broken pipe.
    let _ = child.stdin.take().unwrap().write_all(stdin);
    child.wait_with_output().unwrap()
}

#[test]
fn bin_exits_zero_on_garbage() {
    let junk: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
    let huge = vec![b'x'; 5 * 1024 * 1024];
    for (name, input) in [
        ("not json", &b"not json"[..]),
        ("binary junk", &junk[..]),
        ("empty", &b""[..]),
        ("5 MB", &huge[..]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let out = run_bridge(input, dir.path());
        assert_eq!(out.status.code(), Some(0), "{name}");
        assert_eq!(out.stdout, "5h \u{2013} \u{b7} 7d \u{2013}\n".as_bytes(), "{name}");
        assert!(out.stderr.is_empty(), "{name}: {:?}", String::from_utf8_lossy(&out.stderr));
        assert!(!dir.path().join(STATUSLINE_FILE).exists(), "{name}");
    }
}

#[test]
fn bin_writes_file_for_valid_input() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("config");
    let input = br#"{"model":{"id":"x"},"rate_limits":{
        "five_hour":{"used_percentage":23.5,"resets_at":1794136200},
        "seven_day":{"used_percentage":80,"resets_at":1794240000}}}"#;
    let out = run_bridge(input, &data);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout, "5h 24 % \u{b7} 7d 80 %\n".as_bytes());
    assert!(out.stderr.is_empty());

    let snap = read_statusline_file(&data).unwrap();
    assert_eq!(snap.session.unwrap().percent, 23.5);
    assert_eq!(snap.week.unwrap().resets_at, 1_794_240_000);
    assert!(snap.week.unwrap().updated_at > 1_700_000_000, "stamped with the current time");
}

#[test]
fn bin_prints_the_line_when_the_write_fails() {
    let dir = tempfile::tempdir().unwrap();
    // A file where the data folder should be: nothing can be written there.
    let data = dir.path().join("config");
    std::fs::write(&data, b"in the way").unwrap();
    let input = br#"{"rate_limits":{"five_hour":{"used_percentage":23,"resets_at":1794136200}}}"#;
    let out = run_bridge(input, &data);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout, "5h 23 % \u{b7} 7d \u{2013}\n".as_bytes());
    assert!(out.stderr.is_empty());
    assert_eq!(std::fs::read(&data).unwrap(), b"in the way");
}
