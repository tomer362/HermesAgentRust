#![forbid(unsafe_code)]

//! Codex Responses issuer/model replay drop and the `invalid_encrypted_content` retry ladder
//! through the CLI against a loopback server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::Command;
use std::thread;
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::tempdir;

fn read_request(socket: &TcpStream) -> Value {
    let mut reader = BufReader::new(socket);
    let headers: Vec<_> = (&mut reader)
        .lines()
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty())
        .collect();
    let length = headers
        .iter()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().unwrap())
        })
        .unwrap_or(0);
    let mut request = vec![0; length];
    reader.read_exact(&mut request).unwrap();
    serde_json::from_slice(&request).unwrap()
}

fn respond(socket: &mut TcpStream, status: &str, body: &Value) {
    let body = body.to_string();
    write!(
        socket,
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
}

fn run_chat(
    home: &std::path::Path,
    base: &str,
    model: &str,
    resume: Option<&str>,
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command
        .env("HERMES_RESPONSES_API_KEY", "test-only-key")
        .arg("--state-dir")
        .arg(home)
        .args(["chat", "-q", "Hi"]);
    if let Some(id) = resume {
        command.args(["--resume", id]);
    }
    command.args([
        "--model",
        model,
        "--base-url",
        base,
        "--api-mode",
        "codex_responses",
        "--fixture-tools",
        "--json",
    ]);
    command.output().unwrap()
}

fn committed(output: &std::process::Output) -> Value {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

#[test]
fn same_endpoint_model_switch_drops_foreign_reasoning() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        for turn in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = read_request(&socket);
            seen.push(request);
            let reply = if turn == 0 {
                json!({
                    "status": "completed",
                    "output": [
                        {"type":"reasoning","id":"rs_1","encrypted_content":"blob-a","summary":[]},
                        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"first"}]}
                    ]
                })
            } else {
                json!({
                    "status": "completed",
                    "output": [
                        {"type":"message","role":"assistant","content":[{"type":"output_text","text":"second"}]}
                    ]
                })
            };
            respond(&mut socket, "200 OK", &reply);
        }
        seen
    });
    let home = tempdir().unwrap();
    let first = committed(&run_chat(home.path(), &base, "gpt-5.4", None));
    let session = first["session_id"].as_str().unwrap().to_owned();

    let second = committed(&run_chat(home.path(), &base, "gpt-5.7-sol", Some(&session)));
    assert_eq!(second["response"], "second");
    let requests = server.join().unwrap();
    assert!(
        requests[1]["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["type"] != "reasoning"),
        "foreign-model encrypted reasoning leaked: {}",
        requests[1]["input"]
    );
}

#[test]
fn invalid_encrypted_content_400_strips_reasoning_and_retries_once() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        for turn in 0..3 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let request = read_request(&socket);
            seen.push(request);
            match turn {
                0 => {
                    let reply = json!({
                        "status": "completed",
                        "output": [
                            {"type":"reasoning","id":"rs_1","encrypted_content":"stale-blob","summary":[]},
                            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"first"}]}
                        ]
                    });
                    respond(&mut socket, "200 OK", &reply);
                }
                1 => {
                    let reply = json!({
                        "error": {
                            "code": "invalid_encrypted_content",
                            "message": "The encrypted content for item rs_1 could not be verified."
                        }
                    });
                    respond(&mut socket, "400 Bad Request", &reply);
                }
                _ => {
                    let reply = json!({
                        "status": "completed",
                        "output": [
                            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"recovered"}]}
                        ]
                    });
                    respond(&mut socket, "200 OK", &reply);
                }
            }
        }
        seen
    });
    let home = tempdir().unwrap();
    let first = committed(&run_chat(home.path(), &base, "gpt-5.4", None));
    let session = first["session_id"].as_str().unwrap().to_owned();
    let retried = committed(&run_chat(home.path(), &base, "gpt-5.4", Some(&session)));
    assert_eq!(retried["response"], "recovered");
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 3);
    let has_reasoning = |request: &Value| {
        request["input"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "reasoning")
    };
    assert!(has_reasoning(&requests[1]), "stale blob must be sent first");
    assert!(
        !has_reasoning(&requests[2]),
        "retry after invalid_encrypted_content must strip the stale blob: {}",
        requests[2]["input"]
    );
}

#[test]
fn token_expired_401_with_cached_reasoning_strips_and_retries() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut seen = Vec::new();
        for turn in 0..3 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            seen.push(read_request(&socket));
            match turn {
                0 => {
                    let reply = json!({
                        "status": "completed",
                        "output": [
                            {"type":"reasoning","id":"rs_1","encrypted_content":"stale-blob","summary":[]},
                            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"first"}]}
                        ]
                    });
                    respond(&mut socket, "200 OK", &reply);
                }
                1 => {
                    let reply = json!({
                        "error": {
                            "code": "token_expired",
                            "message": "Provided authentication token is expired."
                        }
                    });
                    respond(&mut socket, "401 Unauthorized", &reply);
                }
                _ => {
                    let reply = json!({
                        "status": "completed",
                        "output": [
                            {"type":"message","role":"assistant","content":[{"type":"output_text","text":"recovered"}]}
                        ]
                    });
                    respond(&mut socket, "200 OK", &reply);
                }
            }
        }
        seen
    });
    let home = tempdir().unwrap();
    let first = committed(&run_chat(home.path(), &base, "gpt-5.4", None));
    let session = first["session_id"].as_str().unwrap().to_owned();
    let retried = committed(&run_chat(home.path(), &base, "gpt-5.4", Some(&session)));
    assert_eq!(retried["response"], "recovered");
    let requests = server.join().unwrap();
    assert_eq!(requests.len(), 3);
    assert!(
        requests[2]["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["type"] != "reasoning")
    );
}
