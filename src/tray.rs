//! Notification-area icon and the shared window state.
//!
//! Spike result (eframe 0.37, Windows): hiding via `ViewportCommand::Visible(false)` works. While the
//! window is hidden eframe skips `App::ui` but still calls `App::logic` after `Context::request_repaint`,
//! so tray/menu event handlers only need to send viewport commands and request a repaint.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use eframe::egui::{self, IconData, ViewportCommand};
use crate::balance::Alert;
use crate::i18n::{tr, tr_args};
use crate::ui::details::figure_value;
use crate::ui::ModeDisplay;
use crate::view::mode_card_with_routing;
use crate::worker::Snapshot;
use tray_icon::menu::{Menu, MenuEvent, MenuItem};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent};

const ID_OPEN: &str = "open";
const ID_QUIT: &str = "quit";

/// What a close request of the window leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// Let the window close (the app ends).
    Exit,
    /// Cancel the close and hide the window to the tray.
    Hide,
    /// Cancel the close; quit as soon as the running launch has delivered its result.
    WaitForLaunch,
}

/// The X button only hides, unless the user chose "Quit" or there is no tray icon to bring the
/// window back. A launch in flight is never cut off: quitting then waits for its result.
pub fn close_action(quit_requested: bool, tray_available: bool, launch_busy: bool) -> CloseAction {
    if quit_requested {
        CloseAction::Exit
    } else if !tray_available {
        if launch_busy { CloseAction::WaitForLaunch } else { CloseAction::Exit }
    } else {
        CloseAction::Hide
    }
}

/// What a left click on the tray icon does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayClick {
    Show,
    Hide,
}

/// A minimized window counts as visible for Windows, but a click must bring it back, not hide it.
pub fn tray_click(visible: bool, minimized: bool) -> TrayClick {
    if visible && !minimized { TrayClick::Hide } else { TrayClick::Show }
}

/// State shared between the tray handlers (main thread, window procedure) and the app.
pub struct WindowControl {
    visible: AtomicBool,
    minimized: AtomicBool,
    quit_requested: AtomicBool,
    quit_pending: AtomicBool,
    launch_busy: AtomicBool,
    tray_available: AtomicBool,
}

impl WindowControl {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            visible: AtomicBool::new(true),
            minimized: AtomicBool::new(false),
            quit_requested: AtomicBool::new(false),
            quit_pending: AtomicBool::new(false),
            launch_busy: AtomicBool::new(false),
            tray_available: AtomicBool::new(false),
        })
    }

    pub fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Relaxed)
    }

    pub fn set_minimized(&self, minimized: bool) {
        self.minimized.store(minimized, Ordering::Relaxed);
    }

    pub fn is_minimized(&self) -> bool {
        self.minimized.load(Ordering::Relaxed)
    }

    /// Decision for a close request seen in `logic`.
    pub fn close_action(&self) -> CloseAction {
        close_action(
            self.quit_requested.load(Ordering::Relaxed),
            self.tray_available.load(Ordering::Relaxed),
            self.launch_busy.load(Ordering::Relaxed),
        )
    }

    /// The app tells whether a launch is in flight. When it ends, a waiting quit goes through.
    pub fn set_launch_busy(&self, ctx: &egui::Context, busy: bool) {
        self.launch_busy.store(busy, Ordering::Relaxed);
        if !busy {
            self.finish_quit_if_idle(ctx);
        }
    }

    /// "Quit" was chosen but a launch is still running.
    pub fn quit_waiting(&self) -> bool {
        self.quit_pending.load(Ordering::Relaxed) && self.launch_busy.load(Ordering::Relaxed)
    }

    /// A close request arrived while a launch runs (no tray): quit once it is done.
    pub fn quit_when_idle(&self, ctx: &egui::Context) {
        self.quit_pending.store(true, Ordering::Relaxed);
        self.finish_quit_if_idle(ctx);
    }

    fn finish_quit_if_idle(&self, ctx: &egui::Context) {
        if self.quit_pending.load(Ordering::Relaxed) && !self.launch_busy.load(Ordering::Relaxed) {
            self.quit_requested.store(true, Ordering::Relaxed);
            ctx.send_viewport_cmd(ViewportCommand::Close);
            ctx.request_repaint();
        } else {
            ctx.request_repaint();
        }
    }

    pub fn show(&self, ctx: &egui::Context) {
        self.visible.store(true, Ordering::Relaxed);
        ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(ViewportCommand::Focus);
        ctx.request_repaint();
    }

    pub fn hide(&self, ctx: &egui::Context) {
        self.visible.store(false, Ordering::Relaxed);
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        ctx.request_repaint();
    }

    /// "Quit": closes at once, or as soon as a running launch has finished.
    pub fn quit(&self, ctx: &egui::Context) {
        self.quit_when_idle(ctx);
    }
}

/// How the notification-area icon looks: plain, or with a coloured badge for a warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconState {
    Normal,
    /// A newer version of the app is available (blue badge).
    Update,
    /// Max is paused (orange badge).
    Warning,
    /// Budget exceeded or balance low (red badge).
    Alert,
}

/// The most severe state among the alerts; without any, an available update marks the icon.
pub fn icon_state(alerts: &[Alert], update_available: bool) -> IconState {
    let start = if update_available { IconState::Update } else { IconState::Normal };
    alerts.iter().fold(start, |state, alert| {
        let this = match alert {
            Alert::BudgetExceeded | Alert::LowBalance => IconState::Alert,
            Alert::MaxPaused(_) => IconState::Warning,
        };
        if state == IconState::Alert || this == IconState::Alert { IconState::Alert } else { this }
    })
}

/// Copy of the RGBA image with a filled circle in the lower right corner; `Normal` returns it unchanged.
pub fn icon_with_badge(rgba: &[u8], width: u32, height: u32, state: IconState) -> Vec<u8> {
    let color = match state {
        IconState::Normal => return rgba.to_vec(),
        IconState::Update => [40u8, 150, 235, 255],
        IconState::Warning => [230u8, 150, 30, 255],
        IconState::Alert => [200u8, 40, 40, 255],
    };
    let mut out = rgba.to_vec();
    let (w, h) = (width as f32, height as f32);
    let (cx, cy, r) = (w * 0.75, h * 0.75, w.min(h) * 0.2);
    for y in 0..height {
        for x in 0..width {
            let (dx, dy) = (x as f32 + 0.5 - cx, y as f32 + 0.5 - cy);
            let i = ((y * width + x) * 4) as usize;
            if dx * dx + dy * dy <= r * r && i + 4 <= out.len() {
                out[i..i + 4].copy_from_slice(&color);
            }
        }
    }
    out
}

/// Everything the tray tooltip is built from. `snapshot` never holds a key. `limits` is the Max
/// limit part (`format::limits_tooltip`).
pub struct TooltipInput<'a> {
    pub snapshot: &'a Snapshot,
    pub mode: ModeDisplay,
    pub routing_active: bool,
    pub locked_vault_open: bool,
    pub limits: Option<String>,
    /// Version of a newer release, when one is available.
    pub update: Option<String>,
}

/// One tooltip part. Priority order (lowest dropped first) and display order differ: priority is
/// `Today < Warning < Update < LockedVault < Limits < Mode` (mode is never dropped), display order is
/// mode, update, limits, today, locked-vault, warning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TooltipPart {
    Mode,
    Update,
    Limits,
    Today,
    LockedVault,
    Warning,
}

/// Lowest priority first: dropped first when the tooltip is too long. `Mode` never appears here.
const DROP_ORDER: [TooltipPart; 5] = [
    TooltipPart::Today,
    TooltipPart::Warning,
    TooltipPart::Update,
    TooltipPart::LockedVault,
    TooltipPart::Limits,
];

/// Windows cuts tooltips at 127 UTF-16 code units.
const MAX_UTF16_UNITS: usize = 127;

/// Tooltip text: mode, an available update, limits, today's estimated cost, a locked-vault notice, a warning hint — in
/// that display order. When the joined text would exceed Windows' 127 UTF-16 code units, whole parts
/// are dropped lowest priority first (see `DROP_ORDER`); the mode part is never dropped.
pub fn tooltip(input: &TooltipInput) -> String {
    let title = mode_card_with_routing(input.mode, input.routing_active).title;
    let mode_key =
        if input.routing_active && input.mode == ModeDisplay::Max { "tray.tip.mode_routing" } else { "tray.tip.mode" };
    let mode_text = tr_args(mode_key, &[("mode", &title)]);

    let today_text = input.snapshot.report.as_ref().map(|report| {
        let note = tr(if report.today.unpriced_requests > 0 { "tray.tip.incomplete" } else { "tray.tip.estimated" });
        tr_args("tray.tip.today", &[("amount", &figure_value(&report.today)), ("note", &note)])
    });
    let warning_text = (!input.snapshot.alerts.is_empty()).then(|| tr("tray.tip.warning"));
    let locked_vault_text = input.locked_vault_open.then(|| tr("tray.tip.locked_vault"));

    let update_text = input.update.as_ref().map(|version| tr_args("tray.tip.update", &[("version", version)]));

    // Display order: mode, update, limits, today, locked-vault, warning.
    let mut parts = [
        (TooltipPart::Mode, Some(mode_text)),
        (TooltipPart::Update, update_text),
        (TooltipPart::Limits, input.limits.clone()),
        (TooltipPart::Today, today_text),
        (TooltipPart::LockedVault, locked_vault_text),
        (TooltipPart::Warning, warning_text),
    ];

    loop {
        let joined = parts.iter().filter_map(|(_, t)| t.clone()).collect::<Vec<_>>().join(" · ");
        if joined.encode_utf16().count() <= MAX_UTF16_UNITS {
            return joined;
        }
        let Some(&drop) = DROP_ORDER.iter().find(|p| parts.iter().any(|(kind, text)| kind == *p && text.is_some()))
        else {
            // Only the mode part is left; return it even if it somehow still does not fit.
            return joined;
        };
        if let Some(slot) = parts.iter_mut().find(|(kind, _)| *kind == drop) {
            slot.1 = None;
        }
    }
}

/// Labels of the tray menu in the language in use: "open" and "quit".
pub fn menu_labels() -> (String, String) {
    (tr("tray.open"), tr("button.quit"))
}

/// Keeps the icon alive; dropping it removes the icon from the notification area.
pub struct Tray {
    icon: TrayIcon,
    open_item: MenuItem,
    quit_item: MenuItem,
    base_rgba: Vec<u8>,
    size: (u32, u32),
    shown: Option<(String, IconState)>,
}

impl Tray {
    /// Must be created on the thread that runs the window event loop (the main thread).
    pub fn new(ctx: &egui::Context, control: &Arc<WindowControl>, icon: &IconData) -> Result<Tray, String> {
        let menu = Menu::new();
        let (open_label, quit_label) = menu_labels();
        let open = MenuItem::with_id(ID_OPEN, open_label, true, None);
        let quit = MenuItem::with_id(ID_QUIT, quit_label, true, None);
        menu.append(&open).map_err(|e| e.to_string())?;
        menu.append(&quit).map_err(|e| e.to_string())?;

        let tray_icon = Icon::from_rgba(icon.rgba.clone(), icon.width, icon.height).map_err(|e| e.to_string())?;
        let tray = TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_menu_on_left_click(false)
            .with_tooltip("Cerberus Usage")
            .with_icon(tray_icon)
            .build()
            .map_err(|e| e.to_string())?;

        let (c, ctl) = (ctx.clone(), control.clone());
        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                match tray_click(ctl.is_visible(), ctl.is_minimized()) {
                    TrayClick::Hide => ctl.hide(&c),
                    TrayClick::Show => ctl.show(&c),
                }
            }
        }));

        let (c, ctl) = (ctx.clone(), control.clone());
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| match event.id.0.as_str() {
            ID_OPEN => ctl.show(&c),
            ID_QUIT => ctl.quit(&c),
            _ => {}
        }));

        control.tray_available.store(true, Ordering::Relaxed);
        Ok(Tray {
            icon: tray,
            open_item: open,
            quit_item: quit,
            base_rgba: icon.rgba.clone(),
            size: (icon.width, icon.height),
            shown: None,
        })
    }

    /// Re-labels the menu after a language change. The tooltip follows by itself: it is built from the
    /// language in use on every poll and only sent when it differs.
    pub fn set_language_texts(&mut self) {
        let (open, quit) = menu_labels();
        self.open_item.set_text(open);
        self.quit_item.set_text(quit);
    }

    /// Updates tooltip and icon badge; does nothing when neither changed.
    pub fn update(&mut self, tooltip: String, state: IconState) {
        if self.shown.as_ref().is_some_and(|(t, s)| *t == tooltip && *s == state) {
            return;
        }
        // `shown` is only set after both calls worked, so a failed update is retried at the next poll.
        let tip_ok = self.icon.set_tooltip(Some(tooltip.as_str())).is_ok();
        let rgba = icon_with_badge(&self.base_rgba, self.size.0, self.size.1, state);
        let icon_ok = Icon::from_rgba(rgba, self.size.0, self.size.1)
            .ok()
            .is_some_and(|icon| self.icon.set_icon(Some(icon)).is_ok());
        if !(tip_ok && icon_ok) {
            return;
        }
        self.shown = Some((tooltip, state));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::balance::Alert;
    use crate::report::{Bucket, Report};
    use crate::ui::ModeDisplay;
    use crate::worker::Snapshot;
    use chrono::{Local, Utc};

    fn snapshot(today_nano: u64) -> Snapshot {
        let report = Report { today: Bucket { cost_nano: today_nano, ..Bucket::default() }, ..Report::default() };
        Snapshot {
            report: Some(report),
            scanned_files: 1,
            total_files: 1,
            scan_error: None,
            updated: Local::now(),
            api: None,
            balance: None,
            alerts: Vec::new(),
            settings_error: None,
            state_note: None,
        }
    }

    /// Same defaults as the old 3-argument `tooltip`: no limits, no locked vault.
    fn tip_input(snapshot: &Snapshot, mode: ModeDisplay, routing_active: bool) -> TooltipInput<'_> {
        TooltipInput { snapshot, mode, routing_active, locked_vault_open: false, limits: None, update: None }
    }

    #[test]
    fn tooltip_flags_a_routed_max() {
        let s = snapshot(0);
        let tip = tooltip(&tip_input(&s, ModeDisplay::Max, true));
        assert!(tip.contains("Umleitung aktiv"), "{tip}");
        assert!(!tooltip(&tip_input(&s, ModeDisplay::ApiKey, true)).contains("Umleitung"));
    }

    #[test]
    fn tray_tooltip_shows_mode_and_today_cost() {
        let s = snapshot(1_230_000_000);
        let tip = tooltip(&tip_input(&s, ModeDisplay::Max, false));
        assert!(tip.contains("Max") && tip.contains("1,23 $"), "{tip}");
        assert!(tip.len() < 128, "Windows truncates tooltips at 127 characters: {tip}");
        // Without a report yet there is still a valid tooltip.
        let mut s = snapshot(0);
        s.report = None;
        assert!(tooltip(&tip_input(&s, ModeDisplay::Closed, false)).contains("Cerberus Usage"));
        // Alerts are mentioned; no key material can be in a snapshot tooltip.
        let mut s = snapshot(0);
        s.alerts = vec![Alert::LowBalance];
        assert!(tooltip(&tip_input(&s, ModeDisplay::ApiKey, false)).contains("Warnung"));
    }

    #[test]
    fn tray_tooltip_never_shows_zero_dollars_for_unpriced_use() {
        use crate::report::Bucket;
        let with_today = |today: Bucket| {
            let mut s = snapshot(0);
            s.report.as_mut().unwrap().today = today;
            s
        };
        // Nothing could be priced: a dash and the incomplete hint, never "0,00 $".
        let all = with_today(Bucket { requests: 4, unpriced_requests: 4, ..Default::default() });
        let tip = tooltip(&tip_input(&all, ModeDisplay::Max, false));
        assert!(tip.contains("heute –") && tip.contains("unvollständig") && !tip.contains("0,00 $"), "{tip}");
        // Partly unpriced: the (too low) number is shown with the hint.
        let part = with_today(Bucket { requests: 4, unpriced_requests: 1, cost_nano: 2_000_000_000, ..Default::default() });
        let tip = tooltip(&tip_input(&part, ModeDisplay::Max, false));
        assert!(tip.contains("2,00 $") && tip.contains("unvollständig"), "{tip}");
        // Fully priced: no hint.
        let ok = with_today(Bucket { requests: 4, cost_nano: 2_000_000_000, ..Default::default() });
        assert!(!tooltip(&tip_input(&ok, ModeDisplay::Max, false)).contains("unvollständig"));
    }

    #[test]
    fn tooltip_includes_locked_vault_notice() {
        let s = snapshot(0);
        let input = TooltipInput { locked_vault_open: true, ..tip_input(&s, ModeDisplay::FreeLlm, false) };
        let tip = tooltip(&input);
        assert!(tip.contains(&tr("tray.tip.locked_vault")), "{tip}");
    }

    #[test]
    fn tooltip_includes_limits_when_given() {
        let s = snapshot(0);
        let limits = "Wochenlimit fast erreicht, Reset Mo 17:00".to_string();
        let input = TooltipInput { limits: Some(limits.clone()), ..tip_input(&s, ModeDisplay::Max, false) };
        let tip = tooltip(&input);
        assert!(tip.contains(&limits), "{tip}");
    }

    #[test]
    fn tooltip_names_an_available_update() {
        use crate::i18n::with_language;
        let s = snapshot(0);
        let with_update = || TooltipInput { update: Some("1.5.1".to_string()), ..tip_input(&s, ModeDisplay::Max, false) };
        let tip = tooltip(&with_update());
        assert!(tip.starts_with("Cerberus Usage · Max · Update 1.5.1 verfügbar"), "{tip}");
        let en = with_language("en", || tooltip(&with_update()));
        assert!(en.contains("update 1.5.1 available"), "{en}");
        assert!(!tooltip(&tip_input(&s, ModeDisplay::Max, false)).contains("Update"));
    }

    #[test]
    fn update_survives_a_full_tooltip_longer_than_today_and_warning() {
        let mut s = snapshot(0);
        s.report.as_mut().unwrap().today = Bucket { requests: 1, cost_nano: 5_000_000_000, ..Default::default() };
        s.alerts = vec![Alert::LowBalance];
        let input = TooltipInput {
            limits: Some("x".repeat(60)),
            update: Some("1.5.1".to_string()),
            ..tip_input(&s, ModeDisplay::Closed, false)
        };
        let tip = tooltip(&input);
        assert!(tip.encode_utf16().count() <= 127, "{tip}");
        assert!(tip.contains("1.5.1") && !tip.contains("heute"), "{tip}");
    }

    #[test]
    fn longest_variant_fits_127_utf16_units() {
        // Every optional part present at once: limits, locked-vault notice, a warning, and an
        // unpriced-but-huge today's cost. The truncation logic must still bring this under the limit.
        let mut s = snapshot(0);
        s.report.as_mut().unwrap().today =
            crate::report::Bucket { requests: 4, unpriced_requests: 1, cost_nano: 1_234_567_000_000_000, ..Default::default() };
        s.alerts = vec![Alert::LowBalance];
        let input = TooltipInput {
            locked_vault_open: true,
            limits: Some("Wochenlimit fast erreicht, Reset Mo 17:00".to_string()),
            update: Some("10.10.10".to_string()),
            ..tip_input(&s, ModeDisplay::Unknown, true)
        };
        let tip = tooltip(&input);
        let units = tip.encode_utf16().count();
        assert!(units <= 127, "{units} units: {tip}");
    }

    #[test]
    fn truncation_keeps_mode_then_limits_before_warnings() {
        // Mode + limits alone fit comfortably; adding today's cost and a warning blows the budget.
        // The lowest-priority parts (today, then warning) must be the ones dropped, never the mode
        // or the limits text.
        let mut s = snapshot(0);
        s.report.as_mut().unwrap().today = crate::report::Bucket { requests: 1, cost_nano: 5_000_000_000, ..Default::default() };
        s.alerts = vec![Alert::LowBalance];
        let limits = "x".repeat(80);
        let input = TooltipInput { limits: Some(limits.clone()), ..tip_input(&s, ModeDisplay::Closed, false) };
        let tip = tooltip(&input);
        assert!(tip.encode_utf16().count() <= 127, "{tip}");
        assert!(tip.contains("Cerberus Usage"), "mode must survive: {tip}");
        assert!(tip.contains(&limits), "limits must survive: {tip}");
        assert!(!tip.contains("heute"), "today should have been dropped first: {tip}");
        assert!(!tip.contains("Warnung"), "warning should have been dropped next: {tip}");
    }

    #[test]
    fn tray_labels_follow_the_language() {
        use crate::i18n::with_language;
        assert_eq!(menu_labels(), ("Öffnen".to_string(), "Beenden".to_string()));
        with_language("en", || assert_eq!(menu_labels(), ("Open".to_string(), "Quit".to_string())));
        with_language("de", || assert_eq!(menu_labels(), ("Öffnen".to_string(), "Beenden".to_string())));
    }

    #[test]
    fn tooltip_is_english_under_en() {
        use crate::i18n::with_language;
        let mut s = snapshot(1_230_000_000);
        s.alerts = vec![Alert::LowBalance];
        let tip = with_language("en", || tooltip(&tip_input(&s, ModeDisplay::Max, true)));
        assert_eq!(tip, "Cerberus Usage · Max (redirect active) · today $1.23 (estimated) · warning");
        // The same snapshot reads German under German, so a switch changes the next tooltip at once.
        let de = with_language("de", || tooltip(&tip_input(&s, ModeDisplay::Max, true)));
        assert_eq!(de, "Cerberus Usage · Max (Umleitung aktiv) · heute 1,23 $ (geschätzt) · Warnung");
        let incomplete = Bucket { requests: 4, unpriced_requests: 1, cost_nano: 2_000_000_000, ..Default::default() };
        let mut part = snapshot(0);
        part.report.as_mut().unwrap().today = incomplete;
        assert!(
            with_language("en", || tooltip(&tip_input(&part, ModeDisplay::Closed, false))).contains("estimated, incomplete")
        );
    }

    #[test]
    fn close_request_decisions() {
        // With a tray: X hides, "Quit" exits.
        assert_eq!(close_action(false, true, false), CloseAction::Hide);
        assert_eq!(close_action(false, true, true), CloseAction::Hide);
        assert_eq!(close_action(true, true, false), CloseAction::Exit);
        // Without a tray the X button ends the app, but not in the middle of a launch.
        assert_eq!(close_action(false, false, false), CloseAction::Exit);
        assert_eq!(close_action(false, false, true), CloseAction::WaitForLaunch);
    }

    #[test]
    fn tray_click_restores_a_minimized_window() {
        assert_eq!(tray_click(true, false), TrayClick::Hide);
        assert_eq!(tray_click(true, true), TrayClick::Show);
        assert_eq!(tray_click(false, false), TrayClick::Show);
        assert_eq!(tray_click(false, true), TrayClick::Show);
    }

    #[test]
    fn quit_during_a_launch_waits_for_its_result() {
        let ctx = egui::Context::default();
        let control = WindowControl::new();
        control.set_launch_busy(&ctx, true);
        control.quit(&ctx);
        assert!(control.quit_waiting());
        assert_ne!(control.close_action(), CloseAction::Exit, "no close while the launch runs");
        control.set_launch_busy(&ctx, false);
        assert!(!control.quit_waiting());
        assert_eq!(control.close_action(), CloseAction::Exit, "quit goes through once the launch is done");

        // Without a launch "Quit" is immediate.
        let control = WindowControl::new();
        control.quit(&ctx);
        assert_eq!(control.close_action(), CloseAction::Exit);
    }

    #[test]
    fn tray_icon_state_prefers_alert() {
        assert_eq!(icon_state(&[], false), IconState::Normal);
        let paused = Alert::MaxPaused(Utc::now());
        assert_eq!(icon_state(std::slice::from_ref(&paused), false), IconState::Warning);
        assert_eq!(icon_state(&[paused.clone(), Alert::BudgetExceeded], false), IconState::Alert);
        assert_eq!(icon_state(&[Alert::LowBalance], false), IconState::Alert);
        // An update marks the icon only when no warning needs the place.
        assert_eq!(icon_state(&[], true), IconState::Update);
        assert_eq!(icon_state(std::slice::from_ref(&paused), true), IconState::Warning);
        assert_eq!(icon_state(&[Alert::LowBalance], true), IconState::Alert);
    }

    #[test]
    fn the_update_badge_differs_from_the_warning_badges() {
        let base = vec![10u8; 32 * 32 * 4];
        let update = icon_with_badge(&base, 32, 32, IconState::Update);
        assert_ne!(update, base);
        assert_ne!(update, icon_with_badge(&base, 32, 32, IconState::Warning));
        assert_ne!(update, icon_with_badge(&base, 32, 32, IconState::Alert));
    }

    #[test]
    fn badge_recolours_a_corner_and_keeps_the_rest() {
        let (w, h) = (32usize, 32usize);
        let base = vec![10u8; w * h * 4];
        assert_eq!(icon_with_badge(&base, w as u32, h as u32, IconState::Normal), base);
        let alert = icon_with_badge(&base, w as u32, h as u32, IconState::Alert);
        let warn = icon_with_badge(&base, w as u32, h as u32, IconState::Warning);
        let px = |v: &[u8], x: usize, y: usize| v[(y * w + x) * 4..(y * w + x) * 4 + 4].to_vec();
        assert_eq!(px(&alert, 26, 26)[3], 255);
        assert_ne!(px(&alert, 26, 26), px(&warn, 26, 26));
        assert_eq!(px(&alert, 2, 2), px(&base, 2, 2));
    }
}
