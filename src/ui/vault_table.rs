//! The overview below the cost cards: processes and usage per vault.

use eframe::egui::{self, Margin, RichText, Stroke, Vec2};

use super::details::{figure_value, token_summary};
use super::theme::palette::{LINE, MUTED, OK_GREEN, PANEL};
use crate::format::unpriced_text;
use crate::i18n::tr;
use crate::report::Bucket;
use crate::vault_stats::{Row, Rows};
use crate::vaults::Vault;

/// One line of the table.
pub struct Line {
    name: String,
    /// `None` for the line that collects everything outside the known vaults.
    path: Option<String>,
    open: bool,
    processes: usize,
    today: Bucket,
    month: Bucket,
}

/// The folder name of each vault; with its parent folder where two vaults share a name.
pub fn labels(vaults: &[Vault]) -> Vec<String> {
    let folder = |p: &std::path::Path| p.file_name().map(|n| n.to_string_lossy().into_owned());
    let names: Vec<String> = vaults.iter().map(|v| folder(&v.path).unwrap_or_else(|| v.id.clone())).collect();
    let lower: Vec<String> = names.iter().map(|n| n.to_lowercase()).collect();
    (vaults.iter().zip(&names).enumerate())
        .map(|(i, (v, name))| {
            let shared = lower.iter().filter(|n| **n == lower[i]).count() > 1;
            match v.path.parent().and_then(folder).filter(|_| shared) {
                Some(parent) => format!("{parent}\\{name}"),
                None => name.clone(),
            }
        })
        .collect()
}

/// Longest vault name shown in full; the path is in the tooltip.
const NAME_CHARS: usize = 24;

fn short_name(name: &str) -> String {
    if name.chars().count() > NAME_CHARS {
        name.chars().take(NAME_CHARS - 1).chain(['…']).collect()
    } else {
        name.to_string()
    }
}

/// The names of the vaults Obsidian has open right now, for one line on the start page.
pub fn open_names(vaults: &[Vault], running: bool) -> Vec<String> {
    let names = vaults.iter().zip(labels(vaults));
    names.filter(|(v, _)| running && v.open).map(|(_, name)| short_name(&name)).collect()
}

/// Empty below two vaults: the cards already say everything then. `rows` is in the order of `vaults`.
pub fn lines(vaults: &[Vault], running: bool, rows: Rows) -> Vec<Line> {
    if vaults.len() < 2 {
        return Vec::new();
    }
    let line = |name, path, open, row: Row| Line {
        name,
        path,
        open,
        processes: if running { row.processes } else { 0 },
        today: row.today,
        month: row.month,
    };
    let mut lines: Vec<Line> = (vaults.iter().zip(labels(vaults)).zip(rows.vaults))
        .map(|((v, name), row)| line(name, Some(crate::vaults::vault_key(v)), running && v.open, row))
        .collect();
    let other = line(tr("vault.table.other"), None, false, rows.other);
    if other.processes > 0 || other.today.requests > 0 || other.month.requests > 0 {
        lines.push(other);
    }
    lines
}

fn amount(ui: &mut egui::Ui, bucket: &Bucket) {
    let mut tip = token_summary(bucket);
    if let Some(unpriced) = unpriced_text(bucket.unpriced_requests) {
        tip = format!("{tip}\n{unpriced}");
    }
    ui.label(figure_value(bucket)).on_hover_text(tip);
}

pub fn draw(ui: &mut egui::Ui, lines: &[Line]) {
    if lines.is_empty() {
        return;
    }
    egui::Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(egui::CornerRadius::same(super::cockpit::CARD_RADIUS))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::Grid::new("vault-table").num_columns(4).spacing(Vec2::new(14.0, 4.0)).show(ui, |ui| {
                for key in ["vault.table.vault", "vault.table.claude", "cockpit.card.today", "cockpit.card.month"] {
                    ui.label(RichText::new(tr(key)).small().color(MUTED));
                }
                ui.end_row();
                for line in lines {
                    ui.horizontal(|ui| {
                        let name = ui.add(egui::Label::new(short_name(&line.name)).extend());
                        match &line.path {
                            Some(path) => name.on_hover_text(path),
                            None => name.on_hover_text(tr("vault.table.other_tip")),
                        };
                        if line.open {
                            ui.label(RichText::new(tr("vault.dialog.open")).small().color(OK_GREEN));
                        }
                    });
                    ui.label(if line.processes == 0 { "–".to_string() } else { line.processes.to_string() });
                    amount(ui, &line.today);
                    amount(ui, &line.month);
                    ui.end_row();
                }
            });
        });
}

#[cfg(test)]
mod tests {
    #[test]
    fn open_vaults_are_named_only_while_obsidian_runs() {
        let vault = |path: &str, open| Vault { id: path.into(), path: path.into(), last_opened: None, is_customer: false, open };
        let vaults = [vault(r"C:\v\Shop", true), vault(r"C:\v\Shop-EU", false)];
        assert_eq!(open_names(&vaults, true), ["Shop"]);
        assert!(open_names(&vaults, false).is_empty());
    }

    use std::path::PathBuf;

    use super::*;
    use crate::report::Bucket;
    use crate::vault_stats::{Row, Rows};

    fn vault(path: &str, open: bool) -> Vault {
        Vault { id: path.to_string(), path: PathBuf::from(path), last_opened: None, is_customer: false, open }
    }

    fn rows(vaults: usize) -> Rows {
        Rows { vaults: vec![Row::default(); vaults], other: Row::default() }
    }

    #[test]
    fn the_table_starts_at_two_vaults() {
        let one = [vault(r"C:\v\A", true)];
        assert!(lines(&one, true, rows(1)).is_empty());
        let two = [vault(r"C:\v\A", true), vault(r"C:\v\B", false)];
        assert_eq!(lines(&two, true, rows(2)).len(), 2);
    }

    #[test]
    fn open_and_processes_count_only_while_obsidian_runs() {
        let two = [vault(r"C:\v\A", true), vault(r"C:\v\B", false)];
        let mut counted = rows(2);
        counted.vaults[0].processes = 2;
        let running = lines(&two, true, counted.clone());
        assert!(running[0].open && !running[1].open);
        assert_eq!(running[0].processes, 2);
        let closed = lines(&two, false, counted);
        assert!(!closed[0].open);
        assert_eq!(closed[0].processes, 0);
    }

    #[test]
    fn other_folders_show_only_with_something_in_them() {
        let two = [vault(r"C:\v\A", false), vault(r"C:\v\B", false)];
        assert_eq!(lines(&two, false, rows(2)).len(), 2);
        let mut used = rows(2);
        used.other.month = Bucket { requests: 1, ..Bucket::default() };
        let shown = lines(&two, false, used);
        assert_eq!(shown.len(), 3);
        assert_eq!(shown[2].path, None);
        let mut busy = rows(2);
        busy.other.processes = 1;
        assert_eq!(lines(&two, true, busy).len(), 3);
    }

    #[test]
    fn equal_folder_names_are_told_apart_by_their_parent() {
        let vaults = [vault(r"C:\ebay\Vault", false), vault(r"C:\shop\vault", false), vault(r"C:\v\Other", false)];
        assert_eq!(labels(&vaults), vec![r"ebay\Vault", r"shop\vault", "Other"]);
    }

    #[test]
    fn only_very_long_names_are_shortened() {
        assert_eq!(short_name("Amazon"), "Amazon");
        assert_eq!(short_name("2026-Kundenablage-Versand"), "2026-Kundenablage-Versa…");
    }

    #[test]
    fn a_longer_name_below_a_short_one_stays_whole() {
        let two = [vault(r"C:\v\Shop", false), vault(r"C:\v\Amazon-Marketplace", false)];
        let shown = lines(&two, false, rows(2));
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut texts = Vec::new();
        for _ in 0..3 {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| draw(ui, &shown));
            out.textures_delta.clear();
            texts = out
                .shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if !t.galley.elided => Some(t.galley.text().to_string()),
                    _ => None,
                })
                .collect();
        }
        assert!(texts.iter().any(|t| t == "Amazon-Marketplace"), "{texts:?}");
    }

    #[test]
    fn the_table_draws_without_panicking() {
        let two = [vault(r"C:\v\A", true), vault(r"C:\v\B", false)];
        let mut used = rows(2);
        used.other.processes = 1;
        let shown = lines(&two, true, used);
        let ctx = egui::Context::default();
        crate::ui::theme::apply(&ctx);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            draw(ui, &shown);
            draw(ui, &[]);
        });
        out.textures_delta.clear();
    }
}
