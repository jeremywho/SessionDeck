mod common;

use std::cell::Cell;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::time::Duration;

use common::MockHttp;
use sd_client::discover::{candidates_from, data_dir_from, is_session_marker};
use sd_client::{ClientError, DaemonEndpoint, ensure_daemon_with, live_endpoint, probe_health, read_gateway_record, stop_daemon};

fn write_record(dir: &Path, port: u16, desktop_port: Option<u16>, token: &str) {
    let desktop = desktop_port.map(|p| format!(",\n  \"DesktopPort\": {p}")).unwrap_or_default();
    let json = format!(
        "{{\n  \"Pid\": 41236,\n  \"StartTicks\": 639012345678901234,\n  \"Port\": {port},\n  \"Exe\": \"C:\\\\SessionDeck\\\\SessionDeck.exe\",\n  \"AdminToken\": \"{token}\"{desktop}\n}}"
    );
    std::fs::write(dir.join("gateway.json"), json).unwrap();
}

async fn health_server(status: u16) -> MockHttp {
    MockHttp::start(move |r| if r.path() == "/health" && r.method == "GET" { (status, None) } else { (404, None) }).await
}

fn free_port() -> u16 {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    probe.local_addr().unwrap().port()
}

#[test]
fn reads_a_current_record_and_prefers_desktop_port() {
    let dir = tempfile::tempdir().unwrap();
    write_record(dir.path(), 7420, Some(51234), "abc");
    let record = read_gateway_record(dir.path()).unwrap().unwrap();
    assert_eq!((record.pid, record.port, record.desktop_port), (41236, 7420, 51234));
    assert_eq!(record.exe, "C:\\SessionDeck\\SessionDeck.exe");
    assert_eq!(
        DaemonEndpoint::from_record(&record),
        Some(DaemonEndpoint { port: 51234, admin_token: "abc".into(), pid: 41236 })
    );
}

#[test]
fn reads_an_older_record_without_desktop_port() {
    let dir = tempfile::tempdir().unwrap();
    write_record(dir.path(), 7420, None, "abc");
    let record = read_gateway_record(dir.path()).unwrap().unwrap();
    assert_eq!(record.desktop_port, 0);
    assert_eq!(DaemonEndpoint::from_record(&record).unwrap().port, 7420);
}

#[test]
fn a_record_with_no_port_or_token_names_no_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    write_record(dir.path(), 0, Some(0), "abc");
    assert_eq!(DaemonEndpoint::from_record(&read_gateway_record(dir.path()).unwrap().unwrap()), None);
    write_record(dir.path(), 0, Some(5000), "");
    assert_eq!(DaemonEndpoint::from_record(&read_gateway_record(dir.path()).unwrap().unwrap()), None);
}

#[test]
fn missing_bom_and_malformed_records() {
    let dir = tempfile::tempdir().unwrap();
    assert!(read_gateway_record(dir.path()).unwrap().is_none());

    let mut with_bom = b"\xEF\xBB\xBF".to_vec();
    with_bom.extend_from_slice(br#"{"Pid":7,"StartTicks":1,"Port":7420,"Exe":"x.exe","AdminToken":"t","DesktopPort":50001}"#);
    std::fs::write(dir.path().join("gateway.json"), with_bom).unwrap();
    assert_eq!(read_gateway_record(dir.path()).unwrap().unwrap().desktop_port, 50001);

    std::fs::write(dir.path().join("gateway.json"), r#"{"pid":7,"startTicks":1,"port":7420,"exe":"x","adminToken":"t"}"#).unwrap();
    assert!(matches!(read_gateway_record(dir.path()), Err(ClientError::Json(_))));
    std::fs::write(dir.path().join("gateway.json"), "{\"Pid\":7,").unwrap();
    assert!(matches!(read_gateway_record(dir.path()), Err(ClientError::Json(_))));
}

#[test]
fn data_dir_honours_sd_data_dir_then_appdata() {
    let appdata = Some(OsString::from("C:\\Users\\u\\AppData\\Roaming"));
    assert_eq!(data_dir_from(Some("D:\\scratch".into()), appdata.clone()), Some(PathBuf::from("D:\\scratch")));
    assert_eq!(data_dir_from(Some(OsString::new()), appdata.clone()), Some(PathBuf::from("C:\\Users\\u\\AppData\\Roaming").join("SessionDeck")));
    assert_eq!(data_dir_from(None, appdata), Some(PathBuf::from("C:\\Users\\u\\AppData\\Roaming").join("SessionDeck")));
    assert_eq!(data_dir_from(None, Some(OsString::new())), None);
    assert_eq!(data_dir_from(None, None), None);
}

#[test]
fn backend_candidates_run_hint_sibling_installed() {
    let found = candidates_from(
        Some(Path::new("D:\\dev\\SessionDeck.exe")),
        Some(PathBuf::from("C:\\apps\\SessionDeckDesktop.exe")),
        Some("C:\\Users\\u\\AppData\\Local".into()),
    );
    assert_eq!(
        found,
        vec![
            PathBuf::from("D:\\dev\\SessionDeck.exe"),
            PathBuf::from("C:\\apps").join("SessionDeck.exe"),
            PathBuf::from("C:\\Users\\u\\AppData\\Local").join("Programs").join("SessionDeck").join("SessionDeck.exe"),
        ]
    );
    let promoted = candidates_from(None, Some(PathBuf::from("C:\\apps").join("SessionDeck.exe")), None);
    assert!(promoted.is_empty(), "the client never starts itself as the daemon: {promoted:?}");
}

#[test]
fn session_markers_match_the_hosts_list() {
    for name in ["CLAUDECODE", "claudecode", "CLAUDE_CODE_ENTRYPOINT", "CLAUDE_PID", "CLAUDE_EFFORT", "CLAUDE_PLUGIN_DATA", "CODEX_THREAD_ID"] {
        assert!(is_session_marker(OsStr::new(name)), "{name}");
    }
    for name in ["ANTHROPIC_BASE_URL", "CLAUDE", "PATH", "CODEX_HOME", "SD_DATA_DIR"] {
        assert!(!is_session_marker(OsStr::new(name)), "{name}");
    }
}

#[tokio::test]
async fn health_wants_204() {
    let up = health_server(204).await;
    assert!(probe_health(&DaemonEndpoint { port: up.port, admin_token: "t".into(), pid: 1 }).await);
    let wrong = health_server(200).await;
    assert!(!probe_health(&DaemonEndpoint { port: wrong.port, admin_token: "t".into(), pid: 1 }).await);
    assert!(!probe_health(&DaemonEndpoint { port: free_port(), admin_token: "t".into(), pid: 1 }).await);
}

#[tokio::test]
async fn a_healthy_daemon_is_used_without_starting_another() {
    let up = health_server(204).await;
    let dir = tempfile::tempdir().unwrap();
    write_record(dir.path(), 0, Some(up.port), "live");
    assert_eq!(live_endpoint(dir.path()).await.unwrap().admin_token, "live");
    let endpoint = ensure_daemon_with(dir.path(), &[], Duration::from_millis(200), |_: &Path, _: &Path| -> sd_client::Result<u32> {
        panic!("started a daemon while one answers")
    })
    .await
    .unwrap();
    assert_eq!(endpoint, DaemonEndpoint { port: up.port, admin_token: "live".into(), pid: 41236 });
}

#[tokio::test]
async fn no_backend_exe_is_daemon_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope").join("SessionDeck.exe");
    let started = Cell::new(false);
    let result = ensure_daemon_with(dir.path(), std::slice::from_ref(&missing), Duration::from_millis(200), |_: &Path, _: &Path| {
        started.set(true);
        Ok(1)
    })
    .await;
    match result {
        Err(ClientError::DaemonUnavailable(message)) => assert!(message.contains("nope"), "{message}"),
        other => panic!("{other:?}"),
    }
    assert!(!started.get());
}

#[tokio::test]
async fn a_dead_record_starts_the_first_existing_candidate_and_waits_for_health() {
    let dir = tempfile::tempdir().unwrap();
    write_record(dir.path(), 0, Some(free_port()), "stale");
    let exe = dir.path().join("SessionDeck.exe");
    std::fs::write(&exe, b"").unwrap();
    let candidates = vec![dir.path().join("missing.exe"), exe.clone()];
    let up = health_server(204).await;
    let port = up.port;
    let data_dir = dir.path().to_path_buf();

    let endpoint = ensure_daemon_with(dir.path(), &candidates, Duration::from_secs(5), |spawned: &Path, data: &Path| {
        assert_eq!(spawned, exe.as_path());
        assert_eq!(data, data_dir.as_path());
        let data = data.to_path_buf();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            write_record(&data, 0, Some(port), "fresh");
        });
        Ok(4242)
    })
    .await
    .unwrap();
    assert_eq!(endpoint.port, port);
    assert_eq!(endpoint.admin_token, "fresh");
}

#[tokio::test]
async fn a_daemon_that_never_answers_times_out() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("SessionDeck.exe");
    std::fs::write(&exe, b"").unwrap();
    let begun = std::time::Instant::now();
    let result = ensure_daemon_with(dir.path(), &[exe], Duration::from_millis(500), |_: &Path, _: &Path| Ok(1)).await;
    assert!(matches!(result, Err(ClientError::DaemonUnavailable(_))), "{result:?}");
    assert!(begun.elapsed() >= Duration::from_millis(500));
}

#[tokio::test]
async fn a_failed_spawn_is_returned() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("SessionDeck.exe");
    std::fs::write(&exe, b"").unwrap();
    let result = ensure_daemon_with(dir.path(), &[exe], Duration::from_millis(500), |_: &Path, _: &Path| {
        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied).into())
    })
    .await;
    assert!(matches!(result, Err(ClientError::Io(_))), "{result:?}");
}

#[test]
fn spawn_daemon_starts_a_windowless_process() {
    let system_root = std::env::var_os("SystemRoot").expect("SystemRoot is set on Windows");
    let harmless = PathBuf::from(system_root).join("System32").join("whoami.exe");
    let dir = tempfile::tempdir().unwrap();
    let pid = sd_client::spawn_daemon(&harmless, dir.path()).unwrap();
    assert!(pid > 0);
}

/// A daemon whose `/health` answers until `/admin/quit` arrives with the token, unless it ignores the request.
async fn quitting_daemon(token: &'static str, obeys: bool) -> MockHttp {
    let quit = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    MockHttp::start(move |r| match (r.method.as_str(), r.path()) {
        ("GET", "/health") if quit.load(std::sync::atomic::Ordering::SeqCst) => (503, None),
        ("GET", "/health") => (204, None),
        ("POST", "/admin/quit") if r.header("X-Admin-Token") == Some(token) => {
            if obeys {
                quit.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            (204, None)
        }
        ("POST", "/admin/quit") => (401, None),
        _ => (404, None),
    })
    .await
}

#[tokio::test]
async fn stopping_the_daemon_posts_quit_with_the_token_and_waits_for_health_to_go() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = quitting_daemon("s3cret", true).await;
    write_record(dir.path(), 7420, Some(daemon.port), "s3cret");
    assert!(stop_daemon(dir.path(), Duration::from_secs(2)).await);
    let seen = daemon.taken();
    let quit = seen.iter().find(|r| r.path() == "/admin/quit").expect("quit was asked for");
    assert_eq!((quit.method.as_str(), quit.header("X-Admin-Token")), ("POST", Some("s3cret")));
    assert!(seen.iter().any(|r| r.path() == "/health"), "it checked the daemon went");
    assert!(seen.iter().all(|r| r.path() == "/admin/quit" || r.path() == "/health"), "nothing else is touched: {seen:?}");
}

#[tokio::test]
async fn a_daemon_that_stays_up_is_given_up_on_within_the_wait() {
    let dir = tempfile::tempdir().unwrap();
    let daemon = quitting_daemon("s3cret", false).await;
    write_record(dir.path(), 7420, Some(daemon.port), "s3cret");
    let started = std::time::Instant::now();
    assert!(!stop_daemon(dir.path(), Duration::from_millis(400)).await);
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
}

#[tokio::test]
async fn no_record_or_a_daemon_already_down_is_a_daemon_stopped() {
    let dir = tempfile::tempdir().unwrap();
    assert!(stop_daemon(dir.path(), Duration::from_millis(500)).await);
    write_record(dir.path(), 7420, Some(free_port()), "s3cret");
    let started = std::time::Instant::now();
    assert!(stop_daemon(dir.path(), Duration::from_millis(500)).await);
    assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
}

#[test]
fn stage_daemon_exe_copies_into_stamped_host_bin_folder() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("SessionDeck.exe");
    std::fs::write(&src, b"binary-bytes").unwrap();
    let staged = sd_client::discover::stage_daemon_exe(&src, dir.path()).unwrap();
    assert!(staged.is_file());
    assert!(staged.starts_with(dir.path().join("host-bin")));
    assert_eq!(std::fs::read(&staged).unwrap(), b"binary-bytes");
    assert_eq!(staged, sd_client::discover::staged_exe_path(&src, dir.path()).unwrap());
}

#[tokio::test]
async fn ensure_daemon_replaces_a_live_daemon_running_from_a_different_exe() {
    let dir = tempfile::tempdir().unwrap();
    let old = quitting_daemon("old-tok", true).await;
    write_record(dir.path(), 7420, Some(old.port), "old-tok");
    let new_exe = dir.path().join("host-bin").join("999").join("SessionDeck.exe");
    std::fs::create_dir_all(new_exe.parent().unwrap()).unwrap();
    std::fs::write(&new_exe, b"new").unwrap();
    let fresh = health_server(204).await;
    let fresh_port = fresh.port;
    let fresh_exe = new_exe.clone();

    let endpoint = ensure_daemon_with(
        dir.path(),
        std::slice::from_ref(&new_exe),
        Duration::from_secs(5),
        move |spawned: &Path, data: &Path| {
            assert_eq!(spawned, fresh_exe.as_path());
            let data = data.to_path_buf();
            let exe_json = serde_json::to_string(&fresh_exe.to_string_lossy().into_owned()).unwrap();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                let json = format!(
                    "{{\n  \"Pid\": 99999,\n  \"StartTicks\": 639012345678901235,\n  \"Port\": 7420,\n  \"Exe\": {exe_json},\n  \"AdminToken\": \"new-tok\",\n  \"DesktopPort\": {fresh_port}\n}}"
                );
                std::fs::write(data.join("gateway.json"), json).unwrap();
            });
            Ok(99999)
        },
    )
    .await
    .unwrap();

    assert_eq!(endpoint.port, fresh_port);
    assert_eq!(endpoint.admin_token, "new-tok");
    assert_eq!(endpoint.pid, 99999);
    assert!(old.taken().iter().any(|r| r.path() == "/admin/quit"), "old daemon was asked to quit");
}
