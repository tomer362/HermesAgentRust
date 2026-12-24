#![forbid(unsafe_code)]

//! Gateway reasoning rendering: `/v1/chat/completions` `reasoning_content`
//! deltas/messages, `/v1/responses` reasoning items and summary events, and
//! `display.show_reasoning` suppression.

use std::io::{BufRead, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

const KEY: &str = "synthetic-gateway-key-32-characters";

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn provider(count: usize) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        for _ in 0..count {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                bytes.extend_from_slice(&chunk[..read]);
                if let Some(index) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let headers = String::from_utf8_lossy(&bytes[..header_end]).to_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap()
                .trim()
                .parse::<usize>()
                .unwrap();
            while bytes.len() < header_end + length {
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                bytes.extend_from_slice(&chunk[..read]);
            }
            let request: Value = serde_json::from_slice(&bytes[header_end..]).unwrap();
            if request["stream"] == true {
                let frames = [
                    json!({"choices":[{"index":0,"delta":{"reasoning_content":"thinking"},
                        "finish_reason":null}]}),
                    json!({"choices":[{"index":0,"delta":{"content":"Answer."},"finish_reason":null}]}),
                    json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
                ];
                let mut body = String::new();
                for frame in frames {
                    body.push_str(&format!("data: {frame}\n\n"));
                }
                body.push_str("data: [DONE]\n\n");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{body}"
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            } else {
                let body = json!({"choices":[{"message":{
                    "role":"assistant","content":"Answer.","reasoning_content":"thinking"
                },"finish_reason":"stop"}]})
                .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        }
    });
    (address, task)
}

fn write_config(state: &Path, provider: std::net::SocketAddr, show_reasoning: bool) {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "model:\n  default: profile-model\n  base_url: http://{provider}/v1/\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\ndisplay:\n  show_reasoning: {show_reasoning}\n"
        ),
    )
    .unwrap();
}

fn start_gateway(state: &Path, workspace: &Path) -> (ChildGuard, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear();
    #[cfg(windows)]
    for name in ["SystemRoot", "WINDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
        .current_dir(workspace)
        .env("API_SERVER_HOST", "127.0.0.1")
        .env("API_SERVER_PORT", "0")
        .env("API_SERVER_KEY", KEY)
        .env("HERMES_CHAT_COMPLETIONS_API_KEY", "provider-secret")
        .arg("--state-dir")
        .arg(state)
        .args(["--profile", "coder", "gateway"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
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
    (child, base)
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap()
}

fn chat_sse_deltas(text: &str) -> (String, String) {
    let mut reasoning = String::new();
    let mut content = String::new();
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data: ") else {
            continue;
        };
        if data == "[DONE]" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if let Some(delta) = value["choices"][0]["delta"].as_object() {
            if let Some(text) = delta.get("reasoning_content").and_then(Value::as_str) {
                reasoning.push_str(text);
            }
            if let Some(text) = delta.get("content").and_then(Value::as_str) {
                content.push_str(text);
            }
        }
    }
    (reasoning, content)
}

fn resp_sse_events(text: &str) -> Vec<(String, Value)> {
    text.split("\n\n")
        .filter_map(|frame| {
            let event = frame
                .lines()
                .find_map(|line| line.strip_prefix("event: "))?;
            let data = frame.lines().find_map(|line| line.strip_prefix("data: "))?;
            Some((event.to_owned(), serde_json::from_str(data).ok()?))
        })
        .collect()
}

#[tokio::test]
async fn gateway_gates_and_renders_reasoning_on_chat_and_responses() {
    let (address, task) = provider(7).await;
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    write_config(state.path(), address, true);
    let (_child, base) = start_gateway(state.path(), workspace.path());
    let client = client();

    // Streamed chat: reasoning rides delta.reasoning_content, not answer content.
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({"messages":[{"role":"user","content":"Hi"}],"stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let text = response.text().await.unwrap();
    let (reasoning, content) = chat_sse_deltas(&text);
    assert_eq!(reasoning, "thinking");
    assert_eq!(content, "Answer.");

    // Buffered chat carries message.reasoning_content.
    let response: Value = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({"messages":[{"role":"user","content":"Hi"}]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(response["choices"][0]["message"]["content"], "Answer.");
    assert_eq!(
        response["choices"][0]["message"]["reasoning_content"],
        "thinking"
    );

    // Streamed Responses emits the reasoning-summary event family and item.
    let response = client
        .post(format!("{base}/v1/responses"))
        .bearer_auth(KEY)
        .json(&json!({"input":"Hi","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let text = response.text().await.unwrap();
    let events = resp_sse_events(&text);
    let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
    assert!(
        names.contains(&"response.reasoning_summary_part.added"),
        "{names:?}\n{text}"
    );
    assert!(
        names.contains(&"response.reasoning_summary_text.delta"),
        "{names:?}\n{text}"
    );
    assert!(
        names.contains(&"response.reasoning_summary_text.done"),
        "{names:?}\n{text}"
    );
    let reasoning_delta: String = events
        .iter()
        .filter(|(name, _)| name == "response.reasoning_summary_text.delta")
        .filter_map(|(_, data)| data["delta"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(reasoning_delta, "thinking");
    let terminal = &events
        .iter()
        .find(|(name, _)| name == "response.completed")
        .unwrap()
        .1;
    assert_eq!(terminal["response"]["output"][0]["type"], "reasoning");
    assert_eq!(
        terminal["response"]["output"][0]["summary"][0]["text"],
        "thinking"
    );
    assert_eq!(terminal["response"]["output"][1]["type"], "message");

    // Buffered Responses includes one completed reasoning item before the message.
    let response: Value = client
        .post(format!("{base}/v1/responses"))
        .bearer_auth(KEY)
        .json(&json!({"input":"Hi"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let kinds: Vec<&str> = response["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["type"].as_str())
        .collect();
    assert_eq!(kinds, ["reasoning", "message"]);
    assert_eq!(response["output"][0]["summary"][0]["text"], "thinking");

    // Display off: no reasoning leaves either surface.
    write_config(state.path(), address, false);
    let response = client
        .post(format!("{base}/v1/chat/completions"))
        .bearer_auth(KEY)
        .json(&json!({"messages":[{"role":"user","content":"Hi"}],"stream":true}))
        .send()
        .await
        .unwrap();
    let text = response.text().await.unwrap();
    let (reasoning, content) = chat_sse_deltas(&text);
    assert!(reasoning.is_empty(), "{text}");
    assert_eq!(content, "Answer.");

    let response = client
        .post(format!("{base}/v1/responses"))
        .bearer_auth(KEY)
        .json(&json!({"input":"Hi","stream":true}))
        .send()
        .await
        .unwrap();
    let text = response.text().await.unwrap();
    let events = resp_sse_events(&text);
    assert!(
        events.iter().all(|(name, _)| !name.contains("reasoning")),
        "{text}"
    );
    let terminal = &events
        .iter()
        .find(|(name, _)| name == "response.completed")
        .unwrap()
        .1;
    assert_eq!(terminal["response"]["output"][0]["type"], "message");

    let response: Value = client
        .post(format!("{base}/v1/responses"))
        .bearer_auth(KEY)
        .json(&json!({"input":"Hi"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let kinds: Vec<&str> = response["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["type"].as_str())
        .collect();
    assert_eq!(kinds, ["message"]);
    task.await.unwrap();
}
