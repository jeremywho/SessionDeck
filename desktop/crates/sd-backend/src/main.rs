#![cfg_attr(windows, windows_subsystem = "windows")]

mod cli_diag;
mod cli_hook;
mod cli_send;
mod cli_start;
mod handoff;

use sd_daemon::types::StartRequest;
use sd_daemon::{gateway_process, host_manager, paths, session_starter, settings_io};
use sd_protocol::GatewayRecord;

use cli_start::{DirectOutcome, StartDeps};

/// Every command builds its own runtime where it needs one, so this stays a plain `fn main`.
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(dispatch(&args));
}

fn dispatch(args: &[String]) -> i32 {
    let rest = args.get(1..).unwrap_or_default();
    match args.first().map(String::as_str) {
        Some("--host") => sd_host::host_program::run(),
        Some("--daemon") => gateway_process::run(true),
        Some("--gateway") => gateway_process::run(false),
        Some("--start") => cli_start::run(rest, &StartDeps { find_gateway: &find_gateway, start_direct: &start_direct }),
        Some("--sessions") => cli_send::run_list(rest, &all_hosts),
        Some("--send") => cli_send::run_send(rest, &all_hosts),
        Some("--hook") => cli_hook::run(rest),
        Some("--list") => {
            cli_start::attach_parent_console();
            cli_diag::run_list()
        }
        Some("--prs") => {
            cli_start::attach_parent_console();
            cli_diag::run_prs()
        }
        Some("--windows") => {
            cli_start::attach_parent_console();
            cli_diag::run_windows()
        }
        _ => hand_off(args),
    }
}

/// The gateway named in `gateway.json`, when its process is still the one that wrote it.
fn find_gateway() -> Option<GatewayRecord> {
    gateway_process::read_record().filter(gateway_process::is_alive)
}

/// `SessionStartCli.StartDirect`: plans the session from the saved settings and starts its host here.
fn start_direct(request: &StartRequest) -> DirectOutcome {
    let settings = settings_io::load(&paths::settings_path());
    let started = session_starter::plan(request, &settings)
        .and_then(|plan| plan.ok_or_else(|| "unknown provider or folder".to_string()))
        .and_then(|plan| session_starter::start(&plan));
    match started {
        Ok(host) => DirectOutcome { ok: true, host_id: host.id, error: None },
        Err(e) => DirectOutcome { ok: false, host_id: String::new(), error: Some(e) },
    }
}

/// Every host the deck has recorded, exited ones included, without pruning any.
fn all_hosts() -> Vec<sd_host::HostRecord> {
    host_manager::discover(false)
}

/// A bare launch: the native deck beside this exe takes over; this backend has no deck of its own.
fn hand_off(args: &[String]) -> i32 {
    let exe = std::env::current_exe().ok();
    let exe_text = exe.as_deref().and_then(|p| p.to_str());
    let Some(desktop) = handoff::resolve_native_desktop_handoff(args, exe_text, &|p| p.is_file()) else {
        paths::log_error(&format!("launch: no {} beside this exe to hand off to; exiting", handoff::NATIVE_DESKTOP_EXE));
        return 1;
    };
    match handoff::launch_desktop(&desktop, args) {
        Ok(()) => 0,
        Err(e) => {
            paths::log_error(&format!("launch: could not hand off to {}: {e}", desktop.display()));
            1
        }
    }
}
