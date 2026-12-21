#![cfg_attr(windows, windows_subsystem = "windows")]

mod cli_diag;
mod cli_hook;
mod cli_send;
mod cli_start;
mod handoff;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("--host") {
        std::process::exit(sd_host::host_program::run());
    }
    std::process::exit(0);
}
