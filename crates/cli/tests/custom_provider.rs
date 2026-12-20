#![forbid(unsafe_code)]

//! `providers:` / `custom_providers:` entries selected by `model.provider` and by
//! `auxiliary.compression.provider`, against loopback servers only.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::tempdir;

struct Seen {
    path: String,
    headers: String,
    body: Value,
}

impl Seen {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
}

/// Answer one connection per scripted body (HTTP 200 JSON) and return what each carried.
fn server(replies: Vec<Value>) -> (SocketAddr, JoinHandle<Vec<Seen>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let task = thread::spawn(move || {
        let mut seen = Vec::new();
        for reply in replies {
            let started = Instant::now();
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(20) =>
                    {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!(
                        "expected a provider request after {seen_len} received: {error}",
                        seen_len = seen.len()
                    ),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 8192];
            let header_end = loop {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap();
            while bytes.len() < header_end + length {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0);
                bytes.extend_from_slice(&chunk[..count]);
            }
            let path = head
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap()
                .to_owned();
            seen.push(Seen {
                path,
                headers: head,
                body: serde_json::from_slice(&bytes[header_end..]).unwrap(),
            });
            let body = reply.to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        seen
    });
    (address, task)
}

fn completion(text: &str) -> Value {
    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":text}}]})
}

fn hermes(state: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear().arg("--state-dir").arg(state);
    #[cfg(windows)]
    for name in ["SystemRoot", "TEMP", "TMP", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

fn chat(state: &Path) -> Output {
    hermes(state).args(["chat", "-q", "Hi"]).output().unwrap()
}

#[test]
fn model_provider_selects_a_custom_entry_with_its_key_headers_and_model() {
    let (address, task) = server(vec![completion("hello")]);
    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join("config.yaml"),
        format!(
            "model:\n  provider: My Box\ncustom_providers:\n  - name: my-box\n    base_url: http://{address}/v1/\n    key_env: BOX_KEY\n    model: box-model\n    extra_headers:\n      X-Team: blue\n"
        ),
    )
    .unwrap();
    std::fs::write(state.path().join(".env"), "BOX_KEY=box-secret-key\n").unwrap();
    let output = chat(state.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(seen[0].path, "/v1/chat/completions");
    assert_eq!(
        seen[0].header("authorization"),
        Some("Bearer box-secret-key")
    );
    assert_eq!(seen[0].header("x-team"), Some("blue"));
    assert_eq!(seen[0].body["model"], "box-model");
}

#[test]
fn providers_dict_entry_with_a_responses_api_mode_uses_the_responses_wire() {
    let reply = json!({"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]});
    let (address, task) = server(vec![reply.clone(), reply]);
    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join("config.yaml"),
        format!(
            "model:\n  provider: custom:Relay\nagent:\n  reasoning_overrides:\n    gpt-x: high\n    gpt-y: false\nproviders:\n  Relay:\n    api: http://{address}/v1\n    api_key: inline-relay-key\n    transport: responses\n    model: gpt-x\n"
        ),
    )
    .unwrap();
    let mut child = hermes(state.path())
        .args(["chat"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"Hi\n/model gpt-y\nAgain\n")
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && !stderr.contains("Error:"),
        "{stderr}"
    );
    let seen = task.join().unwrap();
    assert_eq!(seen[0].path, "/v1/responses");
    assert_eq!(
        seen[0].header("authorization"),
        Some("Bearer inline-relay-key")
    );
    assert_eq!(seen[0].body["model"], "gpt-x");
    assert_eq!(seen[0].body["reasoning"]["effort"], "high");
    assert_eq!(seen[1].body["model"], "gpt-y");
    assert_eq!(seen[1].body["reasoning"], json!({"effort":"none"}));
    assert_eq!(seen[1].body["include"], json!([]));
}

#[test]
fn an_unresolvable_key_env_sends_the_placeholder_and_warns() {
    let (address, task) = server(vec![completion("hello")]);
    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join("config.yaml"),
        format!(
            "model:\n  provider: box\n  default: m\ncustom_providers:\n  - name: box\n    base_url: http://{address}/v1\n    api_key: changeme\n    key_env: MISSING_BOX_KEY\n"
        ),
    )
    .unwrap();
    let output = chat(state.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("key_env MISSING_BOX_KEY"), "{stderr}");
    assert!(!stderr.contains("changeme"));
    let seen = task.join().unwrap();
    // A placeholder inline key never hides key_env, and the unset variable leaves the inline value.
    assert_eq!(seen[0].header("authorization"), Some("Bearer changeme"));
}

#[test]
fn explicit_base_url_composes_over_the_entry_and_keeps_its_key() {
    let (address, task) = server(vec![completion("hello")]);
    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join("config.yaml"),
        "model:\n  provider: box\n  default: m\ncustom_providers:\n  - name: box\n    base_url: http://127.0.0.1:9/v1\n    api_key: entry-key-1\n",
    )
    .unwrap();
    let url = format!("http://{address}/v1");
    let output = hermes(state.path())
        .args(["chat", "-q", "Hi", "--base-url", &url])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(seen[0].header("authorization"), Some("Bearer entry-key-1"));
}

#[test]
fn key_cmd_mints_the_bearer_and_beats_a_static_key() {
    let (address, task) = server(vec![completion("hello")]);
    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join("config.yaml"),
        format!(
            "model:\n  provider: box\n  default: m\ncustom_providers:\n  - name: box\n    base_url: http://{address}/v1\n    api_key: stale-static-key\n    key_cmd: \"printf minted-token\"\n"
        ),
    )
    .unwrap();
    let output = chat(state.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(seen[0].header("authorization"), Some("Bearer minted-token"));
}

#[test]
fn custom_entry_extra_body_merges_into_request_bodies() {
    let (address, task) = server(vec![completion("hello")]);
    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join("config.yaml"),
        format!(
            "model:\n  provider: box\n  default: m\ncustom_providers:\n  - name: box\n    base_url: http://{address}/v1\n    api_key: box-key-1234\n    extra_body:\n      user: proxy-user\n      metadata:\n        tier: entry\n"
        ),
    )
    .unwrap();
    let output = chat(state.path());
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(seen[0].body["user"], "proxy-user");
    assert_eq!(seen[0].body["metadata"], json!({"tier": "entry"}));
    assert_eq!(seen[0].body["model"], "m");
}

#[test]
fn session_affinity_header_carries_the_conversation_id() {
    let (address, task) = server(vec![completion("hello"), completion("again")]);
    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join("config.yaml"),
        format!(
            "model:\n  provider: box\n  default: m\ncustom_providers:\n  - name: box\n    base_url: http://{address}/v1\n    api_key: box-key-1234\n    session_affinity_header: x-litellm-session-id\n"
        ),
    )
    .unwrap();
    let first = hermes(state.path())
        .args(["chat", "-q", "Hi", "--json"])
        .output()
        .unwrap();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let session_id = String::from_utf8_lossy(&first.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find_map(|event| {
            event
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .expect("chat json reports the session id");
    let second = hermes(state.path())
        .args(["chat", "--resume", &session_id, "-q", "Again", "--json"])
        .output()
        .unwrap();
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let seen = task.join().unwrap();
    assert_eq!(
        seen[1].header("x-litellm-session-id"),
        Some(session_id.as_str())
    );
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn compression_route_can_name_a_custom_provider() {
    use std::io::BufRead;

    let (main_address, main_task) = server(vec![completion("final answer")]);
    let (aux_address, aux_task) = server(vec![completion(
        "## Historical Task Snapshot\nGUESS\n\n## Goal\nCUSTOM SUMMARY",
    )]);
    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join("config.yaml"),
        format!(
            "model:\n  default: main-model\n  api_mode: chat_completions\n  base_url: http://{main_address}/v1\n  context_length: 4000\ncompression:\n  protect_first_n: 1\nauxiliary:\n  compression:\n    provider: summarizer\n    model: sum-model\ncustom_providers:\n  - name: Summarizer\n    base_url: http://{aux_address}/v1\n    key_env: SUM_KEY\n    extra_headers: {{X-Aux: \"yes\"}}\n    extra_body: {{user: aux-proxy-user}}\n    session_affinity_header: x-aux-session-id\n"
        ),
    )
    .unwrap();
    std::fs::write(state.path().join(".env"), "SUM_KEY=summary-secret\n").unwrap();
    let mut command = hermes(state.path());
    command
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", "0")
        .env("API_SERVER_KEY", "synthetic-gateway-key-32-characters")
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "main-key")
        .arg("gateway")
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut child = ChildGuard(command.spawn().unwrap());
    let stdout = child.0.stdout.take().unwrap();
    let mut line = String::new();
    std::io::BufReader::new(stdout.take(512))
        .read_line(&mut line)
        .unwrap();
    let base = line
        .trim()
        .strip_prefix("Gateway API listening at ")
        .unwrap_or_else(|| panic!("unexpected gateway output {line:?}"))
        .to_owned();
    let filler = "lorem ipsum dolor sit amet ".repeat(65);
    let mut messages = Vec::new();
    for index in 0..24 {
        messages.push(json!({"role": "user", "content": format!("question {index}: {filler}")}));
        messages.push(json!({"role": "assistant", "content": format!("answer {index}: {filler}")}));
    }
    messages.push(json!({"role": "user", "content": "the latest question"}));
    let body = json!({"messages": messages}).to_string();
    let address = base.trim_start_matches("http://").to_owned();
    let mut socket = std::net::TcpStream::connect(&address).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        socket,
        "POST /v1/chat/completions HTTP/1.1\r\nHost: {address}\r\nAuthorization: Bearer synthetic-gateway-key-32-characters\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    let _ = socket.read_to_string(&mut response);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");

    let aux = aux_task.join().unwrap();
    assert!(
        aux[0].body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("summarization agent")
    );
    assert_eq!(aux[0].body["model"], "sum-model");
    assert_eq!(
        aux[0].header("authorization"),
        Some("Bearer summary-secret")
    );
    assert_eq!(aux[0].header("x-aux"), Some("yes"));
    assert_eq!(aux[0].body["user"], "aux-proxy-user");
    assert!(
        aux[0]
            .header("x-aux-session-id")
            .is_some_and(|value| !value.is_empty())
    );
    let main = main_task.join().unwrap();
    assert_eq!(main[0].header("authorization"), Some("Bearer main-key"));
    assert!(main[0].header("x-aux").is_none());
    assert!(main[0].body.to_string().contains("CUSTOM SUMMARY"));
}
