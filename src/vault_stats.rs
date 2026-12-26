//! Which vault a working folder belongs to, and the usage and processes per vault. Pure logic: it
//! compares path text and never touches the file system.

use std::path::PathBuf;

use crate::vaults::same_path;
use crate::report::{Bucket, Report};

/// Usage and Claude processes of one vault, or of everything outside all vaults.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Row {
    pub today: Bucket,
    pub month: Bucket,
    pub processes: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rows {
    /// Same order as the vaults that were passed in.
    pub vaults: Vec<Row>,
    /// Folders outside every vault and unknown folders, so that all rows add up to the totals.
    pub other: Row,
}

/// The vault that holds `cwd`: the longest one that is the folder itself or one of its parents.
pub fn vault_for(cwd: &str, vaults: &[PathBuf]) -> Option<usize> {
    let texts: Vec<_> = vaults.iter().map(|v| v.to_string_lossy()).collect();
    let mut folder = cwd.trim_end_matches(['/', '\\']);
    while !folder.is_empty() {
        if let Some(found) = texts.iter().position(|v| same_path(v, folder)) {
            return Some(found);
        }
        folder = folder.rfind(['/', '\\']).map_or("", |at| &folder[..at]);
    }
    None
}

pub fn rows(report: &Report, vaults: &[PathBuf], cli_folders: &[Option<PathBuf>]) -> Rows {
    let mut rows = Rows { vaults: vec![Row::default(); vaults.len()], other: Row::default() };
    let at = |rows: &mut Rows, cwd: Option<&str>| match cwd.and_then(|c| vault_for(c, vaults)) {
        Some(i) => i,
        None => rows.vaults.len(),
    };
    fn row(rows: &mut Rows, i: usize) -> &mut Row {
        match rows.vaults.get_mut(i) {
            Some(row) => row,
            None => &mut rows.other,
        }
    }
    for (cwd, bucket) in &report.today_by_cwd {
        let i = at(&mut rows, cwd.as_deref());
        row(&mut rows, i).today.merge(bucket);
    }
    for (cwd, bucket) in &report.month_by_cwd {
        let i = at(&mut rows, cwd.as_deref());
        row(&mut rows, i).month.merge(bucket);
    }
    for folder in cli_folders {
        let text = folder.as_ref().map(|f| f.to_string_lossy());
        let i = at(&mut rows, text.as_deref());
        row(&mut rows, i).processes += 1;
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::log_scan::{ScanState, UsageRecord};
    use crate::pricing::PriceTable;
    use chrono::{FixedOffset, TimeZone};

    fn vaults() -> Vec<PathBuf> {
        vec![PathBuf::from(r"C:\V\Shop"), PathBuf::from(r"C:\V\Shop-EU")]
    }

    #[test]
    fn folders_match_whole_names_only() {
        let v = vaults();
        assert_eq!(vault_for(r"c:/v/shop/sub", &v), Some(0));
        assert_eq!(vault_for(r"C:\V\Shop\", &v), Some(0));
        assert_eq!(vault_for(r"C:\V\Shop-EU", &v), Some(1));
        assert_eq!(vault_for(r"C:\V\Shopping", &v), None);
        assert_eq!(vault_for(r"C:\V", &v), None);
        assert_eq!(vault_for("", &v), None);
    }

    #[test]
    fn the_longest_vault_wins() {
        let v = vec![PathBuf::from(r"C:\V"), PathBuf::from(r"C:\V\Shop")];
        assert_eq!(vault_for(r"C:\V\Shop\notes", &v), Some(1));
        assert_eq!(vault_for(r"C:\V\other", &v), Some(0));
    }

    fn record(id: &str, ts: &str, cwd: Option<&str>, input: u64) -> UsageRecord {
        UsageRecord {
            message_id: id.into(),
            ts: ts.parse().unwrap(),
            model: "claude-sonnet-5".into(),
            project: "p".into(),
            cwd: cwd.map(str::to_string),
            session: "s".into(),
            is_subagent: false,
            input,
            cache_read: 0,
            cache_5m: 0,
            cache_1h: 0,
            output: 0,
            speed: None,
            geo: None,
            entrypoint: None,
        }
    }

    #[test]
    fn rows_add_up_to_the_totals() {
        let mut state = ScanState::default();
        for r in [
            record("a", "2026-12-26T08:00:00Z", Some(r"C:\V\Shop"), 100),
            record("b", "2026-12-26T09:00:00Z", Some(r"c:\v\shop\x"), 10),
            record("c", "2026-12-02T09:00:00Z", Some(r"C:\V\Shop-EU"), 1),
            record("d", "2026-12-26T09:00:00Z", Some(r"D:\elsewhere"), 1000),
            record("e", "2026-12-26T09:00:00Z", None, 7),
        ] {
            state.records.insert(r.message_id.clone(), r);
        }
        let now = FixedOffset::east_opt(3600).unwrap().with_ymd_and_hms(2026, 12, 26, 12, 0, 0).unwrap();
        let report = crate::report::build(&state, &PriceTable::embedded(), now);
        let processes = [Some(PathBuf::from(r"C:\V\Shop")), Some(PathBuf::from(r"D:\x")), None];

        let rows = rows(&report, &vaults(), &processes);

        assert_eq!(rows.vaults.len(), 2);
        assert_eq!((rows.vaults[0].today.input, rows.vaults[0].month.input, rows.vaults[0].processes), (110, 110, 1));
        assert_eq!((rows.vaults[1].today.input, rows.vaults[1].month.input, rows.vaults[1].processes), (0, 1, 0));
        assert_eq!((rows.other.today.input, rows.other.month.input, rows.other.processes), (1007, 1007, 2));
        let mut today = Bucket::default();
        let mut month = Bucket::default();
        for row in rows.vaults.iter().chain([&rows.other]) {
            today.merge(&row.today);
            month.merge(&row.month);
        }
        assert_eq!(today, report.today);
        assert_eq!(month, report.month);
    }
}
