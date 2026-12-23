//! The dialog of the "install FreeLLMAPI" flow (`crate::freellm_install`).

use std::sync::Arc;

use eframe::egui::{self, RichText};

use super::theme::palette::MUTED;
use crate::freellm_install::{Installer, Notify, State};
use crate::i18n::{tr, tr_args};

/// Wakes the window when the install thread has something to say.
pub fn repaint(ctx: &egui::Context) -> Notify {
    let ctx = ctx.clone();
    Arc::new(move || ctx.request_repaint())
}

fn megabytes(bytes: u64) -> String {
    (bytes.div_ceil(1024 * 1024)).to_string()
}

enum Answer {
    Confirm,
    Website,
    Close,
    Retry,
}

pub fn draw(ctx: &egui::Context, installer: &mut Installer) {
    let state = installer.state().clone();
    if state == State::Idle {
        return;
    }
    let mut answer = None;
    egui::Modal::new(egui::Id::unique("freellm-install-dialog")).show(ctx, |ui| {
        ui.set_width(380.0);
        ui.heading(tr("freellm.install.heading"));
        let mut button = |ui: &mut egui::Ui, key: &str, value: Answer| {
            if ui.button(tr(key)).clicked() {
                answer = Some(value);
            }
        };
        match &state {
            State::Idle => {}
            State::Looking => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr("freellm.install.looking"));
                });
                ui.add_space(8.0);
                button(ui, "button.cancel", Answer::Close);
            }
            State::Confirm(offer) => {
                let size = megabytes(offer.size);
                let version = offer.version.to_string();
                ui.label(tr_args("freellm.install.offer", &[("version", &version), ("size", &size)]));
                ui.add_space(4.0);
                ui.label(RichText::new(tr("freellm.install.third_party")).small().color(MUTED));
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    button(ui, "freellm.install.download", Answer::Confirm);
                    button(ui, "freellm.install.browser", Answer::Website);
                    button(ui, "button.cancel", Answer::Close);
                });
            }
            State::Downloading { offer, done } => {
                let part = (*done as f32 / offer.size.max(1) as f32).clamp(0.0, 1.0);
                ui.add(egui::ProgressBar::new(part).show_percentage());
                let (done, size) = (megabytes(*done), megabytes(offer.size));
                ui.label(tr_args("freellm.install.progress", &[("done", &done), ("size", &size)]));
                ui.add_space(8.0);
                button(ui, "button.cancel", Answer::Close);
            }
            State::Starting => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(tr("freellm.install.starting"));
                });
                // The next frame starts the setup.
                ui.ctx().request_repaint();
            }
            State::Started => {
                ui.label(tr("freellm.install.started"));
                ui.add_space(8.0);
                button(ui, "button.ok", Answer::Close);
            }
            State::Failed(text) => {
                ui.label(text);
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    button(ui, "freellm.install.retry", Answer::Retry);
                    button(ui, "freellm.install.browser", Answer::Website);
                    button(ui, "button.cancel", Answer::Close);
                });
            }
        }
    });
    match answer {
        Some(Answer::Confirm) => installer.confirm(repaint(ctx)),
        Some(Answer::Retry) => installer.ask(repaint(ctx)),
        Some(Answer::Website) => {
            ctx.open_url(egui::OpenUrl::new_tab(crate::freellm::WEBSITE));
            installer.cancel();
        }
        Some(Answer::Close) => installer.cancel(),
        None => {}
    }
}
