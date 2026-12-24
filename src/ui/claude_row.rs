//! The "Claude Code" card: open it in a terminal, and update it when a newer version exists.

use std::sync::mpsc::Receiver;

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, vec2};

use super::theme::palette::{CYAN, LINE, MUTED, PANEL};
use crate::applog::AppLog;
use crate::claude_code::{Check, ClaudeCmd, ClaudeEvent, ClaudeHandle, ClaudeState};
use crate::i18n::{tr, tr_args};

/// What the card shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeView {
    pub update_label: String,
    /// Only then is the button active and filled.
    pub update_enabled: bool,
    pub terminal_enabled: bool,
    pub note: Option<String>,
}

pub fn claude_view(state: &ClaudeState, problem: Option<&str>) -> ClaudeView {
    let installed = state.installed.as_ref().map(ToString::to_string).unwrap_or_default();
    let update_label = match &state.check {
        _ if !state.present => tr("claude.unknown"),
        _ if state.updating => tr("claude.updating"),
        Check::Checking => tr("claude.checking"),
        Check::Off => tr("claude.off"),
        Check::Unknown(_) => tr("claude.unknown"),
        Check::Current => tr_args("claude.current", &[("version", &installed)]),
        Check::Available(latest) => {
            tr_args("claude.update_available", &[("from", &installed), ("to", &latest.to_string())])
        }
    };
    ClaudeView {
        update_label,
        update_enabled: state.present && !state.updating && matches!(state.check, Check::Available(_)),
        terminal_enabled: state.present,
        note: if state.present { problem.map(str::to_string) } else { Some(tr("claude.missing")) },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeClick {
    Terminal,
    Update,
}

pub fn claude_card_ui(ui: &mut egui::Ui, view: &ClaudeView) -> Option<ClaudeClick> {
    let mut clicked = None;
    egui::Frame::new()
        .fill(PANEL)
        .stroke(Stroke::new(1.0, LINE))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(tr("claude.title")).small().color(MUTED));
            ui.horizontal_wrapped(|ui| {
                let size = vec2(0.0, 30.0);
                let terminal = egui::Button::new(tr("claude.terminal")).min_size(size);
                if ui.add_enabled(view.terminal_enabled, terminal).clicked() {
                    clicked = Some(ClaudeClick::Terminal);
                }
                // Active: filled and marked with a dot. Inactive: egui's dimmed button.
                let update = if view.update_enabled {
                    egui::Button::new(
                        RichText::new(format!("● {}", view.update_label)).strong().color(Color32::BLACK),
                    )
                    .fill(CYAN)
                } else {
                    egui::Button::new(view.update_label.as_str())
                };
                if ui.add_enabled(view.update_enabled, update.min_size(size)).clicked() {
                    clicked = Some(ClaudeClick::Update);
                }
            });
            if let Some(note) = &view.note {
                ui.add(egui::Label::new(RichText::new(note).size(12.0).color(MUTED)).wrap());
            }
        });
    clicked
}

/// The window's side of the checker: the last state, and the log lines for what happened.
#[derive(Default)]
pub struct ClaudeUi {
    handle: Option<ClaudeHandle>,
    events: Option<Receiver<ClaudeEvent>>,
    state: ClaudeState,
    /// Why the last click did not work.
    problem: Option<String>,
}

impl ClaudeUi {
    pub fn start(&mut self, (handle, events): (ClaudeHandle, Receiver<ClaudeEvent>)) {
        self.handle = Some(handle);
        self.events = Some(events);
    }

    pub fn poll(&mut self, log: &mut AppLog) {
        let Some(events) = &self.events else { return };
        while let Ok(event) = events.try_recv() {
            log.claude(&event);
            match event {
                ClaudeEvent::State(state) => {
                    // Updated after all, by hand or by itself: the note about the failure is outdated.
                    if state.installed != self.state.installed {
                        self.problem = None;
                    }
                    self.state = state;
                }
                ClaudeEvent::UpdateStarted => self.problem = None,
                ClaudeEvent::UpdateDone { exit, .. } => {
                    self.problem = (exit != Some(0)).then(|| tr("claude.update_failed"));
                }
                ClaudeEvent::Checked { .. } | ClaudeEvent::CheckFailed(_) => {}
            }
        }
    }

    pub fn settings_changed(&self) {
        if let Some(handle) = &self.handle {
            handle.send(ClaudeCmd::SettingsChanged);
        }
    }

    /// Nothing is drawn before the checker runs.
    pub fn draw(&mut self, ui: &mut egui::Ui, log: &mut AppLog) {
        let Some(handle) = &self.handle else { return };
        match claude_card_ui(ui, &claude_view(&self.state, self.problem.as_deref())) {
            Some(ClaudeClick::Terminal) => {
                let opened = handle.open_terminal();
                log.claude_terminal(opened.is_ok());
                self.problem = opened.err().map(|_| tr("claude.terminal_failed"));
            }
            Some(ClaudeClick::Update) => handle.send(ClaudeCmd::Update),
            None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::claude_code::Fail;
    use semver::Version;

    fn state(check: Check) -> ClaudeState {
        ClaudeState { present: true, installed: Some(Version::new(2, 1, 356)), check, updating: false }
    }

    fn view(check: Check) -> (String, bool) {
        let v = claude_view(&state(check), None);
        assert!(v.terminal_enabled && v.note.is_none());
        (v.update_label, v.update_enabled)
    }

    #[test]
    fn only_an_available_update_makes_the_button_active() {
        assert_eq!(
            view(Check::Available(Version::new(2, 1, 358))),
            ("Update verfügbar: 2.1.356 → 2.1.358".to_string(), true)
        );
        assert_eq!(view(Check::Current), ("Aktuell (2.1.356)".to_string(), false));
        assert_eq!(view(Check::Checking), ("Prüfe …".to_string(), false));
        assert_eq!(view(Check::Unknown(Fail::Offline)), ("Update-Stand unbekannt".to_string(), false));
        assert_eq!(view(Check::Off), ("Update-Prüfung aus".to_string(), false));
    }

    #[test]
    fn a_running_update_blocks_the_button() {
        let mut s = state(Check::Available(Version::new(2, 1, 358)));
        s.updating = true;
        let v = claude_view(&s, None);
        assert_eq!((v.update_label.as_str(), v.update_enabled, v.terminal_enabled), ("Update läuft …", false, true));
    }

    #[test]
    fn without_claude_code_both_are_off_and_it_says_why() {
        let s = ClaudeState { present: false, installed: None, ..state(Check::Current) };
        let v = claude_view(&s, Some("egal"));
        assert!(!v.update_enabled && !v.terminal_enabled);
        assert_eq!(v.update_label, "Update-Stand unbekannt");
        assert_eq!(v.note.as_deref(), Some("Claude Code ist nicht installiert."));
    }

    #[test]
    fn the_failure_note_goes_when_the_version_moves_on() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut ui = ClaudeUi { events: Some(rx), ..ClaudeUi::default() };
        let mut log = AppLog::default();
        let done = ClaudeEvent::UpdateDone { exit: Some(1), installed: Some(Version::new(2, 1, 356)) };
        tx.send(ClaudeEvent::State(state(Check::Current))).unwrap();
        tx.send(done).unwrap();
        tx.send(ClaudeEvent::State(state(Check::Current))).unwrap();
        ui.poll(&mut log);
        assert!(ui.problem.is_some(), "the same version: the note stays");
        let newer = ClaudeState { installed: Some(Version::new(2, 1, 358)), ..state(Check::Current) };
        tx.send(ClaudeEvent::State(newer)).unwrap();
        ui.poll(&mut log);
        assert_eq!(ui.problem, None);
    }
}
