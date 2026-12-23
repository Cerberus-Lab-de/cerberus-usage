//! Adds and removes the `statusLine` entry in Claude Code's `settings.json`.
//!
//! This edits a file that belongs to the user, so the rule is: change nothing but our own entry, and
//! when in doubt write nothing. The edit is textual (every other byte stays as it was), a backup is
//! written before each change and the change itself is atomic.

use std::fs;
use std::io::{self, ErrorKind, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

use crate::io_retry::{create_unique_tmp, rename_new, retry_transient};
use crate::paths;

/// File name of the bridge exe that sits beside the app.
pub const BRIDGE_EXE: &str = "cerberus-usage-statusline.exe";

/// The two files of Claude Code the app cares about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudePaths {
    pub settings: PathBuf,
    pub credentials: PathBuf,
}

/// What the settings file says about the status line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusLineState {
    NoSettingsFile,
    /// Readable, no status line set.
    Free,
    Ours,
    /// Runs this app's bridge, but is not the entry [`install`] writes: the user added to it.
    Edited,
    /// Someone else's entry; `command` is empty when the entry has no command text.
    Foreign { command: String },
    /// Not readable, or a shape that is not edited.
    Unreadable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallOutcome {
    Installed,
    AlreadyOurs,
    Foreign { command: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveOutcome {
    Removed,
    NothingToRemove,
    NotOurs,
    /// Runs this app's bridge, but was changed by hand. Left as it is.
    Edited,
}

/// Why nothing was changed. Never carries file contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupError {
    Read(std::io::ErrorKind),
    /// Not UTF-8, not valid JSON, or the top level is not an object.
    Invalid,
    /// The top level has more than one `statusLine` member.
    Duplicate,
    /// The settings file is a symbolic link; replacing it would break the link.
    Link,
    /// A path that cannot be quoted safely in a shell command line.
    UnsafePath,
    /// The file changed while it was being edited.
    Changed,
    Backup(std::io::ErrorKind),
    Write(std::io::ErrorKind),
}

/// `%CLAUDE_CONFIG_DIR%` (if absolute), else `%USERPROFILE%\.claude`; `None` if neither is usable.
pub fn claude_paths(env: paths::Env) -> Option<ClaudePaths> {
    let dir = paths::abs_env(env, "CLAUDE_CONFIG_DIR")
        .or_else(|| paths::abs_env(env, "USERPROFILE").map(|home| home.join(".claude")))?;
    Some(ClaudePaths { settings: dir.join("settings.json"), credentials: dir.join(".credentials.json") })
}

/// The command Claude Code runs. Forward slashes, because it goes through a bash-style shell.
pub fn command_line(bridge_exe: &Path, data_dir: &Path) -> String {
    format!("\"{}\" --data-dir \"{}\"", slashed(bridge_exe), slashed(data_dir))
}

pub fn inspect(settings: &Path, bridge_exe: &Path) -> StatusLineState {
    match load(settings) {
        Err(_) => StatusLineState::Unreadable,
        Ok(None) => StatusLineState::NoSettingsFile,
        Ok(Some(doc)) => match doc.command() {
            None => StatusLineState::Free,
            Some(command) if is_ours(&command, bridge_exe) => {
                if doc.is_as_installed(bridge_exe) { StatusLineState::Ours } else { StatusLineState::Edited }
            }
            Some(command) => StatusLineState::Foreign { command },
        },
    }
}

/// Our entry, but not the command [`install`] would write now (slashes and case ignored), for
/// example with the data folder of an older install.
pub fn is_outdated(settings: &Path, bridge_exe: &Path, data_dir: &Path) -> bool {
    let Ok(Some(doc)) = load(settings) else { return false };
    let normal = |c: &str| c.trim().replace('\\', "/").to_lowercase();
    doc.command().is_some_and(|c| {
        is_ours(&c, bridge_exe) && normal(&c) != normal(&command_line(bridge_exe, data_dir))
    })
}

/// The command to add to one's own status line script; `None` without the bridge exe or with a
/// path that [`install`] would refuse.
pub fn manual_call(bridge_exe: &Path, data_dir: &Path) -> Option<String> {
    let usable = bridge_exe.is_file() && is_quotable(bridge_exe) && is_quotable(data_dir);
    usable.then(|| command_line(bridge_exe, data_dir))
}

/// Adds our entry, only if there is none yet. `now` (Unix seconds) names the backup.
pub fn install(settings: &Path, bridge_exe: &Path, data_dir: &Path, now: i64) -> Result<InstallOutcome, SetupError> {
    if !is_quotable(bridge_exe) || !is_quotable(data_dir) {
        return Err(SetupError::UnsafePath);
    }
    let entry = serde_json::Value::from(command_line(bridge_exe, data_dir));
    let member = format!("\"statusLine\": {{\"type\":\"command\",\"command\":{entry}}}");
    let Some(doc) = load(settings)? else {
        replace(settings, None, format!("{{\n  {member}\n}}\n").as_bytes(), now)?;
        return Ok(InstallOutcome::Installed);
    };
    if let Some(command) = doc.command() {
        return Ok(if is_ours(&command, bridge_exe) {
            InstallOutcome::AlreadyOurs
        } else {
            InstallOutcome::Foreign { command }
        });
    }
    let newline = if doc.text.contains("\r\n") { "\r\n" } else { "\n" };
    let comma = if doc.members.is_empty() { "" } else { "," };
    let mut text = doc.text.clone();
    text.insert_str(doc.open, &format!("{newline}  {member}{comma}"));
    let mut expected = doc.root.clone();
    expected.insert("statusLine".into(), serde_json::json!({ "type": "command", "command": entry }));
    check_edit(&text, &expected)?;
    replace(settings, Some(doc.text.as_bytes()), text.as_bytes(), now)?;
    Ok(InstallOutcome::Installed)
}

/// Removes the entry, only if it is exactly what [`install`] writes (with any data folder).
pub fn remove(settings: &Path, bridge_exe: &Path, now: i64) -> Result<RemoveOutcome, SetupError> {
    let Some(doc) = load(settings)? else { return Ok(RemoveOutcome::NothingToRemove) };
    let Some(index) = doc.status else { return Ok(RemoveOutcome::NothingToRemove) };
    if !doc.command().is_some_and(|c| is_ours(&c, bridge_exe)) {
        return Ok(RemoveOutcome::NotOurs);
    }
    if !doc.is_as_installed(bridge_exe) {
        return Ok(RemoveOutcome::Edited);
    }
    let mut text = doc.text.clone();
    text.replace_range(doc.span(index), "");
    let mut expected = doc.root.clone();
    expected.remove("statusLine");
    check_edit(&text, &expected)?;
    replace(settings, Some(doc.text.as_bytes()), text.as_bytes(), now)?;
    Ok(RemoveOutcome::Removed)
}

fn slashed(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Absolute, valid Unicode, and nothing a shell expands or ends inside double quotes.
fn is_quotable(path: &Path) -> bool {
    path.is_absolute()
        && path.to_str().is_some_and(|s| !s.chars().any(|c| matches!(c, '"' | '$' | '`') || c.is_control()))
}

/// Ours: the command starts with a quoted token that is the bridge exe (slashes and case ignored).
fn is_ours(command: &str, bridge_exe: &Path) -> bool {
    let first = command.trim_start().strip_prefix('"').and_then(|rest| rest.split_once('"'));
    first.is_some_and(|(token, _)| token.replace('\\', "/").to_lowercase() == slashed(bridge_exe).to_lowercase())
}

/// Exactly the command [`command_line`] builds for this bridge and any data folder (slashes and
/// case ignored): nothing before it, behind it, or inside the quotes that a shell would run.
fn is_installed_command(command: &str, bridge_exe: &Path) -> bool {
    let normal = |s: &str| s.replace('\\', "/").to_lowercase();
    let prefix = format!("\"{}\" --data-dir \"", normal(&slashed(bridge_exe)));
    normal(command)
        .strip_prefix(&prefix)
        .and_then(|rest| rest.strip_suffix('"'))
        .is_some_and(|dir| !dir.is_empty() && !dir.chars().any(|c| matches!(c, '"' | '$' | '`') || c.is_control()))
}

/// The entry as [`install`] writes it. A member that is added, or written twice, is not accepted.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    #[serde(rename = "type")]
    kind: String,
    command: String,
}

/// One top-level member, as byte positions in the file.
struct Member {
    key: String,
    value_start: usize,
    value_end: usize,
    /// Just behind the comma that follows the value, if there is one.
    comma_end: Option<usize>,
}

/// A settings file that is valid JSON with an object on top.
struct Doc {
    text: String,
    root: serde_json::Map<String, serde_json::Value>,
    /// Just behind the opening `{`.
    open: usize,
    members: Vec<Member>,
    /// Index of the `statusLine` member.
    status: Option<usize>,
}

impl Doc {
    /// The command of the entry: `None` without an entry, empty if the entry has no command text.
    fn command(&self) -> Option<String> {
        self.status?;
        let command = self.root.get("statusLine").and_then(|v| v.get("command")).and_then(|c| c.as_str());
        Some(command.unwrap_or_default().to_string())
    }

    /// Whether the entry is exactly what [`install`] writes for `bridge_exe`.
    fn is_as_installed(&self, bridge_exe: &Path) -> bool {
        let Some(member) = self.status.map(|i| &self.members[i]) else { return false };
        let value = &self.text[member.value_start..member.value_end];
        // An array of two strings would deserialize into the struct too.
        value.starts_with('{')
            && serde_json::from_str::<Entry>(value)
                .is_ok_and(|e| e.kind == "command" && is_installed_command(&e.command, bridge_exe))
    }

    /// What to cut so that member `index` and exactly one comma go away. For an entry we inserted
    /// ourselves this is exactly the inserted text.
    fn span(&self, index: usize) -> Range<usize> {
        let member = &self.members[index];
        let previous = index.checked_sub(1).map(|i| &self.members[i]);
        match (member.comma_end, previous) {
            (Some(end), previous) => previous.and_then(|p| p.comma_end).unwrap_or(self.open)..end,
            (None, Some(previous)) => previous.value_end..member.value_end,
            (None, None) => self.open..member.value_end,
        }
    }
}

/// `Ok(None)` if there is no file.
fn load(path: &Path) -> Result<Option<Doc>, SetupError> {
    let bytes = match retry_transient(|| fs::read(path)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(SetupError::Read(e.kind())),
    };
    parse(String::from_utf8(bytes).map_err(|_| SetupError::Invalid)?).map(Some)
}

fn json_body(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// Validates with `serde_json` first, so the position scan below only ever sees valid JSON.
fn parse(text: String) -> Result<Doc, SetupError> {
    let root = serde_json::from_str(json_body(&text)).map_err(|_| SetupError::Invalid)?;
    let bytes = text.as_bytes();
    let open = skip_space(bytes, text.len() - json_body(&text).len()) + 1;
    let mut members = Vec::new();
    let mut at = skip_space(bytes, open);
    while bytes.get(at) == Some(&b'"') {
        let key_end = string_end(bytes, at);
        let key: String = serde_json::from_str(&text[at..key_end]).map_err(|_| SetupError::Invalid)?;
        // Behind the key: spaces, `:`, spaces, the value.
        let value_start = skip_space(bytes, skip_space(bytes, key_end) + 1);
        let value_end = value_end(bytes, value_start);
        at = skip_space(bytes, value_end);
        let comma_end = (bytes.get(at) == Some(&b',')).then_some(at + 1);
        members.push(Member { key, value_start, value_end, comma_end });
        if let Some(end) = comma_end {
            at = skip_space(bytes, end);
        }
    }
    let mut found = members.iter().enumerate().filter(|(_, m)| m.key == "statusLine").map(|(i, _)| i);
    let status = found.next();
    if found.next().is_some() {
        return Err(SetupError::Duplicate);
    }
    Ok(Doc { text, root, open, members, status })
}

fn skip_space(bytes: &[u8], mut at: usize) -> usize {
    while matches!(bytes.get(at), Some(b' ' | b'\t' | b'\r' | b'\n')) {
        at += 1;
    }
    at
}

/// `at` is the opening quote; returns the position behind the closing one.
fn string_end(bytes: &[u8], mut at: usize) -> usize {
    at += 1;
    while at < bytes.len() && bytes[at] != b'"' {
        at += if bytes[at] == b'\\' { 2 } else { 1 };
    }
    at + 1
}

/// Position behind the value that starts at `at`.
fn value_end(bytes: &[u8], mut at: usize) -> usize {
    let mut depth = 0usize;
    while at < bytes.len() {
        match bytes[at] {
            b'"' => {
                at = string_end(bytes, at);
                if depth == 0 {
                    return at;
                }
                continue;
            }
            b'{' | b'[' => depth += 1,
            // At depth 0 this closes the surrounding object: a number or word ended before it.
            b'}' | b']' if depth == 0 => return at,
            b'}' | b']' => {
                depth -= 1;
                if depth == 0 {
                    return at + 1;
                }
            }
            b',' | b' ' | b'\t' | b'\r' | b'\n' if depth == 0 => return at,
            _ => {}
        }
        at += 1;
    }
    at
}

/// Last line of defence: the edited text must mean exactly the old content plus or minus our entry.
fn check_edit(text: &str, expected: &serde_json::Map<String, serde_json::Value>) -> Result<(), SetupError> {
    match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(json_body(text)) {
        Ok(got) if got == *expected => Ok(()),
        _ => Err(SetupError::Invalid),
    }
}

/// Backs up and replaces the file, provided it still holds `expected` (`None`: still does not exist).
fn replace(path: &Path, expected: Option<&[u8]>, new: &[u8], now: i64) -> Result<(), SetupError> {
    replace_hooked(path, expected, new, now, &mut || {})
}

/// [`replace`] with a hook in front of every rename attempt, so a test can act as a second writer.
///
/// The file is compared again right before each attempt. Windows offers no compare-and-rename, so
/// two saves can still be lost: one that replaces or rewrites the file between that read and the
/// rename, and one by a writer that already holds `settings.json` open before the read and writes
/// after the rename, since it then writes into the replaced file. Without an existing file neither
/// applies: the rename never replaces.
fn replace_hooked(
    path: &Path,
    expected: Option<&[u8]>,
    new: &[u8],
    now: i64,
    before_attempt: &mut dyn FnMut(),
) -> Result<(), SetupError> {
    let unchanged = || {
        if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(SetupError::Link);
        }
        match retry_transient(|| fs::read(path)) {
            Ok(now_there) if expected == Some(now_there.as_slice()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound && expected.is_none() => Ok(()),
            Ok(_) => Err(SetupError::Changed),
            Err(e) if e.kind() == ErrorKind::NotFound => Err(SetupError::Changed),
            Err(e) => Err(SetupError::Read(e.kind())),
        }
    };
    unchanged()?;
    if let Some(old) = expected {
        backup(path, old, now).map_err(|e| SetupError::Backup(e.kind()))?;
    }
    let write_error = |e: io::Error| SetupError::Write(e.kind());
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(write_error)?;
    }
    // A name of its own: `settings.json.tmp` may belong to someone else.
    let (tmp, mut file) = create_unique_tmp(path).map_err(write_error)?;
    let written = file.write_all(new).and_then(|()| file.sync_all());
    drop(file);
    let mut refused = None;
    let result = written.and_then(|()| {
        retry_transient(|| {
            before_attempt();
            if let Err(e) = unchanged() {
                refused = Some(e);
                return Err(io::Error::other("refused"));
            }
            match expected {
                Some(_) => fs::rename(&tmp, path),
                None => rename_new(&tmp, path),
            }
        })
    });
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|e| match refused {
        Some(refused) => refused,
        None if expected.is_none() && e.kind() == ErrorKind::AlreadyExists => SetupError::Changed,
        None => write_error(e),
    })
}

/// Writes `<file>.cu-<now>.bak` beside the file. An existing backup is never overwritten: a second
/// change within the same second gets a numbered name.
fn backup(path: &Path, bytes: &[u8], now: i64) -> io::Result<()> {
    let mut number = 0;
    loop {
        let mut name = path.as_os_str().to_owned();
        name.push(if number == 0 { format!(".cu-{now}.bak") } else { format!(".cu-{now}-{number}.bak") });
        let name = PathBuf::from(name);
        match fs::OpenOptions::new().write(true).create_new(true).open(&name) {
            Ok(mut file) => {
                let written = file.write_all(bytes).and_then(|()| file.sync_all());
                if written.is_err() {
                    drop(file);
                    let _ = fs::remove_file(&name);
                }
                return written;
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists && number < 100 => number += 1,
            Err(e) => return Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashMap};
    use std::ffi::OsString;
    use tempfile::{TempDir, tempdir};

    const NOW: i64 = 1_794_000_000;
    const BRIDGE: &str = r"C:\Users\A B\App\cerberus-usage-statusline.exe";
    const DATA: &str = r"C:\Users\A B\App\config";
    const VALUE: &str = r#"{"type":"command","command":"\"C:/Users/A B/App/cerberus-usage-statusline.exe\" --data-dir \"C:/Users/A B/App/config\""}"#;

    /// Hooks, permissions, nested arrays, and strings that look like structure.
    const FIXTURE: &str = r#"{
  "model": "opus",
  "env": { "NOTE": "a } ] , \" \"statusLine\": { [ \\" },
  "permissions": {
    "allow": ["Bash(npm run *)", "Read(~/**)"],
    "deny": [],
    "nested": [[1, 2.5, -3e2], [{ "a": [true, false, null] }]]
  },
  "hooks": {
    "PostToolUse": [
      { "matcher": "Edit|Write", "hooks": [ { "type": "command", "command": "echo \"}{\" ü" } ] }
    ]
  }
}
"#;

    fn crlf() -> String {
        FIXTURE.replace('\n', "\r\n")
    }

    fn fixtures() -> Vec<(&'static str, String)> {
        vec![
            ("lf", FIXTURE.to_string()),
            ("crlf", crlf()),
            ("bom", format!("\u{feff}{}", crlf())),
            ("tabs", FIXTURE.replace("  ", "\t")),
            ("compact", r#"{"a":1,"b":[{}]}"#.to_string()),
            ("empty", "{}".to_string()),
            ("empty lines", "{\r\n}\r\n".to_string()),
            ("padded", " \n { } \n\n".to_string()),
        ]
    }

    fn setup(text: &[u8]) -> (TempDir, PathBuf) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, text).unwrap();
        (dir, path)
    }

    /// Every file of the folder with its bytes.
    fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap())
            .map(|e| (e.file_name().to_string_lossy().into_owned(), fs::read(e.path()).unwrap()))
            .collect()
    }

    fn do_install(path: &Path) -> Result<InstallOutcome, SetupError> {
        install(path, Path::new(BRIDGE), Path::new(DATA), NOW)
    }

    fn do_remove(path: &Path) -> Result<RemoveOutcome, SetupError> {
        remove(path, Path::new(BRIDGE), NOW + 1)
    }

    fn state(path: &Path) -> StatusLineState {
        inspect(path, Path::new(BRIDGE))
    }

    fn json(path: &Path) -> serde_json::Value {
        let text = fs::read_to_string(path).unwrap();
        serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap()
    }

    fn assert_ours(path: &Path) {
        let value: serde_json::Value = serde_json::from_str(VALUE).unwrap();
        assert_eq!(json(path)["statusLine"], value);
        assert_eq!(state(path), StatusLineState::Ours);
    }

    #[test]
    fn install_into_empty_object_free_and_missing_file() {
        let (_dir, path) = setup(b"{}");
        assert_eq!(state(&path), StatusLineState::Free);
        assert_eq!(do_install(&path).unwrap(), InstallOutcome::Installed);
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{{\n  \"statusLine\": {VALUE}}}"));
        assert_ours(&path);

        let (_dir, path) = setup(FIXTURE.as_bytes());
        assert_eq!(state(&path), StatusLineState::Free);
        assert_eq!(do_install(&path).unwrap(), InstallOutcome::Installed);
        assert_ours(&path);

        let dir = tempdir().unwrap();
        let path = dir.path().join(".claude").join("settings.json");
        assert_eq!(state(&path), StatusLineState::NoSettingsFile);
        assert_eq!(do_install(&path).unwrap(), InstallOutcome::Installed);
        assert_eq!(fs::read_to_string(&path).unwrap(), format!("{{\n  \"statusLine\": {VALUE}\n}}\n"));
        assert_ours(&path);
        // Nothing existed, so there is nothing to back up.
        assert_eq!(snapshot(path.parent().unwrap()).len(), 1);
        assert_eq!(do_remove(&path).unwrap(), RemoveOutcome::Removed);
        assert_eq!(fs::read_to_string(&path).unwrap(), "{\n}\n");
    }

    #[test]
    fn install_then_remove_restores_identical_bytes() {
        for (name, text) in fixtures() {
            let (_dir, path) = setup(text.as_bytes());
            assert_eq!(do_install(&path).unwrap(), InstallOutcome::Installed, "{name}");
            assert_ours(&path);
            assert_eq!(do_remove(&path).unwrap(), RemoveOutcome::Removed, "{name}");
            assert_eq!(fs::read(&path).unwrap(), text.as_bytes(), "{name}");
            assert_eq!(state(&path), StatusLineState::Free, "{name}");
        }
    }

    #[test]
    fn install_keeps_everything_else_byte_for_byte() {
        for (name, text) in fixtures() {
            let (_dir, path) = setup(text.as_bytes());
            do_install(&path).unwrap();
            let after = fs::read_to_string(&path).unwrap();
            let open = text.find('{').unwrap() + 1;
            let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
            let empty = text[open..].trim_start().starts_with('}');
            let inserted = format!("{nl}  \"statusLine\": {VALUE}{}", if empty { "" } else { "," });
            assert_eq!(after, format!("{}{inserted}{}", &text[..open], &text[open..]), "{name}");
        }
    }

    /// The user or Claude Code may rewrite the file and move our entry.
    #[test]
    fn remove_works_wherever_the_entry_sits() {
        let cases = [
            (format!("{{\n  \"a\": 1,\n  \"statusLine\": {VALUE},\n  \"b\": 2\n}}\n"), "{\n  \"a\": 1,\n  \"b\": 2\n}\n"),
            (format!("{{\n  \"a\": 1,\n  \"statusLine\": {VALUE}\n}}\n"), "{\n  \"a\": 1\n}\n"),
            (format!("{{\"statusLine\":{VALUE},\"b\":2}}"), "{\"b\":2}"),
            (format!("{{\r\n  \"statusLine\" : {VALUE}\r\n}}"), "{\r\n}"),
            // The key written with an escape is the same key.
            (format!("{{\"a\":1,\"status\\u004cine\":{VALUE}}}"), "{\"a\":1}"),
        ];
        for (before, after) in cases {
            let (_dir, path) = setup(before.as_bytes());
            assert_eq!(do_remove(&path).unwrap(), RemoveOutcome::Removed, "{before}");
            assert_eq!(fs::read_to_string(&path).unwrap(), after, "{before}");
        }
    }

    #[test]
    fn foreign_statusline_is_not_touched() {
        let cases = [
            (r#"{"statusLine":{"type":"command","command":"~/.claude/line.sh"}}"#, "~/.claude/line.sh"),
            // Our exe only as an argument or unquoted prefix of someone else's command.
            (
                r#"{"statusLine":{"type":"command","command":"wrap \"C:/Users/A B/App/cerberus-usage-statusline.exe\""}}"#,
                r#"wrap "C:/Users/A B/App/cerberus-usage-statusline.exe""#,
            ),
            (
                r#"{"statusLine":{"type":"command","command":"\"C:/Other/cerberus-usage-statusline.exe\""}}"#,
                r#""C:/Other/cerberus-usage-statusline.exe""#,
            ),
            (r#"{"statusLine":null}"#, ""),
            (r#"{"statusLine":"text"}"#, ""),
            (r#"{"statusLine":{"type":"command"}}"#, ""),
        ];
        for (text, command) in cases {
            let (dir, path) = setup(text.as_bytes());
            let before = snapshot(dir.path());
            let foreign = command.to_string();
            assert_eq!(state(&path), StatusLineState::Foreign { command: foreign.clone() }, "{text}");
            assert_eq!(do_install(&path).unwrap(), InstallOutcome::Foreign { command: foreign }, "{text}");
            assert_eq!(do_remove(&path).unwrap(), RemoveOutcome::NotOurs, "{text}");
            assert_eq!(snapshot(dir.path()), before, "{text}");
        }
    }

    #[test]
    fn own_statusline_install_is_idempotent() {
        let (dir, path) = setup(FIXTURE.as_bytes());
        do_install(&path).unwrap();
        let before = snapshot(dir.path());
        assert_eq!(install(&path, Path::new(BRIDGE), Path::new(DATA), NOW + 50).unwrap(), InstallOutcome::AlreadyOurs);
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn remove_refuses_foreign_and_missing() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert_eq!(do_remove(&path).unwrap(), RemoveOutcome::NothingToRemove);
        assert!(snapshot(dir.path()).is_empty());

        let (dir, path) = setup(FIXTURE.as_bytes());
        let before = snapshot(dir.path());
        assert_eq!(do_remove(&path).unwrap(), RemoveOutcome::NothingToRemove);
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn invalid_json_top_level_array_and_duplicate_key_refuse() {
        let deep = format!("{{\"a\":{}{}}}", "[".repeat(2000), "]".repeat(2000));
        let utf16: Vec<u8> = "\u{feff}{}".encode_utf16().flat_map(u16::to_le_bytes).collect();
        let duplicate = format!(r#"{{"statusLine":{VALUE},"a":1,"statusLine":{VALUE}}}"#);
        let escaped = r#"{"statusLine":1,"status\u004cine":2}"#;
        let cases: Vec<(&[u8], SetupError)> = vec![
            (b"", SetupError::Invalid),
            (b"   \n", SetupError::Invalid),
            (b"{", SetupError::Invalid),
            (b"{\"a\":1,}", SetupError::Invalid),
            (b"// note\n{}", SetupError::Invalid),
            (b"{} {}", SetupError::Invalid),
            (b"[]", SetupError::Invalid),
            (br#"[{"statusLine":1}]"#, SetupError::Invalid),
            (b"\"text\"", SetupError::Invalid),
            (b"null", SetupError::Invalid),
            (b"{\"a\":\"\xff\"}", SetupError::Invalid),
            (b"\xef\xbb\xbf\xef\xbb\xbf{}", SetupError::Invalid),
            (&utf16, SetupError::Invalid),
            (deep.as_bytes(), SetupError::Invalid),
            (duplicate.as_bytes(), SetupError::Duplicate),
            (escaped.as_bytes(), SetupError::Duplicate),
        ];
        for (text, error) in cases {
            let (dir, path) = setup(text);
            let before = snapshot(dir.path());
            let shown = String::from_utf8_lossy(text);
            assert_eq!(state(&path), StatusLineState::Unreadable, "{shown}");
            assert_eq!(do_install(&path), Err(error), "{shown}");
            assert_eq!(do_remove(&path), Err(error), "{shown}");
            assert_eq!(snapshot(dir.path()), before, "{shown}");
        }
    }

    #[test]
    fn a_directory_in_place_of_the_file_is_an_error() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::create_dir(&path).unwrap();
        assert_eq!(state(&path), StatusLineState::Unreadable);
        assert!(matches!(do_install(&path), Err(SetupError::Read(_))));
        assert!(matches!(do_remove(&path), Err(SetupError::Read(_))));
        assert!(path.is_dir());
    }

    #[test]
    fn backup_written_before_change_and_equals_original() {
        let original = format!("\u{feff}{}", crlf());
        let (dir, path) = setup(original.as_bytes());
        do_install(&path).unwrap();
        let installed = fs::read(&path).unwrap();
        let first = dir.path().join(format!("settings.json.cu-{NOW}.bak"));
        assert_eq!(fs::read(&first).unwrap(), original.as_bytes());
        assert_eq!(snapshot(dir.path()).len(), 2);
        // The same second again: the first backup is never overwritten.
        remove(&path, Path::new(BRIDGE), NOW).unwrap();
        assert_eq!(fs::read(&first).unwrap(), original.as_bytes());
        assert_eq!(fs::read(dir.path().join(format!("settings.json.cu-{NOW}-1.bak"))).unwrap(), installed);
        assert_eq!(snapshot(dir.path()).len(), 3);
    }

    #[test]
    fn failed_write_leaves_original_and_no_tmp() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let (dir, path) = setup(FIXTURE.as_bytes());
        // Readable, but it cannot be replaced while this handle is open.
        let held = fs::OpenOptions::new().read(true).share_mode(FILE_SHARE_READ).open(&path).unwrap();
        assert!(matches!(do_install(&path), Err(SetupError::Write(_))));
        drop(held);
        assert_eq!(fs::read(&path).unwrap(), FIXTURE.as_bytes());
        assert!(!has_tmp(dir.path()));
    }

    /// Needs the right to create symlinks (developer mode); without it there is nothing to test.
    #[test]
    fn a_symlinked_settings_file_is_not_replaced() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("dotfiles.json");
        fs::write(&target, FIXTURE).unwrap();
        let path = dir.path().join("settings.json");
        if std::os::windows::fs::symlink_file(&target, &path).is_err() {
            eprintln!("skipped: no right to create symlinks");
            return;
        }
        assert_eq!(do_install(&path), Err(SetupError::Link));
        assert!(fs::symlink_metadata(&path).unwrap().file_type().is_symlink());
        assert_eq!(fs::read(&target).unwrap(), FIXTURE.as_bytes());
    }

    #[test]
    fn a_change_between_read_and_write_is_not_overwritten() {
        let (dir, path) = setup(b"{\"a\":2}");
        assert_eq!(replace(&path, Some(b"{\"a\":1}"), b"{}", NOW), Err(SetupError::Changed));
        assert_eq!(replace(&path, None, b"{}", NOW), Err(SetupError::Changed));
        assert_eq!(fs::read(&path).unwrap(), b"{\"a\":2}");
        assert!(!has_tmp(dir.path()));
    }

    /// The other writer is quicker than the rename: its save stays, ours is given up.
    #[test]
    fn a_save_right_before_the_rename_is_not_overwritten() {
        for expected in [Some(&b"{\"a\":1}"[..]), None] {
            let dir = tempdir().unwrap();
            let path = dir.path().join("settings.json");
            if let Some(old) = expected {
                fs::write(&path, old).unwrap();
            }
            let got = replace_hooked(&path, expected, b"{}", NOW, &mut || fs::write(&path, b"theirs").unwrap());
            assert_eq!(got, Err(SetupError::Changed), "{expected:?}");
            assert_eq!(fs::read(&path).unwrap(), b"theirs", "{expected:?}");
            assert!(!has_tmp(dir.path()), "{expected:?}");
        }
    }

    #[test]
    fn a_save_between_two_rename_attempts_is_not_overwritten() {
        use std::os::windows::fs::OpenOptionsExt;
        let (dir, path) = setup(b"{\"a\":1}");
        // Without delete sharing the rename is refused and tried again.
        let mut held = fs::OpenOptions::new().write(true).share_mode(1 | 2).open(&path).unwrap();
        let mut attempts = 0;
        let got = replace_hooked(&path, Some(b"{\"a\":1}"), b"{}", NOW, &mut || {
            attempts += 1;
            if attempts == 2 {
                held.write_all(b"{\"a\":2}").unwrap();
            }
        });
        drop(held);
        assert_eq!((got, attempts), (Err(SetupError::Changed), 2));
        assert_eq!(fs::read(&path).unwrap(), b"{\"a\":2}");
        assert!(!has_tmp(dir.path()));
    }

    fn has_tmp(dir: &Path) -> bool {
        snapshot_names(dir).iter().any(|n| n.ends_with(".tmp"))
    }

    fn snapshot_names(dir: &Path) -> Vec<String> {
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn a_foreign_tmp_beside_the_settings_is_left_alone() {
        let (dir, path) = setup(FIXTURE.as_bytes());
        fs::write(dir.path().join("settings.json.tmp"), b"someone else's").unwrap();
        do_install(&path).unwrap();
        assert_eq!(fs::read(dir.path().join("settings.json.tmp")).unwrap(), b"someone else's");
        do_remove(&path).unwrap();
        assert_eq!(fs::read(dir.path().join("settings.json.tmp")).unwrap(), b"someone else's");
    }

    #[test]
    fn an_entry_with_user_additions_is_not_removed() {
        let ours = command_line(Path::new(BRIDGE), Path::new(DATA));
        let entry = |command: String| serde_json::json!({ "type": "command", "command": command });
        let mut padded = entry(ours.clone());
        padded["padding"] = 0.into();
        let cases = vec![
            padded.to_string(),
            entry(format!("{ours} | tee x")).to_string(),
            entry(format!("{ours} --extra")).to_string(),
            entry(format!("{ours} ")).to_string(),
            entry(r#""C:/Users/A B/App/cerberus-usage-statusline.exe""#.into()).to_string(),
            entry(ours.replace("config\"", "config\" \"x\"")).to_string(),
            entry(ours.replace("App/config", "$(evil)")).to_string(),
            serde_json::json!({ "command": ours }).to_string(),
            serde_json::json!({ "type": "other", "command": ours }).to_string(),
            format!(r#"{{"type":"command","command":"x | y","command":{}}}"#, serde_json::Value::from(ours.clone())),
        ];
        for value in cases {
            let (dir, path) = setup(format!("{{\"statusLine\":{value},\"b\":1}}").as_bytes());
            let before = snapshot(dir.path());
            assert_eq!(state(&path), StatusLineState::Edited, "{value}");
            assert_eq!(do_remove(&path).unwrap(), RemoveOutcome::Edited, "{value}");
            assert_eq!(do_install(&path).unwrap(), InstallOutcome::AlreadyOurs, "{value}");
            assert_eq!(snapshot(dir.path()), before, "{value}");
        }
    }

    /// Claude Code or an editor may lay the entry out anew without changing what it says.
    #[test]
    fn a_reformatted_entry_with_another_data_dir_is_still_removed() {
        for command in [
            r#""C:\Users\A B\App\cerberus-usage-statusline.exe" --data-dir "D:\elsewhere\""#,
            r#""c:/users/a b/APP/Cerberus-Usage-Statusline.EXE" --DATA-DIR "C:/x""#,
        ] {
            let entry = serde_json::json!({ "statusLine": { "command": command, "type": "command" } });
            let (_dir, path) = setup(serde_json::to_string_pretty(&entry).unwrap().as_bytes());
            assert_eq!(state(&path), StatusLineState::Ours, "{command}");
            assert_eq!(do_remove(&path).unwrap(), RemoveOutcome::Removed, "{command}");
            assert_eq!(state(&path), StatusLineState::Free, "{command}");
        }
    }

    #[test]
    fn command_line_uses_forward_slashes_and_quotes_spaces() {
        assert_eq!(
            command_line(Path::new(BRIDGE), Path::new(DATA)),
            r#""C:/Users/A B/App/cerberus-usage-statusline.exe" --data-dir "C:/Users/A B/App/config""#
        );
    }

    #[test]
    fn paths_that_a_shell_would_change_are_refused() {
        let (dir, path) = setup(b"{}");
        let before = snapshot(dir.path());
        for bad in [r"C:\$x\a.exe", r"C:\`x`\a.exe", "C:\\a\"b\\a.exe", "C:\\a\nb\\a.exe", r"rel\a.exe"] {
            let bad = Path::new(bad);
            assert_eq!(install(&path, bad, Path::new(DATA), NOW), Err(SetupError::UnsafePath), "{bad:?}");
            assert_eq!(install(&path, Path::new(BRIDGE), bad, NOW), Err(SetupError::UnsafePath), "{bad:?}");
        }
        assert_eq!(snapshot(dir.path()), before);
    }

    #[test]
    fn inspect_tells_other_shapes_of_our_command_apart() {
        let found = |command: &str| {
            let text = serde_json::json!({ "statusLine": { "type": "command", "command": command } }).to_string();
            let (_dir, path) = setup(text.as_bytes());
            state(&path)
        };
        let exact = r#""C:\Users\A B\App\cerberus-usage-statusline.exe" --data-dir "C:\x""#;
        assert_eq!(found(exact), StatusLineState::Ours);
        for command in [
            r#""c:/users/a b/APP/Cerberus-Usage-Statusline.EXE""#,
            r#"  "C:/Users/A B\App/cerberus-usage-statusline.exe" --data-dir x"#,
        ] {
            // Recognised as this app's, but not what install writes.
            assert_eq!(found(command), StatusLineState::Edited, "{command}");
        }
    }

    #[test]
    fn only_our_entry_with_another_command_is_outdated() {
        let outdated = |command: &str| {
            let text = serde_json::json!({ "statusLine": { "type": "command", "command": command } });
            let (_dir, path) = setup(text.to_string().as_bytes());
            is_outdated(&path, Path::new(BRIDGE), Path::new(DATA))
        };
        let current = command_line(Path::new(BRIDGE), Path::new(DATA));
        assert!(!outdated(&current));
        assert!(!outdated(&current.to_uppercase()));
        assert!(!outdated(&current.replace('/', "\\")));
        assert!(outdated(&current.replace("App/config", "Old/config")), "stale data folder");
        assert!(outdated(r#""C:/Users/A B/App/cerberus-usage-statusline.exe""#), "no data folder");
        assert!(!outdated("~/.claude/line.sh"), "someone else's entry");
        let (_dir, path) = setup(b"{}");
        assert!(!is_outdated(&path, Path::new(BRIDGE), Path::new(DATA)));
    }

    #[test]
    fn manual_call_needs_the_bridge_and_safe_paths() {
        let dir = tempdir().unwrap();
        let (bridge, data) = (dir.path().join(BRIDGE_EXE), dir.path().join("config"));
        assert_eq!(manual_call(&bridge, &data), None, "no bridge exe");
        fs::write(&bridge, b"exe").unwrap();
        assert_eq!(manual_call(&bridge, &data), Some(command_line(&bridge, &data)));
        assert_eq!(manual_call(&bridge, &dir.path().join("a$b")), None, "unsafe path");
    }

    #[test]
    fn nested_statusline_key_is_not_top_level() {
        let text = format!("{{\n  \"a\": {{ \"statusLine\": {VALUE} }},\n  \"b\": [{{ \"statusLine\": 1 }}]\n}}");
        let (dir, path) = setup(text.as_bytes());
        assert_eq!(state(&path), StatusLineState::Free);
        let before = snapshot(dir.path());
        assert_eq!(do_remove(&path).unwrap(), RemoveOutcome::NothingToRemove);
        assert_eq!(snapshot(dir.path()), before);
        do_install(&path).unwrap();
        assert_ours(&path);
        do_remove(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn claude_paths_honours_claude_config_dir() {
        fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<OsString> {
            let map: HashMap<String, OsString> = pairs.iter().map(|(k, v)| (k.to_string(), OsString::from(v))).collect();
            move |k| map.get(k).cloned()
        }
        let got = claude_paths(&env_of(&[("CLAUDE_CONFIG_DIR", r"D:\claude"), ("USERPROFILE", r"C:\Users\x")])).unwrap();
        assert_eq!(got.settings, PathBuf::from(r"D:\claude\settings.json"));
        assert_eq!(got.credentials, PathBuf::from(r"D:\claude\.credentials.json"));
        let got = claude_paths(&env_of(&[("CLAUDE_CONFIG_DIR", "rel"), ("USERPROFILE", r"C:\Users\x")])).unwrap();
        assert_eq!(got.settings, PathBuf::from(r"C:\Users\x\.claude\settings.json"));
        assert_eq!(got.credentials, PathBuf::from(r"C:\Users\x\.claude\.credentials.json"));
        assert_eq!(claude_paths(&env_of(&[])), None);
        assert_eq!(claude_paths(&env_of(&[("USERPROFILE", "rel")])), None);
    }
}
