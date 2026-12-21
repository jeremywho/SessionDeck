#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if sd_desktop::updater::startup_rollback() {
        return;
    }
    if sd_desktop::installer::maybe_self_install(&args) {
        return;
    }
    sd_desktop::run_live();
}
