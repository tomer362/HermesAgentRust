#![forbid(unsafe_code)]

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

struct Reply {
    content_type: &'static str,
    body: String,
}

fn json_reply(body: Value) -> Reply {
    Reply {
        content_type: "application/json",
        body: body.to_string(),
    }
}

fn sse(frames: &[Value]) -> String {
    frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .chain(std::iter::once("data: [DONE]\n\n".to_owned()))
        .collect()
}

async fn provider(
    replies: Vec<Reply>,
) -> (std::net::SocketAddr, tokio::task::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let mut requests = Vec::new();
        for reply in replies {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let read = stream.read(&mut chunk).await.unwrap();
                assert!(read > 0);
                bytes.extend_from_slice(&chunk[..read]);
                if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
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
            requests.push(serde_json::from_slice(&bytes[header_end..]).unwrap());
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                reply.content_type,
                reply.body.len(),
                reply.body
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    });
    (address, task)
}

fn start_gateway(
    state: &Path,
    workspace: &Path,
    provider: std::net::SocketAddr,
    config_tail: &str,
) -> (ChildGuard, String) {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "model:\n  default: profile-model\n  base_url: http://{provider}/v1/\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\n{config_tail}"
        ),
    )
    .unwrap();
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

fn text_reply(text: &str) -> Reply {
    json_reply(
        json!({"choices":[{"message":{"role":"assistant","content":text},"finish_reason":"stop"}]}),
    )
}

fn sse_text(text: &str) -> Reply {
    Reply {
        content_type: "text/event-stream",
        body: sse(&[
            json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        ]),
    }
}

fn sse_events(text: &str) -> Vec<(String, Value)> {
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

fn output_text(response: &Value) -> String {
    response["output"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "message")
        .flat_map(|item| item["content"].as_array().cloned().unwrap_or_default())
        .filter_map(|part| part["text"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn buffered_responses_store_get_delete_and_respect_store_false() {
    let (address, task) = provider(vec![text_reply("Hello!"), text_reply("Ephemeral")]).await;
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(state.path(), workspace.path(), address, "");
    let client = client();
    let url = format!("{base}/v1/responses");

    // Authentication covers every Responses route.
    assert_eq!(
        client
            .post(&url)
            .json(&json!({"input":"Hi"}))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(format!("{base}/v1/responses/resp_missing"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .delete(format!("{base}/v1/responses/resp_missing"))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    let missing = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), reqwest::StatusCode::BAD_REQUEST);
    let missing: Value = missing.json().await.unwrap();
    assert_eq!(missing["error"]["message"], "Missing 'input' field");

    let response = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({"model":"profile-model","input":"Hi","instructions":"Be brief"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let session = response.headers()["X-Hermes-Session-Id"]
        .to_str()
        .unwrap()
        .to_owned();
    let first: Value = response.json().await.unwrap();
    assert_eq!(first["object"], "response");
    assert_eq!(first["status"], "completed");
    assert_eq!(first["model"], "profile-model");
    assert!(first["id"].as_str().unwrap().starts_with("resp_"));
    assert_eq!(first["output"][0]["type"], "message");
    assert_eq!(first["output"][0]["content"][0]["type"], "output_text");
    assert_eq!(first["output"][0]["content"][0]["text"], "Hello!");
    assert_eq!(first["usage"]["output_tokens"], 0);
    let id = first["id"].as_str().unwrap();

    let fetched = client
        .get(format!("{base}/v1/responses/{id}"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(fetched.status(), reqwest::StatusCode::OK);
    assert_eq!(fetched.json::<Value>().await.unwrap(), first);

    let deleted = client
        .delete(format!("{base}/v1/responses/{id}"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), reqwest::StatusCode::OK);
    let body: Value = deleted.json().await.unwrap();
    assert_eq!(body["id"], id);
    assert_eq!(body["deleted"], true);
    let gone = client
        .get(format!("{base}/v1/responses/{id}"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap();
    assert_eq!(gone.status(), reqwest::StatusCode::NOT_FOUND);
    let gone: Value = gone.json().await.unwrap();
    assert_eq!(
        gone["error"]["message"],
        format!("Response not found: {id}")
    );
    assert_eq!(
        client
            .delete(format!("{base}/v1/responses/{id}"))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::NOT_FOUND
    );

    // Quoted "false" keeps ephemeral store=false semantics.
    let ephemeral = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({"input":"Secret","store":"false"}))
        .send()
        .await
        .unwrap();
    assert_eq!(ephemeral.status(), reqwest::StatusCode::OK);
    let ephemeral: Value = ephemeral.json().await.unwrap();
    let ephemeral_id = ephemeral["id"].as_str().unwrap();
    assert_eq!(
        client
            .get(format!("{base}/v1/responses/{ephemeral_id}"))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::NOT_FOUND
    );

    let requests = task.await.unwrap();
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("Be brief"), "{system}");
    assert_eq!(requests[0]["messages"][1]["content"], "Hi");
    assert!(
        state
            .path()
            .join("profiles/coder/response_store.db")
            .is_file()
    );
    assert!(!session.is_empty());
}

#[tokio::test]
async fn previous_response_id_and_named_conversations_chain_history_and_instructions() {
    let (address, task) = provider(vec![
        text_reply("Answer 1"),
        text_reply("Answer 2"),
        text_reply("Answer 3"),
        text_reply("Conv 1"),
        text_reply("Conv 2"),
    ])
    .await;
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(state.path(), workspace.path(), address, "");
    let client = client();
    let url = format!("{base}/v1/responses");

    let first: Value = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({"input":"first","instructions":"Be a pirate"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let first_id = first["id"].as_str().unwrap().to_owned();

    let second_response = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({"input":"second","previous_response_id":first_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(second_response.status(), reqwest::StatusCode::OK);
    let second: Value = second_response.json().await.unwrap();
    assert_eq!(output_text(&second), "Answer 2");
    assert!(!second["output"].to_string().contains("Answer 1"));
    let second_id = second["id"].as_str().unwrap().to_owned();

    let third: Value = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({"input":"third","previous_response_id":second_id}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(output_text(&third), "Answer 3");

    let conv1: Value = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({"input":"conv first","conversation":"main"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(output_text(&conv1), "Conv 1");
    let conv2: Value = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({"input":"conv second","conversation":"main"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(output_text(&conv2), "Conv 2");
    assert!(!conv2["output"].to_string().contains("Conv 1"));

    let unknown = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({"input":"follow up","previous_response_id":"resp_missing"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), reqwest::StatusCode::NOT_FOUND);
    let unknown: Value = unknown.json().await.unwrap();
    assert_eq!(
        unknown["error"]["message"],
        "Previous response not found: resp_missing"
    );
    let both = client
        .post(&url)
        .bearer_auth(KEY)
        .json(&json!({"input":"x","conversation":"main","previous_response_id":first_id}))
        .send()
        .await
        .unwrap();
    assert_eq!(both.status(), reqwest::StatusCode::BAD_REQUEST);

    let requests = task.await.unwrap();
    let second_messages = requests[1]["messages"].as_array().unwrap();
    let contents: Vec<&str> = second_messages
        .iter()
        .filter_map(|message| message["content"].as_str())
        .collect();
    assert!(contents.iter().any(|text| text.contains("Be a pirate")));
    assert!(contents.contains(&"first"));
    assert!(contents.contains(&"Answer 1"));
    assert!(contents.contains(&"second"));

    let third_messages: Vec<&str> = requests[2]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_str())
        .collect();
    for expected in ["first", "Answer 1", "second", "Answer 2", "third"] {
        assert!(third_messages.contains(&expected), "{third_messages:?}");
    }

    let conv2_messages: Vec<&str> = requests[4]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|message| message["content"].as_str())
        .collect();
    for expected in ["conv first", "Conv 1", "conv second"] {
        assert!(conv2_messages.contains(&expected), "{conv2_messages:?}");
    }
}

#[tokio::test]
async fn streamed_responses_emit_canonical_events_and_persist_the_terminal_snapshot() {
    let (address, task) = provider(vec![sse_text("Hello")]).await;
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(state.path(), workspace.path(), address, "");
    let client = client();
    let response = client
        .post(format!("{base}/v1/responses"))
        .bearer_auth(KEY)
        .json(&json!({"input":"Hi","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert_eq!(
        response.headers()["Content-Type"].to_str().unwrap(),
        "text/event-stream"
    );
    let session = response.headers()["X-Hermes-Session-Id"]
        .to_str()
        .unwrap()
        .to_owned();
    let text = response.text().await.unwrap();
    let events = sse_events(&text);
    let names: Vec<&str> = events.iter().map(|(name, _)| name.as_str()).collect();
    assert!(names.contains(&"response.created"), "{names:?}\n{text}");
    assert!(
        names.contains(&"response.output_item.added"),
        "{names:?}\n{text}"
    );
    assert!(
        names.contains(&"response.output_text.delta"),
        "{names:?}\n{text}"
    );
    assert!(
        names.contains(&"response.output_text.done"),
        "{names:?}\n{text}"
    );
    assert!(
        names.contains(&"response.output_item.done"),
        "{names:?}\n{text}"
    );
    assert!(names.contains(&"response.completed"), "{names:?}\n{text}");
    let deltas: String = events
        .iter()
        .filter(|(name, _)| name == "response.output_text.delta")
        .filter_map(|(_, data)| data["delta"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(deltas, "Hello");
    let sequence: Vec<u64> = events
        .iter()
        .filter_map(|(_, data)| data["sequence_number"].as_u64())
        .collect();
    assert!(
        sequence.windows(2).all(|pair| pair[0] < pair[1]),
        "{sequence:?}"
    );
    let (_, terminal) = events
        .iter()
        .find(|(name, _)| name == "response.completed")
        .unwrap();
    let response_data = &terminal["response"];
    assert_eq!(response_data["status"], "completed");
    assert_eq!(output_text(response_data), "Hello");
    assert_eq!(response_data["object"], "response");
    let id = response_data["id"].as_str().unwrap();
    let fetched: Value = client
        .get(format!("{base}/v1/responses/{id}"))
        .bearer_auth(KEY)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(&fetched, response_data);
    assert_eq!(fetched["output"][0]["id"].as_str().unwrap().len(), 4 + 24);
    let requests = task.await.unwrap();
    assert_eq!(requests[0]["stream"], true);
    assert!(!session.is_empty());
}

#[tokio::test]
async fn keyed_responses_replay_conflict_and_replay_streamed_events() {
    let (address, task) = provider(vec![
        text_reply("Answer 0"),
        text_reply("Answer 2"),
        sse_text("Streamed"),
    ])
    .await;
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(state.path(), workspace.path(), address, "");
    let client = client();
    let url = format!("{base}/v1/responses");

    let first = client
        .post(&url)
        .bearer_auth(KEY)
        .header("Idempotency-Key", "retry-1")
        .json(&json!({"input":"Hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), reqwest::StatusCode::OK);
    let first: Value = first.json().await.unwrap();
    let replay = client
        .post(&url)
        .bearer_auth(KEY)
        .header("Idempotency-Key", "retry-1")
        .json(&json!({"input":"Hello"}))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), reqwest::StatusCode::OK);
    assert_eq!(replay.json::<Value>().await.unwrap(), first);
    let conflict = client
        .post(&url)
        .bearer_auth(KEY)
        .header("Idempotency-Key", "retry-1")
        .json(&json!({"input":"Different"}))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);
    let conflict: Value = conflict.json().await.unwrap();
    assert_eq!(conflict["error"]["code"], "admission_conflict");

    // The same key under another declared session key is a different request identity.
    let room1 = client
        .post(&url)
        .bearer_auth(KEY)
        .header("Idempotency-Key", "room-key")
        .header("X-Hermes-Session-Key", "room-1")
        .json(&json!({"input":"Another"}))
        .send()
        .await
        .unwrap();
    assert_eq!(room1.status(), reqwest::StatusCode::OK);
    let room2 = client
        .post(&url)
        .bearer_auth(KEY)
        .header("Idempotency-Key", "room-key")
        .header("X-Hermes-Session-Key", "room-2")
        .json(&json!({"input":"Another"}))
        .send()
        .await
        .unwrap();
    assert_eq!(room2.status(), reqwest::StatusCode::CONFLICT);

    let streamed = client
        .post(&url)
        .bearer_auth(KEY)
        .header("Idempotency-Key", "stream-key")
        .json(&json!({"input":"Stream please","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(streamed.status(), reqwest::StatusCode::OK);
    let streamed_text = streamed.text().await.unwrap();
    let streamed_events = sse_events(&streamed_text);
    let (_, terminal) = streamed_events
        .iter()
        .find(|(name, _)| name == "response.completed")
        .unwrap();
    let streamed_id = terminal["response"]["id"].as_str().unwrap().to_owned();
    let replay_stream = client
        .post(&url)
        .bearer_auth(KEY)
        .header("Idempotency-Key", "stream-key")
        .json(&json!({"input":"Stream please","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(replay_stream.status(), reqwest::StatusCode::OK);
    let replay_text = replay_stream.text().await.unwrap();
    let replay_events = sse_events(&replay_text);
    assert_eq!(replay_events, streamed_events);
    assert_eq!(replay_text, streamed_text);
    let nonstream_replay: Value = client
        .post(&url)
        .bearer_auth(KEY)
        .header("Idempotency-Key", "stream-key")
        .json(&json!({"input":"Stream please","stream":false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(nonstream_replay["id"], streamed_id);

    let requests = task.await.unwrap();
    assert_eq!(requests.len(), 3);
}

#[tokio::test]
async fn profile_prefix_routes_own_profile_and_fails_closed() {
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    let (child, base) = start_gateway(
        state.path(),
        workspace.path(),
        "127.0.0.1:1".parse().unwrap(),
        "",
    );
    let _child = child;
    let client = client();

    for path in ["/health", "/p/coder/health", "/p/Coder/v1/health"] {
        let response = client.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{path}");
    }
    let unauth = client
        .get(format!("{base}/p/coder/v1/models"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);
    for prefix in ["coder", "Coder", "CODER"] {
        let response = client
            .get(format!("{base}/p/{prefix}/v1/models"))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK, "{prefix}");
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["data"][0]["id"], "coder");
    }
    for prefix in ["researcher", "default", "hermes"] {
        let response = client
            .get(format!("{base}/p/{prefix}/v1/models"))
            .bearer_auth(KEY)
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND,
            "{prefix}"
        );
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"], "Unknown or unconfigured profile");
        assert_eq!(body["code"], "profile_unknown");
    }
    let prefixed = client
        .post(format!("{base}/p/coder/v1/responses"))
        .bearer_auth(KEY)
        .json(&json!({"input":"Hi"}))
        .send()
        .await
        .unwrap();
    // Auth and prefix routing run before any model work; an unreachable provider is a 502.
    assert_eq!(prefixed.status(), reqwest::StatusCode::BAD_GATEWAY);
}

#[tokio::test]
async fn streamed_responses_approvals_answer_through_the_runs_endpoint() {
    let workspace = tempdir().unwrap();
    let tool_call = Reply {
        content_type: "text/event-stream",
        body: sse(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_1",
                "type":"function","function":{"name":"write_file",
                "arguments":json!({"path":"out.txt","content":"written"}).to_string()}}]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]),
    };
    let (address, task) = provider(vec![tool_call, sse_text("Done")]).await;
    let state = tempdir().unwrap();
    let (_child, base) = start_gateway(
        state.path(),
        workspace.path(),
        address,
        "platform_toolsets:\n  api_server:\n    - file\n",
    );
    let client = client();
    let mut response = client
        .post(format!("{base}/v1/responses"))
        .bearer_auth(KEY)
        .json(&json!({"input":"Write it","stream":true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let mut seen = String::new();
    while !seen.contains("\"choices\":[\"once\"") {
        match response.chunk().await.unwrap() {
            Some(chunk) => seen.push_str(&String::from_utf8_lossy(&chunk)),
            None => panic!("stream ended before approval request: {seen}"),
        }
    }
    while !seen.contains("}\n\n") {
        match response.chunk().await.unwrap() {
            Some(chunk) => seen.push_str(&String::from_utf8_lossy(&chunk)),
            None => panic!("stream ended before approval frame completed: {seen}"),
        }
    }
    let event = sse_events(&seen)
        .into_iter()
        .find(|(name, _)| name == "approval.request")
        .map(|(_, data)| data)
        .expect("approval.request event");
    assert_eq!(event["event"], "approval.request");
    assert_eq!(
        event["choices"],
        json!(["once", "session", "always", "deny"])
    );
    let run_id = event["run_id"].as_str().unwrap().to_owned();
    assert!(run_id.starts_with("resp_"), "{event}");
    assert!(!workspace.path().join("out.txt").exists());
    let answer = client
        .post(format!("{base}/v1/runs/{run_id}/approval"))
        .bearer_auth(KEY)
        .json(&json!({"choice":"once","request_id":event["request_id"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(answer.status(), reqwest::StatusCode::OK);
    let body: Value = answer.json().await.unwrap();
    assert_eq!(body["choice"], "once");
    let mut rest = String::new();
    while let Some(chunk) = response.chunk().await.unwrap() {
        rest.push_str(&String::from_utf8_lossy(&chunk));
    }
    seen.push_str(&rest);
    let events = sse_events(&seen);
    let (_, terminal) = events
        .iter()
        .find(|(name, _)| name == "response.completed")
        .unwrap_or_else(|| panic!("no response.completed in {seen}"));
    assert_eq!(terminal["response"]["status"], "completed");
    assert_eq!(output_text(&terminal["response"]), "Done");
    let output_types: Vec<&str> = terminal["response"]["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["type"].as_str())
        .collect();
    assert_eq!(
        output_types,
        ["function_call", "function_call_output", "message"]
    );
    let tool_output = terminal["response"]["output"][1]["output"][0]["text"]
        .as_str()
        .unwrap();
    assert!(tool_output.contains("bytes_written"), "{tool_output}");
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("out.txt")).unwrap(),
        "written"
    );
    task.await.unwrap();
}
