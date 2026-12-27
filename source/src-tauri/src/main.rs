// Prevents an additional console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if let Some(exit_code) = openwf_launcher_lib::app_updater::run_update_helper_if_requested() {
        std::process::exit(exit_code);
    }
    if let Some(exit_code) = openwf_launcher_lib::hidden_console::run_ctrl_c_helper_if_requested() {
        std::process::exit(exit_code);
    }
    std::process::exit(openwf_launcher_lib::run());
}
