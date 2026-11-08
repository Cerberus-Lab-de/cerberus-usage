#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use cerberus_usage::{cleanup, crash, data_dir, i18n, single_instance, ui};

fn main() -> eframe::Result {
    // Only flag: run by the uninstaller after the user agreed. No window, no single-instance lock.
    if std::env::args_os().nth(1).is_some_and(|a| a == "--uninstall-cleanup") {
        std::process::exit(cleanup::run_uninstall_cleanup());
    }
    crash::install_panic_hook();
    // Before the first dialog (already running, crash box) can appear: the saved language, read only.
    i18n::apply_saved_language();
    if !single_instance::acquire_app() {
        single_instance::show_already_running_notice();
        return Ok(());
    }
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
