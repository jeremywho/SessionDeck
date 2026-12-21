//! `GatewayProcessTests.cs`: the record, liveness, and the deck's start-or-keep decision, all through the seams
//! that take a path or the outside effects, so nothing here reads or writes the machine's own `gateway.json`.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use sd_daemon::gateway_process::{self, Outcome};
use sd_daemon::native;
use sd_protocol::{GatewayRecord, Settings};

fn record(pid: i32, start_ticks: i64, port: u16, exe: &str, token: &str) -> GatewayRecord {
    GatewayRecord { pid, start_ticks, port, exe: exe.into(), admin_token: token.into(), desktop_port: 0 }
}

#[test]
fn a_newer_deck_replaces_an_older_gateway() {
    let me = std::process::id();
    let ticks = native::process_start_ticks(me).expect("own start time");
    let r = record(me as i32, ticks, 7420, r"C:\old\SessionDeck.exe", "t");
    assert!(gateway_process::is_alive(&r));
    assert!(gateway_process::should_replace(&r, Path::new(r"C:\new\SessionDeck.exe")));
    assert!(!gateway_process::should_replace(&r, Path::new(r"c:\OLD\SessionDeck.exe")));
    assert!(!gateway_process::is_alive(&GatewayRecord { start_ticks: ticks - 60 * 10_000_000, ..r.clone() }));
    assert!(!gateway_process::is_alive(&GatewayRecord { pid: 0, ..r }));
}

#[test]
fn the_deck_starts_a_gateway_when_none_runs_keeps_a_current_one_and_replaces_an_old_one() {
    let mut spawned: Vec<PathBuf> = Vec::new();
    let mut quit_asked: Vec<i32> = Vec::new();
    let r = record(42, 1, 7420, r"C:\old\SessionDeck.exe", "t");
    let new_exe = Path::new(r"C:\new\SessionDeck.exe");
    let old_exe = Path::new(r"C:\old\SessionDeck.exe");
    let no_mutex = || false;

    let mut spawn = |p: &Path| -> Result<(), String> {
        spawned.push(p.to_path_buf());
        Ok(())
    };
    let outcome =
        gateway_process::ensure_running_with(None, new_exe, &|_| false, &no_mutex, &mut |q| quit_asked.push(q.pid), &mut spawn, Duration::ZERO);
    assert_eq!(Ok(Outcome::Started), outcome);
    let outcome =
        gateway_process::ensure_running_with(Some(&r), new_exe, &|_| false, &no_mutex, &mut |q| quit_asked.push(q.pid), &mut spawn, Duration::ZERO);
    assert_eq!(Ok(Outcome::Started), outcome);
    let outcome =
        gateway_process::ensure_running_with(Some(&r), old_exe, &|_| true, &no_mutex, &mut |q| quit_asked.push(q.pid), &mut spawn, Duration::ZERO);
    assert_eq!(Ok(Outcome::Kept), outcome);
    assert_eq!(vec![new_exe.to_path_buf(), new_exe.to_path_buf()], spawned);
    assert!(quit_asked.is_empty());

    let alive = std::cell::Cell::new(true);
    let mut spawn = |p: &Path| -> Result<(), String> {
        spawned.push(p.to_path_buf());
        Ok(())
    };
    let outcome = gateway_process::ensure_running_with(
        Some(&r),
        new_exe,
        &|_| alive.get(),
        &no_mutex,
        &mut |q| {
            quit_asked.push(q.pid);
            alive.set(false);
        },
        &mut spawn,
        Duration::from_secs(2),
    );
    assert_eq!(Ok(Outcome::Replaced), outcome);
    assert_eq!(vec![42], quit_asked);
    assert_eq!(3, spawned.len());

    let mut spawn = |p: &Path| -> Result<(), String> {
        spawned.push(p.to_path_buf());
        Ok(())
    };
    let starting = gateway_process::ensure_running_with(None, new_exe, &|_| false, &|| true, &mut |q| quit_asked.push(q.pid), &mut spawn, Duration::ZERO);
    assert_eq!(Ok(Outcome::Kept), starting, "a gateway still starting holds the mutex before it writes gateway.json");
    let revived =
        gateway_process::ensure_running_with(Some(&r), new_exe, &|_| false, &|| false, &mut |q| quit_asked.push(q.pid), &mut spawn, Duration::ZERO);
    assert_eq!(Ok(Outcome::Started), revived, "a crashed gateway that let go of the mutex is started again over its stale record");
    assert_eq!(4, spawned.len());
}

#[test]
fn a_spawn_that_fails_is_an_error_not_an_outcome() {
    let outcome = gateway_process::ensure_running_with(
        None,
        Path::new(r"C:\new\SessionDeck.exe"),
        &|_| false,
        &|| false,
        &mut |_| {},
        &mut |_| Err("no exe".into()),
        Duration::ZERO,
    );
    assert_eq!(Err("no exe".to_string()), outcome);
}

#[test]
fn a_damaged_or_missing_record_reads_as_none() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.json");
    assert!(gateway_process::read_record_from(&path).is_none());
    std::fs::write(&path, "{ nope").unwrap();
    assert!(gateway_process::read_record_from(&path).is_none());
    std::fs::write(&path, "\u{FEFF}{\"Pid\":5,\"StartTicks\":1,\"Port\":7420,\"Exe\":\"x\",\"AdminToken\":\"a\"}").unwrap();
    assert_eq!(5, gateway_process::read_record_from(&path).unwrap().pid);
}

#[test]
fn a_record_from_before_the_desktop_listener_reads_with_no_desktop_port_and_admin_goes_to_the_phone_port() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gateway.json");
    std::fs::write(&path, "{\"Pid\":5,\"StartTicks\":1,\"Port\":7420,\"Exe\":\"x\",\"AdminToken\":\"a\"}").unwrap();
    let old = gateway_process::read_record_from(&path).unwrap();
    assert_eq!((0, 7420), (old.desktop_port, old.admin_port()));

    assert!(gateway_process::write_record_to(&path, &GatewayRecord { desktop_port: 51000, ..record(6, 2, 0, "y", "b") }));
    let loopback_only = gateway_process::read_record_from(&path).unwrap();
    assert_eq!((0, 51000, 51000), (loopback_only.port, loopback_only.desktop_port, loopback_only.admin_port()));
    assert!(!std::fs::read_to_string(&path).unwrap().contains("AdminPort"));
    assert_eq!(51000, GatewayRecord { port: 7420, ..loopback_only }.admin_port());
}

#[test]
fn the_own_record_names_this_process_and_both_listeners() {
    let r = gateway_process::own_record(7420, 51000, "tok");
    assert_eq!(std::process::id() as i32, r.pid);
    assert_eq!((7420, 51000, "tok"), (r.port, r.desktop_port, r.admin_token.as_str()));
    assert!(gateway_process::is_alive(&r));
}

#[test]
fn relay_is_not_started_without_a_key() {
    let dir = tempfile::tempdir().unwrap();
    let mut no_key = Settings::default();
    no_key.gateway.relay.enabled = true;
    no_key.gateway.relay.key = "  ".into();
    assert!(gateway_process::start_relay(&no_key, 7420, dir.path(), None).is_none());

    let mut off = Settings::default();
    off.gateway.relay.enabled = false;
    off.gateway.relay.key = "ab".into();
    assert!(gateway_process::start_relay(&off, 7420, dir.path(), None).is_none());

    let mut on = Settings::default();
    on.gateway.relay.enabled = true;
    on.gateway.relay.key = "ab".into();
    let relay = gateway_process::start_relay(&on, 7420, dir.path(), Some(Arc::new(|_| {})));
    assert!(relay.is_some(), "a key and the switch on make a tunnel; nothing runs until it is started");
}
