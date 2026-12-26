#![allow(dead_code)]
//! `SessionDeck --start`: starts a session from a script or another agent (`SessionStartCli.cs`). It goes through the
//! running gateway when there is one, so the deck shows the session at once, and starts the host itself otherwise.
//! The answer is one JSON line on stdout, or `{"error": ...}` on stderr with exit code 1.

use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use sd_daemon::types::StartRequest;
use sd_protocol::GatewayRecord;

pub const USAGE: &str = "Usage: SessionDeck --start [--provider Agy|Claude|Codex|Heretic|OpenCode|Aeh|Shell] [--cwd <dir>] [--title <name>] [--prompt <text> | --prompt-file <path> | --prompt-stdin] [--model <id>] [--effort <level>] [--terminal]";

const POST_TIMEOUT: Duration = Duration::from_secs(15);

/// What the gateway said: whether it answered at all, and the host it started or why it did not.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GatewayOutcome {
    pub reachable: bool,
    pub ok: bool,
    pub host_id: String,
    pub error: Option<String>,
}

impl GatewayOutcome {
    fn unreachable() -> Self {
        Self { reachable: false, ok: false, host_id: String::new(), error: None }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DirectOutcome {
    pub ok: bool,
    pub host_id: String,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Dispatched {
    pub ok: bool,
    pub host_id: String,
    pub via: &'static str,
    pub error: Option<String>,
}

/// Where the parser reads what the arguments point at.
pub struct Sources<'a> {
    pub read_stdin: &'a dyn Fn() -> std::io::Result<String>,
    pub read_file: &'a dyn Fn(&str) -> std::io::Result<String>,
    pub current_dir: &'a dyn Fn() -> String,
}

impl Default for Sources<'_> {
    fn default() -> Self {
        Self { read_stdin: &read_stdin, read_file: &read_file, current_dir: &current_dir }
    }
}

/// The parts of the daemon the CLI needs: the running gateway (alive, or `None`), and a host started without it.
pub struct StartDeps<'a> {
    pub find_gateway: &'a dyn Fn() -> Option<GatewayRecord>,
    pub start_direct: &'a dyn Fn(&StartRequest) -> DirectOutcome,
}

/// Runs `--start` with the process's own console and streams.
pub fn run(args: &[String], deps: &StartDeps) -> i32 {
    attach_parent_console();
    run_with(args, &Sources::default(), deps, &post_to_gateway, &mut std::io::stdout(), &mut std::io::stderr())
}

pub fn run_with(
    args: &[String],
    sources: &Sources,
    deps: &StartDeps,
    post: &dyn Fn(&GatewayRecord, &StartRequest) -> GatewayOutcome,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        let _ = writeln!(out, "{USAGE}");
        return 0;
    }
    let request = match parse_args(args, sources) {
        Ok(r) => r,
        Err(e) => return write_error(err, &e),
    };
    let result = dispatch(&request, deps.find_gateway, post, deps.start_direct);
    if !result.ok {
        return write_error(err, result.error.as_deref().unwrap_or("failed to start session"));
    }
    let line = json!({ "hostId": result.host_id, "provider": request.provider, "cwd": request.cwd, "chat": request.chat, "via": result.via });
    let _ = writeln!(out, "{line}");
    0
}

pub fn parse_args(args: &[String], sources: &Sources) -> Result<StartRequest, String> {
    let (mut provider, mut cwd, mut name, mut prompt, mut model, mut effort) =
        ("Agy".to_string(), String::new(), String::new(), String::new(), String::new(), String::new());
    let mut chat = true;
    let mut prompt_sources = 0;
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let mut next = || -> Result<String, String> {
            i += 1;
            args.get(i).cloned().ok_or_else(|| format!("missing value for {flag}"))
        };
        match flag {
            "--provider" | "-p" => provider = next()?,
            "--cwd" | "-d" => cwd = next()?,
            "--title" | "--name" | "-t" => name = next()?,
            "--prompt" => {
                prompt = next()?;
                prompt_sources += 1;
            }
            "--prompt-file" => {
                let path = next()?;
                prompt = (sources.read_file)(&path).map_err(|e| e.to_string())?;
                prompt_sources += 1;
            }
            "--prompt-stdin" => {
                prompt = (sources.read_stdin)().map_err(|e| e.to_string())?;
                prompt_sources += 1;
            }
            "--model" | "-m" => model = next()?,
            "--effort" | "-e" => effort = next()?,
            "--terminal" => chat = false,
            "--chat" => chat = true,
            "--json" => {}
            other => return Err(format!("unknown option: {other}")),
        }
        i += 1;
    }
    if prompt_sources > 1 {
        return Err("specify at most one of --prompt, --prompt-file, or --prompt-stdin".into());
    }
    if cwd.trim().is_empty() {
        let current = (sources.current_dir)();
        cwd = if current.trim().is_empty() { sd_daemon::paths::user_home().to_string_lossy().into_owned() } else { current };
    }
    let cwd = full_path(cwd.trim())?;
    Ok(StartRequest {
        provider: provider.trim().into(),
        cwd,
        name: name.trim().into(),
        prompt: prompt.trim().into(),
        model: model.trim().into(),
        effort: effort.trim().into(),
        chat,
    })
}

/// Through the gateway when one is running and answers; started directly when none answers.
pub fn dispatch(
    request: &StartRequest,
    find_gateway: &dyn Fn() -> Option<GatewayRecord>,
    post_gateway: &dyn Fn(&GatewayRecord, &StartRequest) -> GatewayOutcome,
    start_direct: &dyn Fn(&StartRequest) -> DirectOutcome,
) -> Dispatched {
    if let Some(gateway) = find_gateway() {
        let r = post_gateway(&gateway, request);
        if r.reachable {
            return Dispatched { ok: r.ok, host_id: r.host_id, via: "gateway", error: r.error };
        }
    }
    let d = start_direct(request);
    Dispatched { ok: d.ok, host_id: d.host_id, via: "direct", error: d.error }
}

/// `POST /sessions` with the admin token, to the listener that serves admin requests.
pub fn post_to_gateway(gateway: &GatewayRecord, request: &StartRequest) -> GatewayOutcome {
    let port = gateway.admin_port();
    if port == 0 {
        return GatewayOutcome::unreachable();
    }
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return GatewayOutcome::unreachable() };
    runtime.block_on(post_async(port, &gateway.admin_token, request))
}

async fn post_async(port: u16, admin_token: &str, request: &StartRequest) -> GatewayOutcome {
    let Ok(client) = reqwest::Client::builder().timeout(POST_TIMEOUT).build() else { return GatewayOutcome::unreachable() };
    let body = serde_json::to_string(request).unwrap_or_else(|_| "{}".into());
    let sent = client
        .post(format!("http://127.0.0.1:{port}/sessions"))
        .header("Content-Type", "application/json; charset=utf-8")
        .header("X-Admin-Token", admin_token)
        .body(body)
        .send()
        .await;
    let Ok(response) = sent else { return GatewayOutcome::unreachable() };
    let status = response.status().as_u16();
    let Ok(text) = response.text().await else { return GatewayOutcome::unreachable() };
    let doc = serde_json::from_str::<Value>(&text).ok();
    if (200..300).contains(&status) {
        let host_id = doc.as_ref().and_then(|d| d.get("hostId")).and_then(Value::as_str).unwrap_or("").to_string();
        let ok = !host_id.is_empty();
        return GatewayOutcome { reachable: true, ok, host_id, error: (!ok).then(|| "gateway returned no hostId".into()) };
    }
    let error = doc
        .as_ref()
        .and_then(|d| d.get("error"))
        .and_then(Value::as_str)
        .filter(|e| !e.is_empty())
        .map_or_else(|| format!("gateway returned {status}"), str::to_string);
    GatewayOutcome { reachable: true, ok: false, host_id: String::new(), error: Some(error) }
}

/// The gateway's record as written beside the settings, alive or not; the caller checks its process.
pub fn read_gateway_record() -> Option<GatewayRecord> {
    let text = std::fs::read_to_string(sd_daemon::paths::gateway_record_path()).ok()?;
    serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()
}

pub fn write_error(err: &mut dyn Write, message: &str) -> i32 {
    let _ = writeln!(err, "{}", json!({ "error": message }));
    1
}

/// A full path as Windows resolves it against the current folder.
pub fn full_path(path: &str) -> Result<String, String> {
    std::path::absolute(Path::new(path)).map(|p| p.to_string_lossy().into_owned()).map_err(|e| e.to_string())
}

pub fn read_stdin() -> std::io::Result<String> {
    let mut bytes = Vec::new();
    std::io::stdin().read_to_end(&mut bytes)?;
    Ok(utf8_text(bytes))
}

pub fn read_file(path: &str) -> std::io::Result<String> {
    std::fs::read(path).map(utf8_text)
}

fn current_dir() -> String {
    std::env::current_dir().map(|d| d.to_string_lossy().into_owned()).unwrap_or_default()
}

/// UTF-8 with a byte-order mark dropped, as .NET reads text.
pub fn utf8_text(bytes: Vec<u8>) -> String {
    let body = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&bytes);
    String::from_utf8_lossy(body).into_owned()
}

/// A process built for the windows subsystem has no console: when neither stream is redirected, write to the console
/// of whoever started it.
pub fn attach_parent_console() {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        fn redirected(handle: std::os::windows::io::RawHandle, terminal: bool) -> bool {
            !handle.is_null() && !terminal
        }
        use std::io::IsTerminal;
        let out = redirected(std::io::stdout().as_raw_handle(), std::io::stdout().is_terminal());
        let err = redirected(std::io::stderr().as_raw_handle(), std::io::stderr().is_terminal());
        if !out && !err {
            // SAFETY: AttachConsole takes no pointers; failure (already attached, no parent console) is harmless.
            let _ = unsafe { windows::Win32::System::Console::AttachConsole(windows::Win32::System::Console::ATTACH_PARENT_PROCESS) };
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::{Arc, Mutex};

    use chrono::{DateTime, Utc};
    use sd_daemon::gateway_server::{DeviceRegistry, GatewayConfig, GatewayServer};
    use sd_daemon::types::PairedDevice;

    use super::*;

    fn home() -> String {
        sd_daemon::paths::user_home().to_string_lossy().into_owned()
    }

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn no_io() -> std::io::Result<String> {
        Err(std::io::Error::other("not read"))
    }

    fn sources<'a>(stdin: &'a dyn Fn() -> std::io::Result<String>, file: &'a dyn Fn(&str) -> std::io::Result<String>, dir: &'a dyn Fn() -> String) -> Sources<'a> {
        Sources { read_stdin: stdin, read_file: file, current_dir: dir }
    }

    #[test]
    fn defaults_to_an_agy_chat_in_the_current_directory() {
        let h = home();
        let dir = || h.clone();
        let req = parse_args(&[], &sources(&no_io, &|_| no_io(), &dir)).unwrap();
        assert_eq!(
            (req.provider.as_str(), req.cwd.as_str(), req.name.as_str(), req.prompt.as_str(), req.model.as_str(), req.effort.as_str(), req.chat),
            ("Agy", h.as_str(), "", "", "", "", true)
        );
        let empty = || "  ".to_string();
        assert_eq!(parse_args(&[], &sources(&no_io, &|_| no_io(), &empty)).unwrap().cwd, h);
    }

    #[test]
    fn parses_flags_and_prompt_sources_cleanly() {
        let h = home();
        let dir = || h.clone();
        let inline = parse_args(
            &args(&["--provider", "Claude", "--cwd", &h, "--title", "Auth fix", "--prompt", "Investigate token refresh", "--model", "opus", "--effort", "high"]),
            &sources(&no_io, &|_| no_io(), &dir),
        )
        .unwrap();
        assert_eq!(
            (inline.provider.as_str(), inline.cwd.as_str(), inline.name.as_str(), inline.prompt.as_str(), inline.model.as_str(), inline.effort.as_str(), inline.chat),
            ("Claude", h.as_str(), "Auth fix", "Investigate token refresh", "opus", "high", true)
        );

        let file = |p: &str| if p == "handoff.md" { Ok("line 1\nline 2\n".to_string()) } else { Err(std::io::Error::other("missing")) };
        let from_file = parse_args(&args(&["--cwd", &h, "--prompt-file", "handoff.md", "--terminal"]), &sources(&no_io, &file, &dir)).unwrap();
        assert_eq!((from_file.provider.as_str(), from_file.cwd.as_str(), from_file.prompt.as_str(), from_file.chat), ("Agy", h.as_str(), "line 1\nline 2", false));

        let stdin = || Ok("  continue here  ".to_string());
        let from_stdin = parse_args(&args(&["--cwd", &h, "--prompt-stdin"]), &sources(&stdin, &|_| no_io(), &dir)).unwrap();
        assert_eq!(from_stdin.prompt, "continue here");
    }

    #[test]
    fn rejects_unknown_flags_missing_values_and_multiple_prompt_sources() {
        let d = || home();
        let s = sources(&no_io, &|_| no_io(), &d);
        assert!(parse_args(&args(&["--bogus"]), &s).unwrap_err().contains("unknown option"));
        assert!(parse_args(&args(&["--prompt"]), &s).unwrap_err().contains("missing value"));
        let stdin = || Ok("b".to_string());
        let s2 = sources(&stdin, &|_| no_io(), &d);
        assert!(parse_args(&args(&["--prompt", "a", "--prompt-stdin"]), &s2).unwrap_err().contains("at most one"));
        assert_eq!(parse_args(&args(&["--prompt-file", "x"]), &s).unwrap_err(), "not read");
    }

    #[test]
    fn a_relative_cwd_is_made_full() {
        let d = || home();
        let req = parse_args(&args(&["--cwd", " sub\\dir "]), &sources(&no_io, &|_| no_io(), &d)).unwrap();
        assert!(Path::new(&req.cwd).is_absolute(), "{}", req.cwd);
        assert!(req.cwd.ends_with("sub\\dir") || req.cwd.ends_with("sub/dir"), "{}", req.cwd);
    }

    struct NoDevices;

    impl DeviceRegistry for NoDevices {
        fn devices(&self) -> Vec<PairedDevice> {
            Vec::new()
        }
        fn issue_pairing_code(&self, _now: DateTime<Utc>) -> String {
            String::new()
        }
        fn code_expires_utc(&self) -> Option<DateTime<Utc>> {
            None
        }
        fn redeem(&self, _code: &str, _name: &str, _now: DateTime<Utc>) -> Option<(String, PairedDevice)> {
            None
        }
        fn authenticate(&self, _token: Option<&str>, _now: DateTime<Utc>) -> Option<PairedDevice> {
            None
        }
        fn revoke(&self, _id: &str) -> bool {
            false
        }
    }

    const ADMIN: &str = "test-admin-token";

    /// A gateway on its own runtime thread, so the CLI's blocking client can call it from the test thread.
    struct Served {
        runtime: tokio::runtime::Runtime,
        server: Arc<GatewayServer>,
        received: Arc<Mutex<Option<StartRequest>>>,
    }

    fn serve(port: i32, desktop_port: i32, host_id: &'static str) -> Served {
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let received: Arc<Mutex<Option<StartRequest>>> = Arc::default();
        let r = received.clone();
        let server = runtime.block_on(async {
            let mut config = GatewayConfig::new(Arc::new(NoDevices), Arc::new(Vec::new), Arc::new(|_| None), ADMIN);
            config.bind = IpAddr::V4(Ipv4Addr::LOCALHOST);
            config.port = port;
            config.desktop_port = desktop_port;
            let server = GatewayServer::new(config);
            server.hooks().start_session = Some(Arc::new(move |req| {
                *r.lock().unwrap() = Some(req);
                Some(host_id.to_string())
            }));
            server.start().await.unwrap();
            server
        });
        Served { runtime, server, received }
    }

    fn record(port: u16, desktop_port: u16, token: &str) -> GatewayRecord {
        serde_json::from_value(json!({ "Pid": std::process::id(), "StartTicks": 0, "Port": port, "Exe": "", "AdminToken": token, "DesktopPort": desktop_port })).unwrap()
    }

    fn never(_: &StartRequest) -> DirectOutcome {
        panic!("should not fall back")
    }

    #[test]
    fn posts_to_a_running_gateway_with_admin_token_and_falls_back_when_offline() {
        let served = serve(0, -1, "host12345678");
        let gw = record(served.server.port(), 0, ADMIN);
        let req = StartRequest { provider: "Agy".into(), cwd: home(), name: "Continue work".into(), prompt: "Pick up from step 3".into(), chat: true, ..Default::default() };
        let r = dispatch(&req, &|| Some(gw.clone()), &post_to_gateway, &never);
        assert!(r.ok, "{:?}", r.error);
        assert_eq!((r.host_id.as_str(), r.via), ("host12345678", "gateway"));
        assert_eq!(served.received.lock().unwrap().clone(), Some(req.clone()));

        let fallback = dispatch(&req, &|| None, &post_to_gateway, &|_| DirectOutcome { ok: true, host_id: "direct999999".into(), error: None });
        assert_eq!(fallback, Dispatched { ok: true, host_id: "direct999999".into(), via: "direct", error: None });

        let refused = dispatch(&StartRequest { provider: " ".into(), ..req }, &|| Some(gw.clone()), &post_to_gateway, &never);
        assert_eq!((refused.ok, refused.via, refused.error.as_deref()), (false, "gateway", Some("provider and cwd are required")));
        served.runtime.block_on(served.server.shutdown());
    }

    #[test]
    fn posts_through_the_desktop_listener_when_phones_are_off() {
        let served = serve(-1, 0, "host87654321");
        assert_eq!(served.server.port(), 0);
        let gw = record(0, served.server.desktop_port(), ADMIN);
        let req = StartRequest { provider: "Claude".into(), cwd: home(), name: "Loopback only".into(), ..Default::default() };
        let r = dispatch(&req, &|| Some(gw.clone()), &post_to_gateway, &never);
        assert!(r.ok, "{:?}", r.error);
        assert_eq!((r.host_id.as_str(), r.via), ("host87654321", "gateway"));
        assert_eq!(served.received.lock().unwrap().clone(), Some(req.clone()));

        let wrong = post_to_gateway(&record(0, served.server.desktop_port(), "nope"), &req);
        assert_eq!((wrong.reachable, wrong.ok, wrong.error.as_deref()), (true, false, Some("gateway returned 401")));
        served.runtime.block_on(served.server.shutdown());
    }

    #[test]
    fn a_gateway_that_does_not_answer_is_unreachable_and_the_host_starts_directly() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let req = StartRequest { provider: "Agy".into(), ..Default::default() };
        assert_eq!(post_to_gateway(&record(port, 0, ADMIN), &req), GatewayOutcome::unreachable());
        assert_eq!(post_to_gateway(&record(0, 0, ADMIN), &req), GatewayOutcome::unreachable());
        let r = dispatch(&req, &|| Some(record(port, 0, ADMIN)), &post_to_gateway, &|_| DirectOutcome { ok: false, host_id: String::new(), error: Some("unknown provider or folder".into()) });
        assert_eq!((r.ok, r.via, r.error.as_deref()), (false, "direct", Some("unknown provider or folder")));
    }

    #[test]
    fn run_writes_one_json_line_to_stdout_or_the_error_to_stderr() {
        let h = home();
        let dir = || h.clone();
        let s = sources(&no_io, &|_| no_io(), &dir);
        let deps = StartDeps { find_gateway: &|| None, start_direct: &|r| DirectOutcome { ok: r.provider == "Agy", host_id: "abc".into(), error: Some("nope".into()) } };
        let unreachable = |_: &GatewayRecord, _: &StartRequest| GatewayOutcome::unreachable();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_with(&args(&["--title", "x"]), &s, &deps, &unreachable, &mut out, &mut err), 0);
        let line: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(line, json!({ "hostId": "abc", "provider": "Agy", "cwd": h, "chat": true, "via": "direct" }));
        assert!(err.is_empty());

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_with(&args(&["-p", "Codex"]), &s, &deps, &unreachable, &mut out, &mut err), 1);
        assert_eq!(String::from_utf8(err).unwrap().trim(), r#"{"error":"nope"}"#);
        assert!(out.is_empty());

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_with(&args(&["--wat"]), &s, &deps, &unreachable, &mut out, &mut err), 1);
        assert_eq!(String::from_utf8(err).unwrap().trim(), r#"{"error":"unknown option: --wat"}"#);

        let (mut out, mut err) = (Vec::new(), Vec::new());
        assert_eq!(run_with(&args(&["--bogus", "--help"]), &s, &deps, &unreachable, &mut out, &mut err), 0);
        assert_eq!(String::from_utf8(out).unwrap().trim(), USAGE);
    }

    #[test]
    fn text_read_from_a_file_loses_its_byte_order_mark() {
        assert_eq!(utf8_text(b"\xEF\xBB\xBFhi".to_vec()), "hi");
        assert_eq!(utf8_text(b"hi".to_vec()), "hi");
    }
}
