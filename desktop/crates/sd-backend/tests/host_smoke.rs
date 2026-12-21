//! The built `SessionDeck.exe --host` as the deck starts it: a spec on stdin, `ready` on stdout, a record in the
//! hosts folder, and a terminal a viewer can attach to and read. Everything lives under a temporary folder.

#![cfg(windows)]

use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use sd_host::{HostRecord, HostSpec};
use serde_json::Value;
use tokio_tungstenite::tungstenite::Message;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const ID: &str = "smoketest0001";
const MARK: &str = "rust-backend-ok";

/// Ends the host however the test ends, so a failed assertion never leaves it running.
struct Guard(Child);

impl Drop for Guard {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

/// Terminal output with escape sequences and whitespace taken out: ConPTY draws runs of spaces as cursor moves.
fn plain(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.next() {
                Some('[') => {
                    for c in chars.by_ref() {
                        if ('\x40'..='\x7e').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    while let Some(c) = chars.next() {
                        if c == '\x07' || (c == '\x1b' && chars.next_if_eq(&'\\').is_some()) {
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if !c.is_whitespace() {
            out.push(c);
        }
    }
    out
}

fn wait_for_file(path: &Path, within: Duration) -> HostRecord {
    let deadline = Instant::now() + within;
    loop {
        if let Ok(text) = std::fs::read_to_string(path)
            && let Ok(record) = serde_json::from_str::<HostRecord>(text.trim_start_matches('\u{FEFF}'))
            && record.port > 0
        {
            return record;
        }
        assert!(Instant::now() < deadline, "no host record at {}", path.display());
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn the_backend_exe_hosts_a_command_and_streams_its_output_to_a_viewer() {
    let dir = tempfile::tempdir().unwrap();
    let hosts_dir = dir.path().join("hosts");
    let spec = HostSpec {
        id: ID.into(),
        session_id: String::new(),
        provider: "Shell".into(),
        command_line: format!("cmd.exe /d /c \"ping -n 3 127.0.0.1 >nul & echo {MARK}\""),
        cwd: dir.path().to_string_lossy().into_owned(),
        hosts_dir: hosts_dir.to_string_lossy().into_owned(),
        ..HostSpec::default()
    };

    let child = Command::new(env!("CARGO_BIN_EXE_SessionDeck"))
        .arg("--host")
        .env("SD_DATA_DIR", dir.path())
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .expect("start the backend exe");
    let mut host = Guard(child);
    {
        let mut stdin = host.0.stdin.take().unwrap();
        stdin.write_all(serde_json::to_string(&spec).unwrap().as_bytes()).unwrap();
    }

    let stdout = host.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = BufReader::new(stdout).read_line(&mut line);
        let _ = tx.send(line);
    });
    let ready = rx.recv_timeout(Duration::from_secs(20)).expect("ready within 20 s");
    assert_eq!("ready", ready.trim_end());

    let record = wait_for_file(&hosts_dir.join(format!("{ID}.json")), Duration::from_secs(10));
    assert_eq!(ID, record.id);
    assert!(!record.token.is_empty());
    assert_eq!(host.0.id(), record.host_pid);

    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let url = format!("ws://127.0.0.1:{}/attach?token={}&after=0", record.port, record.token);
    let (output, snapshot) = rt.block_on(async {
        let (mut ws, _) = tokio::time::timeout(Duration::from_secs(10), tokio_tungstenite::connect_async(url)).await.expect("attach in time").expect("attach");
        let mut output = Vec::new();
        let mut snapshot = Value::Null;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while !plain(&output).contains(MARK) {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(left, ws.next()).await {
                Ok(Some(Ok(Message::Binary(b)))) => output.extend_from_slice(&b),
                Ok(Some(Ok(Message::Text(t)))) => {
                    let frame: Value = serde_json::from_str(t.as_str()).unwrap();
                    if frame["type"] == "snapshot" {
                        snapshot = frame;
                    }
                }
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(_)) | None) | Err(_) => break,
            }
        }
        (output, snapshot)
    });
    assert_eq!("snapshot", snapshot["type"], "the host greets a viewer with its snapshot");
    assert!(plain(&output).contains(MARK), "no {MARK} in the terminal output: {:?}", String::from_utf8_lossy(&output));

    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = host.0.try_wait().unwrap() {
            break status;
        }
        assert!(Instant::now() < deadline, "the host did not exit after its command did");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "the host exited with {status}");
}
