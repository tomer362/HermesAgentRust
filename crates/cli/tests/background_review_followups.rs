#![forbid(unsafe_code)]

//! The background review beyond a single interactive turn, against loopback servers only:
//! gateway turns, a review queued behind a running one, `/model` moving the reviewer's route,
//! usage recorded on the parent session, and the reviewer's read-only file tools.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::tempdir;

const KEY: &str = "synthetic-gateway-key-32-characters";

type Handler = dyn Fn(&Value) -> (u64, Value) + Send + Sync;

/// A loopback provider: each connection is served on its own thread by `handler`, which
/// returns a delay in milliseconds and the reply body.
struct Mock {
    address: SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
}

fn mock(handler: impl Fn(&Value) -> (u64, Value) + Send + Sync + 'static) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let handler: Arc<Handler> = Arc::new(handler);
    let seen = Arc::clone(&requests);
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let handler = Arc::clone(&handler);
            let seen = Arc::clone(&seen);
            thread::spawn(move || {
                stream
                    .set_read_timeout(Some(Duration::from_secs(20)))
                    .unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0_u8; 8192];
                let header_end = loop {
                    let Ok(count) = stream.read(&mut chunk) else {
                        return;
                    };
                    if count == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&chunk[..count]);
                    if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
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
                    let Ok(count) = stream.read(&mut chunk) else {
                        return;
                    };
                    if count == 0 {
                        return;
                    }
                    bytes.extend_from_slice(&chunk[..count]);
                }
                let request: Value = serde_json::from_slice(&bytes[header_end..]).unwrap();
                seen.lock().unwrap().push(request.clone());
                let (delay, reply) = handler(&request);
                thread::sleep(Duration::from_millis(delay));
                let body = reply.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    Mock { address, requests }
}

impl Mock {
    fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    fn reviews(&self) -> Vec<Value> {
        self.requests().into_iter().filter(is_review).collect()
    }
}

fn last_message(request: &Value) -> &Value {
    request["messages"].as_array().unwrap().last().unwrap()
}

fn is_review(request: &Value) -> bool {
    last_message(request)["content"]
        .as_str()
        .is_some_and(|text| text.starts_with("Review the conversation above"))
        || request["messages"].as_array().is_some_and(|messages| {
            messages.iter().any(|message| {
                message["content"]
                    .as_str()
                    .is_some_and(|text| text.starts_with("Review the conversation above"))
            })
        })
}

fn completion(text: &str) -> Value {
    json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":text}}],
        "usage":{"prompt_tokens":10,"completion_tokens":5}})
}

fn memory_add(text: &str) -> Value {
    json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[
        {"id":"m1","type":"function","function":{"name":"memory","arguments":
            json!({"target":"memory","operations":[{"action":"add","content":text}]}).to_string()}}
    ]}}],"usage":{"prompt_tokens":20,"completion_tokens":7}})
}

/// Main-route requests get a plain reply; the first request of each review writes a numbered
/// memory entry after `delay` milliseconds and the follow-up closes the review.
fn memory_provider(delay: u64) -> Mock {
    let counter = Arc::new(Mutex::new(0_u32));
    mock(move |request| {
        if !is_review(request) {
            return (0, completion("ok"));
        }
        if last_message(request)["role"] == "tool" {
            return (0, completion("Saved."));
        }
        let mut counter = counter.lock().unwrap();
        *counter += 1;
        (delay, memory_add(&format!("fact-{}", *counter)))
    })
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

fn config(state: &Path, address: SocketAddr, extra: &str) {
    std::fs::write(
        state.join("config.yaml"),
        format!("model:\n  base_url: http://{address}/v1\n  default: main-model\n{extra}"),
    )
    .unwrap();
}

const EVERY_TURN: &str = "memory:\n  nudge_interval: 1\nskills:\n  creation_nudge_interval: 0\n";

fn chat(state: &Path, args: &[&str], stdin: &str) {
    let mut child = hermes(state)
        .arg("chat")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn memory_file(state: &Path) -> String {
    std::fs::read_to_string(state.join("memories/MEMORY.md")).unwrap_or_default()
}

/// `(task, model, api_call_count, input_tokens)` rows of `session_model_usage`.
fn usage_rows(state: &Path) -> Vec<(String, String, i64, i64)> {
    let database = rusqlite::Connection::open(state.join("sessions.sqlite3")).unwrap();
    let mut statement = database
        .prepare(
            "SELECT task, model, api_call_count, input_tokens FROM session_model_usage \
             ORDER BY task, model",
        )
        .unwrap();
    statement
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[test]
fn a_review_that_comes_due_while_one_runs_is_dropped_as_upstream_does() {
    let provider = memory_provider(3_000);
    let state = tempdir().unwrap();
    config(state.path(), provider.address, EVERY_TURN);
    chat(state.path(), &[], "first\nsecond\n");
    let starts = provider
        .reviews()
        .into_iter()
        .filter(|request| last_message(request)["role"] == "user")
        .count();
    assert_eq!(starts, 1);
    let memory = memory_file(state.path());
    assert!(
        memory.contains("fact-1") && !memory.contains("fact-2"),
        "{memory}"
    );
}

#[test]
fn a_model_switch_moves_the_reviewers_main_route() {
    let provider = memory_provider(0);
    let state = tempdir().unwrap();
    config(
        state.path(),
        provider.address,
        "memory:\n  nudge_interval: 2\nskills:\n  creation_nudge_interval: 0\n",
    );
    chat(state.path(), &[], "one\n/model switched-model\ntwo\n");
    let reviews = provider.reviews();
    assert!(!reviews.is_empty());
    assert!(
        reviews
            .iter()
            .all(|request| request["model"] == "switched-model"),
        "{reviews:?}"
    );
}

#[test]
fn review_usage_is_recorded_on_the_parent_session_under_its_task() {
    let provider = memory_provider(0);
    let state = tempdir().unwrap();
    config(state.path(), provider.address, EVERY_TURN);
    chat(state.path(), &[], "hello\n");
    let rows = usage_rows(state.path());
    let review: Vec<_> = rows
        .iter()
        .filter(|(task, ..)| task == "background_review")
        .collect();
    assert_eq!(review.len(), 1, "{rows:?}");
    assert_eq!(review[0].1, "main-model");
    // The memory call and its follow-up.
    assert_eq!(review[0].2, 2, "{rows:?}");
    assert_eq!(review[0].3, 20 + 10);
    // The session's own counters are only the main turn's.
    let main: Vec<_> = rows.iter().filter(|(task, ..)| task.is_empty()).collect();
    assert_eq!(main.len(), 1, "{rows:?}");
    assert_eq!(main[0].2, 1);
}

#[test]
fn the_reviewer_may_read_and_search_workspace_files_but_not_write_them() {
    let denied = Arc::new(Mutex::new(Vec::new()));
    let capture = Arc::clone(&denied);
    let provider = mock(move |request| {
        if !is_review(request) {
            return (0, completion("ok"));
        }
        let last = last_message(request);
        if last["role"] == "tool" {
            capture
                .lock()
                .unwrap()
                .push(last["content"].as_str().unwrap().to_owned());
            let calls = capture.lock().unwrap().len();
            return match calls {
                1 => (0, tool_call("search_files", &json!({"pattern": "needle"}))),
                2 => (
                    0,
                    tool_call("write_file", &json!({"path": "x.txt", "content": "y"})),
                ),
                _ => (0, completion("Done.")),
            };
        }
        (0, tool_call("read_file", &json!({"path": "notes.txt"})))
    });
    let state = tempdir().unwrap();
    let workspace = tempdir().unwrap();
    std::fs::write(workspace.path().join("notes.txt"), "a needle in notes\n").unwrap();
    config(state.path(), provider.address, EVERY_TURN);
    chat(
        state.path(),
        &[
            "--toolset",
            "file",
            "--toolset",
            "memory",
            "--toolset",
            "skills",
            "--workspace",
            workspace.path().to_str().unwrap(),
        ],
        "hello\n",
    );
    let reviews = provider.reviews();
    let names: Vec<String> = reviews[0]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["function"]["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(names.contains(&"read_file".to_owned()), "{names:?}");
    assert!(names.contains(&"search_files".to_owned()), "{names:?}");
    let results = denied.lock().unwrap().clone();
    assert!(results[0].contains("a needle in notes"), "{results:?}");
    assert!(results[1].contains("notes.txt"), "{results:?}");
    assert!(
        results[2].contains("Background review denied non-whitelisted tool: write_file"),
        "{results:?}"
    );
    assert!(!workspace.path().join("x.txt").exists());
}

fn tool_call(name: &str, arguments: &Value) -> Value {
    json!({"choices":[{"finish_reason":"tool_calls","message":{"role":"assistant","content":null,"tool_calls":[
        {"id":format!("call-{name}"),"type":"function","function":{"name":name,"arguments":arguments.to_string()}}
    ]}}]})
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_gateway(state: &Path) -> (ChildGuard, String) {
    let mut command = hermes(state);
    command
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", "0")
        .env("API_SERVER_KEY", KEY)
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "provider-secret")
        .arg("gateway")
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = ChildGuard(command.spawn().unwrap());
    let stdout = child.0.stdout.take().unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(&mut std::io::BufReader::new(stdout.take(512)), &mut line).unwrap();
    let base = line
        .trim()
        .strip_prefix("Gateway API listening at ")
        .unwrap_or_else(|| panic!("unexpected gateway output {line:?}"))
        .to_owned();
    (child, base)
}

async fn say(base: &str, text: &str) {
    let response = reqwest::Client::new()
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({"messages":[{"role":"user","content":text}]}))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success(), "{}", response.status());
}

#[tokio::test]
async fn a_gateway_turn_runs_the_review_and_records_its_usage_on_that_session() {
    let provider = memory_provider(0);
    let state = tempdir().unwrap();
    config(state.path(), provider.address, EVERY_TURN);
    let (_child, base) = start_gateway(state.path());
    say(&base, "hello").await;
    let reviews = tokio::task::spawn_blocking({
        let requests = Arc::clone(&provider.requests);
        move || {
            let started = Instant::now();
            loop {
                let count = requests
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|r| is_review(r))
                    .count();
                if count >= 2 || started.elapsed() > Duration::from_secs(30) {
                    return count;
                }
                thread::sleep(Duration::from_millis(20));
            }
        }
    })
    .await
    .unwrap();
    assert!(reviews >= 2, "no review ran for the gateway turn");
    let started = Instant::now();
    while !memory_file(state.path()).contains("fact-")
        && started.elapsed() < Duration::from_secs(10)
    {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(memory_file(state.path()).contains("fact-"));
    let mut rows = usage_rows(state.path());
    let started = Instant::now();
    while !rows.iter().any(|(task, ..)| task == "background_review")
        && started.elapsed() < Duration::from_secs(10)
    {
        tokio::time::sleep(Duration::from_millis(50)).await;
        rows = usage_rows(state.path());
    }
    assert!(
        rows.iter().any(|(task, ..)| task == "background_review"),
        "{rows:?}"
    );
}
