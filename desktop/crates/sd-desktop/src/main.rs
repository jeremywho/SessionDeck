#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    if sd_desktop::updater::startup_rollback() {
        return;
    }
    sd_desktop::run_live();
}
