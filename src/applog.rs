//! `app.log`: what the app did, for finding out why something looks the way it does. Every line is
//! built from the app's own enum names and numbers, so no key, token, path or server text can get
//! into it. Only changes are written, and the file stays small. Best effort: errors are ignored.

use std::fmt::Debug;
use std::path::PathBuf;

use chrono::Local;

/// When the file grows beyond this it is started afresh.
const MAX_LOG_BYTES: u64 = 256 * 1024;
pub const FILE: &str = "app.log";

/// Writes nothing until it has a path (tests, and the app before it is really started).
#[derive(Default)]
pub struct AppLog {
    path: Option<PathBuf>,
    last_status: String,
    last_usage: String,
}

/// The name of an enum value without whatever it carries.
fn name(value: &impl Debug) -> String {
    format!("{value:?}").chars().take_while(|c| c.is_ascii_alphanumeric()).collect()
}

impl AppLog {
    pub fn new(path: PathBuf) -> Self {
        Self { path: Some(path), ..Self::default() }
    }

    fn write(&self, line: &str) {
        let Some(path) = &self.path else { return };
        let entry = format!("{} {line}\n", Local::now().format("%Y-%m-%d %H:%M:%S"));
        let _ = crate::crash::append_capped(path, &entry, MAX_LOG_BYTES);
    }

    pub fn started(&mut self, version: &'static str) {
        self.write(&format!("start version={version}"));
    }

    /// Called every frame; writes when something changed.
    pub fn status(&mut self, mode: impl Debug, detected: bool, mixed: bool, asking: bool, readable: bool) {
        if self.path.is_none() {
            return;
        }
        let line = format!(
            "status mode={} detected={detected} mixed={mixed} usage_request={asking} settings_readable={readable}",
            name(&mode)
        );
        if line != self.last_status {
            self.write(&line);
            self.last_status = line;
        }
    }

    /// The result of a usage request.
    pub fn usage(&mut self, result: impl Debug) {
        let line = format!("usage result={}", name(&result));
        if line != self.last_usage {
            self.write(&line);
            self.last_usage = line;
        }
    }

    /// A start that failed before it began: only the fact, the error text may name a path.
    pub fn key_store_failed(&mut self) {
        self.write("launch key_store_error");
    }

    pub fn launch(&mut self, mode: impl Debug, result: &impl Debug) {
        self.write(&format!("launch mode={} result={}", name(&mode), name(result)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::Mode;
    use crate::limits_api::ApiState;
    use crate::view::ModeDisplay;

    fn lines(dir: &std::path::Path) -> Vec<String> {
        let text = std::fs::read_to_string(dir.join(FILE)).unwrap_or_default();
        // Without date and time.
        text.lines().map(|l| l[20..].to_string()).collect()
    }

    #[test]
    fn only_changes_are_written() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = AppLog::new(dir.path().join(FILE));
        log.started("1.2.3");
        for _ in 0..3 {
            log.status(ModeDisplay::Max, true, false, true, true);
            log.usage(ApiState::Ok);
        }
        log.usage(ApiState::RateLimited);
        log.launch(Mode::ApiKey, &crate::launcher::LaunchOutcome::MissingKey);
        log.key_store_failed();
        assert_eq!(
            lines(dir.path()),
            [
                "start version=1.2.3",
                "status mode=Max detected=true mixed=false usage_request=true settings_readable=true",
                "usage result=Ok",
                "usage result=RateLimited",
                "launch mode=ApiKey result=MissingKey",
                "launch key_store_error",
            ]
        );
    }

    #[test]
    fn a_payload_never_reaches_the_file() {
        #[derive(Debug)]
        #[allow(dead_code)]
        enum Outcome {
            Failed(String),
            Broken { path: String },
        }
        let dir = tempfile::tempdir().unwrap();
        let mut log = AppLog::new(dir.path().join(FILE));
        log.launch(Mode::Max, &Outcome::Failed("sk-ant-SECRET".into()));
        log.launch(Mode::Max, &Outcome::Broken { path: "C:/Users/someone".into() });
        assert_eq!(lines(dir.path()), ["launch mode=Max result=Failed", "launch mode=Max result=Broken"]);
    }

    #[test]
    fn without_a_path_nothing_happens_and_a_big_file_starts_over() {
        AppLog::default().started("1");
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE), vec![b'x'; MAX_LOG_BYTES as usize + 1]).unwrap();
        AppLog::new(dir.path().join(FILE)).started("1");
        assert_eq!(lines(dir.path()), ["start version=1"]);
    }
}
