#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use cerberus_usage::{cleanup, crash, data_dir, i18n, paths, proc_env, single_instance, statusline_setup, ui};

fn main() -> eframe::Result {
    // The two flags are run by the uninstaller. No window, no single-instance lock.
    // Takes our status line out of Claude's settings. Always 0: the uninstall goes on either way.
    if std::env::args_os().nth(1).is_some_and(|a| a == "--remove-statusline") {
        let bridge = std::env::current_exe().ok().and_then(|exe| Some(exe.parent()?.join(statusline_setup::BRIDGE_EXE)));
        if let (Some(claude), Some(bridge)) = (statusline_setup::claude_paths(&paths::real_env), bridge) {
            let _ = statusline_setup::remove(&claude.settings, &bridge, chrono::Utc::now().timestamp());
        }
        std::process::exit(0);
    }
    // Run after the user agreed to delete the app data.
    if std::env::args_os().nth(1).is_some_and(|a| a == "--uninstall-cleanup") {
        std::process::exit(cleanup::run_uninstall_cleanup());
    }
    crash::install_panic_hook();
    // Before the first dialog (already running, crash box) can appear: the saved language, read only.
    i18n::apply_saved_language();
    if let Some(reason) = single_instance::start_refusal(proc_env::elevated()) {
        single_instance::show_notice(reason);
        return Ok(());
    }
    if !single_instance::acquire_app() {
        let notice = match single_instance::show_running_instance() {
            single_instance::Shown::Answered => return Ok(()),
            single_instance::Shown::Silent => "single_instance.hung",
            single_instance::Shown::Starting => "single_instance.starting",
            single_instance::Shown::NotListening => "single_instance.running",
        };
        // It may have quit in the meantime: then this start is the app.
        if !single_instance::acquire_app() {
            single_instance::show_notice(notice);
            return Ok(());
        }
    }
    // Reachable from here on: loading and building the window can take a while.
    single_instance::announce_app();
    // Move the data of 1.1.0 and older beside the app, then fix the data folder for this run. Only the
    // instance that holds the lock gets here, so two starts cannot move the same files.
    let moved = data_dir::prepare();
    if let (Some(error), Some(log)) = (&moved.failed, crash::log_path()) {
        let line = format!("Data move failed, running from the old folder: {error}");
        let _ = crash::append_entry(&log, &crash::format_entry(chrono::Local::now(), None, &line));
    }
    // Without a console an `Err` would vanish: say what happened and leave a trace in crash.log.
    let result = ui::run();
    if let Err(e) = &result {
        crash::report_startup_failure(e);
    }
    result
}
