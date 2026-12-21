#![allow(dead_code)]
//! `SessionDeck --hook <port> <token>`: a CLI hook forwards the event JSON on stdin to its session's host. It never
//! fails the CLI: every error is swallowed and the exit code is 0.

use std::io::Read;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(3);

pub fn hook_url(port: &str, token: &str) -> String {
    format!("http://127.0.0.1:{port}/hook?token={token}")
}

/// Runs the hook for `--hook <port> <token>`; any other shape of arguments does nothing.
pub fn run(args: &[String]) -> i32 {
    if let [port, token] = args {
        let mut body = Vec::new();
        if std::io::stdin().read_to_end(&mut body).is_ok() {
            forward(port, token, String::from_utf8_lossy(&body).into_owned());
        }
    }
    0
}

/// Posts the event, waiting at most three seconds; the answer and any error are ignored.
pub fn forward(port: &str, token: &str, body: String) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
    let url = hook_url(port, token);
    runtime.block_on(async move {
        let Ok(client) = reqwest::Client::builder().timeout(TIMEOUT).build() else { return };
        let _ = client.post(url).header("Content-Type", "application/json; charset=utf-8").body(body).send().await;
    });
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::time::Instant;

    use super::*;

    #[test]
    fn the_event_reaches_the_host_as_posted_json() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut head = Vec::new();
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = v.trim().parse().unwrap();
                }
                head.push(line);
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let mut stream = stream;
            stream.write_all(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n").unwrap();
            (head, String::from_utf8(body).unwrap())
        });
        forward(&port.to_string(), "TOK", r#"{"hook_event_name":"Stop"}"#.into());
        let (head, body) = server.join().unwrap();
        assert!(head[0].starts_with("POST /hook?token=TOK HTTP/1.1"), "{}", head[0]);
        assert!(head.iter().any(|h| h.to_ascii_lowercase().starts_with("content-type: application/json")));
        assert_eq!(body, r#"{"hook_event_name":"Stop"}"#);
    }

    #[test]
    fn a_host_that_is_gone_or_silent_costs_at_most_the_timeout() {
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = closed.local_addr().unwrap().port();
        drop(closed);
        forward(&dead.to_string(), "x", "{}".into());
        forward("not-a-port", "x", "{}".into());

        let silent = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = silent.local_addr().unwrap().port();
        let started = Instant::now();
        forward(&port.to_string(), "x", "{}".into());
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(2500) && took < Duration::from_secs(10), "{took:?}");
        drop(silent);
    }

    #[test]
    fn other_argument_shapes_do_nothing_and_still_succeed() {
        assert_eq!(run(&[]), 0);
        assert_eq!(run(&["1".into()]), 0);
        assert_eq!(run(&["1".into(), "2".into(), "3".into()]), 0);
    }
}
