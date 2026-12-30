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
    /// Hold the response until this is notified.
    hold: Option<std::sync::Arc<tokio::sync::Notify>>,
    request_received: Option<std::sync::Arc<tokio::sync::Notify>>,
}

fn sse(frames: &[Value]) -> String {
    frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .chain(std::iter::once("data: [DONE]\n\n".to_owned()))
        .collect()
}

/// Serve scripted replies in order and return each request body.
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
            if let Some(received) = &reply.request_received {
                received.notify_one();
            }
            if let Some(hold) = &reply.hold {
                hold.notified().await;
            }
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
    config_tail: &str,
    mode: &str,
    credential: (&str, &str),
    provider: std::net::SocketAddr,
) -> (ChildGuard, String) {
    let profile = state.join("profiles/coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        format!(
            "model:\n  default: profile-model\n  api_mode: {mode}\n  base_url: http://{provider}/v1/\nmemory:\n  memory_enabled: false\n  user_profile_enabled: false\n{config_tail}"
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
        .env(credential.0, credential.1)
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

/// `(role, payload)` of every stored row in order.
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .unwrap()
}

fn stream_tool_call(id: &str, name: &str, arguments: &Value) -> Reply {
    Reply {
        content_type: "text/event-stream",
        hold: None,
        request_received: None,
        body: sse(&[
            json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":id,
                "type":"function","function":{"name":name,
                "arguments":arguments.to_string()}}]},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}),
        ]),
    }
}

fn stream_text(text: &str) -> Reply {
    Reply {
        content_type: "text/event-stream",
        hold: None,
        request_received: None,
        body: sse(&[
            json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":null}]}),
            json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
        ]),
    }
}

fn write_call(id: &str, path: &str) -> Reply {
    stream_tool_call(
        id,
        "write_file",
        &json!({"path": path, "content": "written"}),
    )
}

struct Gateway {
    workspace: tempfile::TempDir,
    _state: tempfile::TempDir,
    base: String,
    provider: tokio::task::JoinHandle<Vec<Value>>,
    _child: ChildGuard,
}

async fn gateway_with(replies: Vec<Reply>, config_tail: &str) -> Gateway {
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    let (address, provider) = provider(replies).await;
    let (child, base) = start_gateway(
        state.path(),
        workspace.path(),
        config_tail,
        "chat_completions",
        ("HERMES_CHAT_COMPLETIONS_API_KEY", "provider-secret"),
        address,
    );
    Gateway {
        workspace,
        _state: state,
        base,
        provider,
        _child: child,
    }
}

const PROMPT_COMPLETE: &str = "\"choices\":[\"once\"";

fn auth(request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    request.bearer_auth(KEY)
}

async fn create(base: &str, body: &Value) -> reqwest::Response {
    auth(client().post(format!("{base}/v1/runs")))
        .json(body)
        .send()
        .await
        .unwrap()
}

async fn start(base: &str, body: &Value) -> String {
    let response = create(base, body).await;
    assert_eq!(response.status(), reqwest::StatusCode::ACCEPTED);
    let body: Value = response.json().await.unwrap();
    body["run_id"].as_str().unwrap().to_owned()
}

async fn status(base: &str, run_id: &str) -> (reqwest::StatusCode, Value) {
    let response = auth(client().get(format!("{base}/v1/runs/{run_id}")))
        .send()
        .await
        .unwrap();
    (response.status(), response.json().await.unwrap())
}

async fn events(base: &str, run_id: &str) -> reqwest::Response {
    auth(client().get(format!("{base}/v1/runs/{run_id}/events")))
        .send()
        .await
        .unwrap()
}

async fn read_until(response: &mut reqwest::Response, seen: &mut String, needle: &str) {
    while !seen.contains(needle) {
        match response.chunk().await.unwrap() {
            Some(chunk) => seen.push_str(&String::from_utf8_lossy(&chunk)),
            None => return,
        }
    }
}

async fn read_to_end(response: &mut reqwest::Response, seen: &mut String) {
    while let Some(chunk) = response.chunk().await.unwrap() {
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
}

/// The JSON payloads of every `data:` frame read so far.
fn payloads(seen: &str) -> Vec<Value> {
    seen.split("\n\n")
        .filter_map(|frame| {
            frame
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .and_then(|data| serde_json::from_str(data).ok())
        })
        .collect()
}

fn names(events: &[Value]) -> Vec<&str> {
    events
        .iter()
        .map(|event| event["event"].as_str().unwrap())
        .collect()
}

async fn post(base: &str, path: &str, body: Value) -> (reqwest::StatusCode, Value) {
    let response = auth(client().post(format!("{base}{path}")))
        .json(&body)
        .send()
        .await
        .unwrap();
    (
        response.status(),
        response.json().await.unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn a_run_streams_its_events_and_settles_to_a_pollable_record() {
    let gateway = gateway_with(vec![stream_text("Hello run")], "").await;
    let base = &gateway.base;
    let response = create(
        base,
        &json!({"input": [
            {"role": "user", "content": "earlier"},
            {"role": "user", "content": "Say hi"}
        ], "instructions": "Be brief", "model": "custom-label"}),
    )
    .await;
    assert_eq!(response.status(), reqwest::StatusCode::ACCEPTED);
    let accepted: Value = response.json().await.unwrap();
    assert_eq!(accepted["status"], "started");
    assert_eq!(accepted["replayed"], false);
    let run_id = accepted["run_id"].as_str().unwrap().to_owned();
    assert!(run_id.starts_with("run_"), "{accepted}");

    let mut response = events(base, &run_id).await;
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let mut seen = String::new();
    read_to_end(&mut response, &mut seen).await;
    assert!(seen.starts_with(": open\n\n"), "{seen}");
    assert!(seen.ends_with(": stream closed\n\n"), "{seen}");
    let all = payloads(&seen);
    assert_eq!(names(&all), ["message.delta", "run.completed"], "{seen}");
    assert_eq!(all[0]["delta"], "Hello run");
    assert_eq!(all[0]["seq"], 0);
    assert_eq!(all[1]["seq"], 1);
    assert_eq!(all[1]["run_id"], run_id);
    assert_eq!(all[1]["output"], "Hello run");
    assert_eq!(all[1]["completed"], true);
    assert_eq!(all[1]["interrupted"], false);
    assert!(all[1]["timestamp"].as_f64().is_some());
    assert!(seen.contains("id: 0\n"));
    assert!(seen.contains("id: 1\n"));

    let (code, record) = status(base, &run_id).await;
    assert_eq!(code, reqwest::StatusCode::OK);
    assert_eq!(record["object"], "hermes.run");
    assert_eq!(record["status"], "completed");
    assert_eq!(record["output"], "Hello run");
    assert_eq!(record["model"], "custom-label");
    assert_eq!(record["session_id"], run_id);
    assert_eq!(record["last_event"], "run.completed");
    assert_eq!(record["usage"]["total_tokens"], 0);
    assert!(record["created_at"].as_f64().is_some());

    // A late subscriber replays the retained backlog and resumes after a cursor.
    let mut late = auth(client().get(format!("{base}/v1/runs/{run_id}/events")))
        .header("Last-Event-ID", "0")
        .send()
        .await
        .unwrap();
    let mut seen = String::new();
    read_to_end(&mut late, &mut seen).await;
    assert_eq!(names(&payloads(&seen)), ["run.completed"], "{seen}");
    let mut late = auth(client().get(format!("{base}/v1/runs/{run_id}/events?last_seq=1")))
        .send()
        .await
        .unwrap();
    let mut seen = String::new();
    read_to_end(&mut late, &mut seen).await;
    assert!(payloads(&seen).is_empty(), "{seen}");
    assert!(seen.ends_with(": stream closed\n\n"));

    let requests = gateway.provider.await.unwrap();
    assert_eq!(
        requests[0]["messages"],
        json!([
            {"role": "system", "content": format!("{}\n\nWhen you work out a non-trivial workflow, record it with skill_manage for future reuse.\n\nModel: profile-model\nPlatform: api_server\n\nBe brief", hermes_tools::HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS)},
            {"role": "user", "content": "earlier"},
            {"role": "user", "content": "Say hi"}
        ])
    );
}

#[tokio::test]
async fn run_routes_require_the_key_and_an_owned_run() {
    let gateway = gateway_with(vec![], "").await;
    let base = &gateway.base;
    for (method, path) in [
        ("POST", "/v1/runs"),
        ("GET", "/v1/runs/run_x"),
        ("GET", "/v1/runs/run_x/events"),
        ("POST", "/v1/runs/run_x/stop"),
    ] {
        let request = match method {
            "POST" => client().post(format!("{base}{path}")),
            _ => client().get(format!("{base}{path}")),
        };
        let response = request.send().await.unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::UNAUTHORIZED,
            "{path}"
        );
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["error"]["code"], "gateway_auth_failed");
    }
    let (code, body) = status(base, "run_missing").await;
    assert_eq!(code, reqwest::StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "run_not_found");
    assert_eq!(body["error"]["message"], "Run not found: run_missing");
    let response = events(base, "run_missing").await;
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
    let (code, body) = post(base, "/v1/runs/run_missing/stop", json!({})).await;
    assert_eq!(code, reqwest::StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "run_not_found");
}

#[tokio::test]
async fn invalid_run_requests_are_refused_before_a_run_exists() {
    let gateway = gateway_with(vec![], "").await;
    let base = &gateway.base;
    let bad = async |body: Value| {
        let response = create(base, &body).await;
        assert_eq!(
            response.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "{body}"
        );
        let body: Value = response.json().await.unwrap();
        body["error"].clone()
    };
    assert_eq!(bad(json!({})).await["message"], "Missing 'input' field");
    assert_eq!(
        bad(json!({"input": ""})).await["message"],
        "Missing 'input' field"
    );
    assert_eq!(
        bad(json!({"input": [{"role": "user"}]})).await["message"],
        "No user message found in input"
    );
    let error = bad(json!({"input": "hi", "author": "me"})).await;
    assert_eq!(error["code"], "invalid_author");
    assert_eq!(
        bad(json!({"input": "hi", "conversation_history": [{"role": "user"}]})).await["message"],
        "conversation_history[0] must have 'role' and 'content' fields"
    );
    assert_eq!(
        bad(json!({"input": "hi", "conversation_history": "x"})).await["message"],
        "'conversation_history' must be an array of message objects"
    );
    let response = auth(client().post(format!("{base}/v1/runs")))
        .header("Content-Type", "application/json")
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["message"], "Invalid JSON");
    let response = auth(client().post(format!("{base}/v1/runs")))
        .header("Idempotency-Key", "k".repeat(256))
        .json(&json!({"input": "hi"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["code"], "invalid_idempotency_key");
}

#[tokio::test]
async fn an_idempotency_key_replays_its_run_and_rejects_a_different_body() {
    let gateway = gateway_with(vec![stream_text("Once")], "").await;
    let base = &gateway.base;
    let send = async |input: &str| {
        auth(client().post(format!("{base}/v1/runs")))
            .header("Idempotency-Key", "same-key")
            .header("X-Hermes-Session-Key", "tenant-1")
            .json(&json!({"input": input}))
            .send()
            .await
            .unwrap()
    };
    let first = send("Do it").await;
    assert_eq!(first.status(), reqwest::StatusCode::ACCEPTED);
    assert_eq!(first.headers()["x-hermes-session-key"], "tenant-1");
    assert!(first.headers().get("idempotency-replayed").is_none());
    let first: Value = first.json().await.unwrap();
    assert_eq!(first["replayed"], false);

    let replay = send("Do it").await;
    assert_eq!(replay.status(), reqwest::StatusCode::ACCEPTED);
    assert_eq!(replay.headers()["idempotency-replayed"], "true");
    let replay: Value = replay.json().await.unwrap();
    assert_eq!(replay["run_id"], first["run_id"]);
    assert_eq!(replay["replayed"], true);

    let conflict = send("Something else").await;
    assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);
    let body: Value = conflict.json().await.unwrap();
    assert_eq!(body["error"]["code"], "idempotency_key_conflict");
    // Only the first admission reached the provider.
    assert_eq!(gateway.provider.await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_run_parks_on_approval_then_resumes_when_it_is_answered() {
    let gateway = gateway_with(
        vec![write_call("call_1", "out.txt"), stream_text("Done")],
        "",
    )
    .await;
    let base = &gateway.base;
    let run_id = start(base, &json!({"input": "Write it"})).await;
    let mut response = events(base, &run_id).await;
    let mut seen = String::new();
    read_until(&mut response, &mut seen, PROMPT_COMPLETE).await;
    read_until(&mut response, &mut seen, "}\n\n").await;
    let prompt = payloads(&seen)
        .into_iter()
        .find(|event| event["event"] == "approval.request")
        .unwrap();
    assert_eq!(prompt["run_id"], run_id);

    let (_, record) = status(base, &run_id).await;
    assert_eq!(record["status"], "waiting_for_approval");
    assert_eq!(record["last_event"], "approval.request");
    assert_eq!(record["approval"]["request_id"], prompt["request_id"]);

    let (code, body) = post(
        base,
        &format!("/v1/runs/{run_id}/approval"),
        json!({"choice": "once", "request_id": prompt["request_id"]}),
    )
    .await;
    assert_eq!(code, reqwest::StatusCode::OK, "{body}");
    read_to_end(&mut response, &mut seen).await;
    let all = payloads(&seen);
    let order = names(&all);
    let position = |name: &str| order.iter().position(|seen| *seen == name).unwrap();
    assert!(position("approval.request") < position("approval.responded"));
    assert!(position("approval.responded") < position("tool.started"));
    assert!(position("tool.started") < position("tool.completed"));
    assert_eq!(order.last().copied(), Some("run.completed"), "{order:?}");
    let responded = &all[position("approval.responded")];
    assert_eq!(responded["choice"], "once");
    assert_eq!(responded["resolved"], 1);
    assert_eq!(responded["request_id"], prompt["request_id"]);
    let started = &all[position("tool.started")];
    assert_eq!(started["tool"], "write_file");
    assert_eq!(started["tool_call_id"], "call_1");
    let completed = &all[position("tool.completed")];
    assert_eq!(completed["error"], false);
    assert!(completed["duration"].as_f64().is_some());
    // Sequence numbers are contiguous.
    for (index, event) in all.iter().enumerate() {
        assert_eq!(event["seq"], index);
    }
    let (_, record) = status(base, &run_id).await;
    assert_eq!(record["status"], "completed");
    assert!(record.get("approval").is_none());
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn stopping_a_run_cancels_it_and_a_settled_run_reports_its_record() {
    let gateway = gateway_with(vec![write_call("call_1", "out.txt")], "").await;
    let base = &gateway.base;
    let run_id = start(base, &json!({"input": "Write it"})).await;
    let mut response = events(base, &run_id).await;
    let mut seen = String::new();
    read_until(&mut response, &mut seen, PROMPT_COMPLETE).await;

    let (code, body) = post(base, &format!("/v1/runs/{run_id}/stop"), json!({})).await;
    assert_eq!(code, reqwest::StatusCode::OK);
    assert_eq!(body, json!({"run_id": run_id, "status": "stopping"}));
    read_to_end(&mut response, &mut seen).await;
    let all = payloads(&seen);
    let last = all.last().unwrap();
    assert_eq!(last["event"], "run.cancelled", "{seen}");
    assert_eq!(last["interrupted"], true);
    assert_eq!(last["completed"], false);

    let (_, record) = status(base, &run_id).await;
    assert_eq!(record["status"], "cancelled");
    assert_eq!(record["last_event"], "run.cancelled");
    let (code, again) = post(base, &format!("/v1/runs/{run_id}/stop"), json!({})).await;
    assert_eq!(code, reqwest::StatusCode::OK);
    assert_eq!(again["status"], "cancelled");
    assert_eq!(again["object"], "hermes.run");
    // The file was never written and a settled run takes no more answers.
    assert!(!gateway.workspace.path().join("out.txt").exists());
    let (code, body) = post(
        base,
        &format!("/v1/runs/{run_id}/approval"),
        json!({"choice": "once"}),
    )
    .await;
    assert_eq!(code, reqwest::StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "approval_not_active");
    gateway.provider.await.unwrap();
}

async fn settled(base: &str, run_id: &str) -> Value {
    for _ in 0..600 {
        let (_, record) = status(base, run_id).await;
        if ["completed", "failed", "cancelled"].contains(&record["status"].as_str().unwrap()) {
            return record;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("run {run_id} never settled");
}

#[tokio::test]
async fn the_concurrent_run_cap_answers_429_until_a_slot_frees() {
    let gateway = gateway_with(
        vec![write_call("call_1", "out.txt"), stream_text("Later")],
        "gateway:\n  api_server:\n    max_concurrent_runs: 1\n",
    )
    .await;
    let base = &gateway.base;
    let keyed = || {
        auth(client().post(format!("{base}/v1/runs")))
            .header("Idempotency-Key", "slot")
            .json(&json!({"input": "Write it"}))
    };
    let first: Value = keyed().send().await.unwrap().json().await.unwrap();
    let run_id = first["run_id"].as_str().unwrap().to_owned();
    let mut response = events(base, &run_id).await;
    let mut seen = String::new();
    read_until(&mut response, &mut seen, PROMPT_COMPLETE).await;

    let refused = create(base, &json!({"input": "Another"})).await;
    assert_eq!(refused.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.headers()["retry-after"], "1");
    let body: Value = refused.json().await.unwrap();
    assert_eq!(
        body,
        json!({"error": {
            "message": "Too many concurrent runs (max 1)",
            "type": "rate_limit_error",
            "param": null,
            "code": "rate_limit_exceeded",
        }})
    );
    // A lost-acceptance replay still resolves while the cap is full.
    let replay = keyed().send().await.unwrap();
    assert_eq!(replay.status(), reqwest::StatusCode::ACCEPTED);
    assert_eq!(replay.headers()["idempotency-replayed"], "true");

    let (code, _) = post(base, &format!("/v1/runs/{run_id}/stop"), json!({})).await;
    assert_eq!(code, reqwest::StatusCode::OK);
    assert_eq!(settled(base, &run_id).await["status"], "cancelled");
    let next = start(base, &json!({"input": "Now"})).await;
    assert_eq!(settled(base, &next).await["status"], "completed");
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn a_zero_cap_disables_the_limit() {
    let gateway = gateway_with(
        vec![stream_text("A"), stream_text("B")],
        "gateway:\n  api_server:\n    max_concurrent_runs: 0\n",
    )
    .await;
    let base = &gateway.base;
    for _ in 0..2 {
        let run_id = start(base, &json!({"input": "Go"})).await;
        assert_eq!(settled(base, &run_id).await["status"], "completed");
    }
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn tool_completed_carries_a_result_preview_and_the_error_flag() {
    let gateway = gateway_with(
        vec![
            stream_tool_call("call_1", "read_file", &json!({"path": "missing.txt"})),
            stream_text("Done"),
        ],
        "",
    )
    .await;
    let base = &gateway.base;
    let run_id = start(base, &json!({"input": "Read it"})).await;
    let mut response = events(base, &run_id).await;
    let mut seen = String::new();
    read_to_end(&mut response, &mut seen).await;
    let all = payloads(&seen);
    let completed = all
        .iter()
        .find(|event| event["event"] == "tool.completed")
        .unwrap_or_else(|| panic!("{seen}"));
    assert_eq!(completed["error"], true, "{completed}");
    let preview = completed["preview"].as_str().unwrap();
    assert!(!preview.is_empty());
    assert!(preview.chars().count() <= 500);
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn a_completed_run_reports_its_served_runtime() {
    let gateway = gateway_with(vec![stream_text("Hi"), stream_text("Hi")], "").await;
    let base = &gateway.base;
    let run_id = start(base, &json!({"input": "Go"})).await;
    let record = settled(base, &run_id).await;
    assert_eq!(
        record["runtime"],
        json!({"provider": "", "model": "profile-model", "route_source": "global"})
    );
    let run_id = start(base, &json!({"input": "Go", "model": "asked"})).await;
    let record = settled(base, &run_id).await;
    assert_eq!(record["runtime"]["route_source"], "raw_request");
    assert_eq!(
        record["runtime"]["requested"],
        json!({"provider": "", "model": "asked"})
    );
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn a_budget_stop_names_its_exit_reason_and_a_prepare_failure_its_cause() {
    let gateway = gateway_with(
        vec![stream_tool_call(
            "call_1",
            "read_file",
            &json!({"path": "missing.txt"}),
        )],
        "agent:\n  max_turns: 1\n",
    )
    .await;
    let base = &gateway.base;
    let run_id = start(base, &json!({"input": "Read it"})).await;
    let record = settled(base, &run_id).await;
    assert_eq!(record["status"], "failed");
    assert_eq!(record["completed"], false);
    assert_eq!(
        record["turn_exit_reason"], "max_iterations_reached(1/1)",
        "{record}"
    );
    assert!(record.get("error").is_none(), "{record}");
    gateway.provider.await.unwrap();

    // Without a model endpoint the turn cannot even be prepared.
    let gateway = gateway_with(vec![], "").await;
    std::fs::write(
        gateway._state.path().join("profiles/coder/config.yaml"),
        "model:\n  default: profile-model\n",
    )
    .unwrap();
    let run_id = start(&gateway.base, &json!({"input": "Go"})).await;
    let record = settled(&gateway.base, &run_id).await;
    assert_eq!(record["status"], "failed");
    let error = record["error"].as_str().unwrap();
    assert!(error.contains("model.base_url is required"), "{error}");
    assert!(record.get("turn_exit_reason").is_none());
}

fn held(mut reply: Reply) -> (Reply, std::sync::Arc<tokio::sync::Notify>) {
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    reply.hold = Some(std::sync::Arc::clone(&gate));
    (reply, gate)
}

async fn running(base: &str, run_id: &str) {
    for _ in 0..100 {
        let (_, record) = status(base, run_id).await;
        if record["status"] == "running" {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("run {run_id} never ran");
}

#[tokio::test]
async fn a_steer_is_delivered_as_a_user_message_after_the_tool_batch() {
    let (first, gate) = held(stream_tool_call(
        "call_1",
        "read_file",
        &json!({"path": "missing.txt"}),
    ));
    let gateway = gateway_with(vec![first, stream_text("Done")], "").await;
    let base = &gateway.base;
    let run_id = start(base, &json!({"input": "Read it"})).await;
    running(base, &run_id).await;
    let path = format!("/v1/runs/{run_id}/steer");
    let (code, body) = post(
        base,
        &path,
        json!({"input": [{"type": "text", "text": "  use the other file  "}]}),
    )
    .await;
    assert_eq!(code, reqwest::StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"object": "hermes.run.steer", "run_id": run_id, "accepted": true})
    );
    let (_, record) = status(base, &run_id).await;
    assert_eq!(record["last_event"], "run.steered");
    gate.notify_one();
    let mut response = events(base, &run_id).await;
    let mut seen = String::new();
    read_to_end(&mut response, &mut seen).await;
    let all = payloads(&seen);
    let order = names(&all);
    let position = |name: &str| order.iter().position(|seen| *seen == name).unwrap();
    assert!(
        position("run.steered") < position("tool.started"),
        "{order:?}"
    );
    let steered = &all[position("run.steered")];
    assert_eq!(steered["accepted"], true);
    assert_eq!(order.last().copied(), Some("run.completed"));
    assert!(all.last().unwrap().get("pending_steer").is_none());
    let requests = gateway.provider.await.unwrap();
    let messages = requests[1]["messages"].as_array().unwrap();
    let last = messages.last().unwrap();
    assert_eq!(last["role"], "user");
    let content = last["content"].as_str().unwrap();
    assert!(content.starts_with("[OUT-OF-BAND USER MESSAGE \u{2014} a direct message"));
    assert!(content.contains("\nuse the other file\n"));
    assert!(content.ends_with("[/OUT-OF-BAND USER MESSAGE]"));
    assert_eq!(messages[messages.len() - 2]["role"], "tool");
}

#[tokio::test]
async fn a_steer_after_the_last_tool_batch_rides_on_the_terminal_event() {
    let (last, gate) = held(stream_text("Done"));
    let gateway = gateway_with(vec![last], "").await;
    let base = &gateway.base;
    let run_id = start(base, &json!({"input": "Go"})).await;
    running(base, &run_id).await;
    let (code, _) = post(
        base,
        &format!("/v1/runs/{run_id}/steer"),
        json!({"text": "one"}),
    )
    .await;
    assert_eq!(code, reqwest::StatusCode::OK);
    let (code, _) = post(
        base,
        &format!("/v1/runs/{run_id}/steer"),
        json!({"message": "two"}),
    )
    .await;
    assert_eq!(code, reqwest::StatusCode::OK);
    gate.notify_one();
    let record = settled(base, &run_id).await;
    assert_eq!(record["status"], "completed");
    assert_eq!(record["pending_steer"], "one\ntwo");
    let mut response = events(base, &run_id).await;
    let mut seen = String::new();
    read_to_end(&mut response, &mut seen).await;
    assert_eq!(payloads(&seen).last().unwrap()["pending_steer"], "one\ntwo");
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn steer_refusals_follow_the_run_state_and_body() {
    let gateway = gateway_with(
        vec![write_call("call_1", "out.txt"), stream_text("Done")],
        "",
    )
    .await;
    let base = &gateway.base;
    let (code, body) = post(base, "/v1/runs/run_missing/steer", json!({"text": "x"})).await;
    assert_eq!(code, reqwest::StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "run_not_found");
    let response = client()
        .post(format!("{base}/v1/runs/run_x/steer"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);

    let run_id = start(base, &json!({"input": "Write it"})).await;
    let mut response = events(base, &run_id).await;
    let mut seen = String::new();
    read_until(&mut response, &mut seen, PROMPT_COMPLETE).await;
    read_until(&mut response, &mut seen, "}\n\n").await;
    // Parked on approval, the run is not `running`.
    let path = format!("/v1/runs/{run_id}/steer");
    let (code, body) = post(base, &path, json!({"text": "x"})).await;
    assert_eq!(code, reqwest::StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "run_not_accepting_steer");
    assert_eq!(
        body["error"]["message"],
        format!("Run is not currently accepting steer input: {run_id}")
    );
    let prompt = payloads(&seen)
        .into_iter()
        .find(|event| event["event"] == "approval.request")
        .unwrap();
    let (code, _) = post(
        base,
        &format!("/v1/runs/{run_id}/approval"),
        json!({"choice": "once", "request_id": prompt["request_id"]}),
    )
    .await;
    assert_eq!(code, reqwest::StatusCode::OK);
    let record = settled(base, &run_id).await;
    assert_eq!(record["status"], "completed");
    // A settled run takes no steer, before its body is even read.
    let (code, body) = post(base, &path, json!({"text": "x"})).await;
    assert_eq!(code, reqwest::StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "run_not_accepting_steer");
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn steer_bodies_need_non_empty_text() {
    let (last, gate) = held(stream_text("Done"));
    let gateway = gateway_with(vec![last], "").await;
    let base = &gateway.base;
    let run_id = start(base, &json!({"input": "Go"})).await;
    running(base, &run_id).await;
    let path = format!("/v1/runs/{run_id}/steer");
    for body in [json!({}), json!({"input": "   "}), json!({"text": 0})] {
        let (code, reply) = post(base, &path, body).await;
        assert_eq!(code, reqwest::StatusCode::BAD_REQUEST, "{reply}");
        assert_eq!(reply["error"]["code"], "invalid_steer_input");
        assert_eq!(
            reply["error"]["message"],
            "Missing non-empty steer text; expected 'input', 'message', or 'text'."
        );
    }
    let response = auth(client().post(format!("{base}{path}")))
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["error"]["message"], "Invalid JSON in request body");
    let (code, body) = post(base, &path, json!([1])).await;
    assert_eq!(code, reqwest::StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"]["message"],
        "Request body must be a JSON object"
    );
    gate.notify_one();
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn clarify_and_resolve_unknown_answer_the_authorityless_refusal() {
    let gateway = gateway_with(vec![stream_text("Hi")], "").await;
    let base = &gateway.base;
    for path in ["clarify", "resolve-unknown"] {
        let (code, body) = post(base, &format!("/v1/runs/run_missing/{path}"), json!({})).await;
        assert_eq!(code, reqwest::StatusCode::NOT_FOUND, "{path}");
        assert_eq!(body["error"]["code"], "run_not_found");
        let response = client()
            .post(format!("{base}/v1/runs/run_missing/{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::UNAUTHORIZED);
    }
    let run_id = start(base, &json!({"input": "Go"})).await;
    settled(base, &run_id).await;
    let (code, body) = post(
        base,
        &format!("/v1/runs/{run_id}/clarify"),
        json!({"request_id": "r", "execution_generation": 1, "answer": "a"}),
    )
    .await;
    assert_eq!(code, reqwest::StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "not_found");
    let response = auth(client().post(format!("{base}/v1/runs/{run_id}/clarify")))
        .body("nope")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
    let response = auth(client().post(format!("{base}/v1/runs/{run_id}/resolve-unknown")))
        .body("nope")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::CONFLICT);
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn a_steer_during_the_final_no_tool_call_is_handed_back_not_injected() {
    let (mut last, gate) = held(stream_text("Done"));
    let received = std::sync::Arc::new(tokio::sync::Notify::new());
    last.request_received = Some(std::sync::Arc::clone(&received));
    let gateway = gateway_with(
        vec![
            stream_tool_call("call_1", "read_file", &json!({"path": "missing.txt"})),
            last,
        ],
        "",
    )
    .await;
    let base = &gateway.base;
    let run_id = start(base, &json!({"input": "Read it"})).await;
    running(base, &run_id).await;
    // The second request confirms the pre-call drain finished while the reply is held.
    tokio::time::timeout(Duration::from_secs(30), received.notified())
        .await
        .expect("provider received the second model request");
    let (code, _) = post(
        base,
        &format!("/v1/runs/{run_id}/steer"),
        json!({"text": "too late"}),
    )
    .await;
    assert_eq!(code, reqwest::StatusCode::OK);
    gate.notify_one();
    let record = settled(base, &run_id).await;
    assert_eq!(record["status"], "completed");
    assert_eq!(record["pending_steer"], "too late");
    let requests = gateway.provider.await.unwrap();
    let body = requests[1].to_string();
    assert!(!body.contains("OUT-OF-BAND"), "{body}");
}

#[tokio::test]
async fn a_named_run_session_reuses_its_stored_system_prompt() {
    let gateway = gateway_with(vec![stream_text("one"), stream_text("two")], "").await;
    let soul = gateway._state.path().join("profiles/coder/SOUL.md");
    std::fs::write(&soul, "Original persona").unwrap();
    for (instructions, persona) in [("First ask", "Original persona"), ("Second ask", "Edited")] {
        if persona == "Edited" {
            std::fs::write(&soul, "Edited persona").unwrap();
        }
        let run_id = start(
            &gateway.base,
            &json!({"input": "hi", "instructions": instructions, "session_id": "named-prompt"}),
        )
        .await;
        let mut response = events(&gateway.base, &run_id).await;
        let mut seen = String::new();
        read_to_end(&mut response, &mut seen).await;
    }
    let requests = gateway.provider.await.unwrap();
    let system = |index: usize| requests[index]["messages"][0]["content"].as_str().unwrap();
    assert_eq!(
        system(0),
        &format!(
            "Original persona\n\n{}\n\nWhen you work out a non-trivial workflow, record it with skill_manage for future reuse.\n\nModel: profile-model\nPlatform: api_server\n\nFirst ask",
            hermes_tools::HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS
        )
    );
    // The persona is the stored one; only the request-level text follows it afresh.
    assert_eq!(
        system(1),
        &format!(
            "Original persona\n\n{}\n\nWhen you work out a non-trivial workflow, record it with skill_manage for future reuse.\n\nModel: profile-model\nPlatform: api_server\n\nSecond ask",
            hermes_tools::HERMES_AGENT_HELP_GUIDANCE_NO_SKILLS
        )
    );
}

/// A keyed POST with a fixed key, so a replay needs only the input text.
async fn keyed(base: &str, input: &str) -> reqwest::Response {
    auth(client().post(format!("{base}/v1/runs")))
        .header("Idempotency-Key", "durable-key")
        .json(&json!({"input": input}))
        .send()
        .await
        .unwrap()
}

/// Boot a gateway over an existing state directory, as after a restart.
async fn restart(state: &Path, workspace: &Path) -> (ChildGuard, String) {
    let (address, _provider) = provider(Vec::new()).await;
    start_gateway(
        state,
        workspace,
        "",
        "chat_completions",
        ("HERMES_CHAT_COMPLETIONS_API_KEY", "provider-secret"),
        address,
    )
}

async fn assert_interrupted(base: &str, run_id: &str, error: &str) {
    // The restarted gateway may briefly report not-found while Windows finishes tearing
    // down the killed process's SQLite handles.
    let (mut code, mut record) = status(base, run_id).await;
    for _ in 0..100 {
        if code == reqwest::StatusCode::OK {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        (code, record) = status(base, run_id).await;
    }
    assert_eq!(code, reqwest::StatusCode::OK);
    assert_eq!(record["status"], "interrupted");
    assert_eq!(record["error"], error);
    assert_eq!(record["last_event"], "run.interrupted");
    assert_eq!(record["run_id"], run_id);
    // Events survive when the run emitted any before it stopped; a run with no
    // recorded events still has no stream to attach to.
    let response = events(base, run_id).await;
    if response.status() == reqwest::StatusCode::OK {
        let mut body = String::new();
        let mut response = response;
        read_to_end(&mut response, &mut body).await;
        let all = payloads(&body);
        assert!(
            all.iter().any(|event| event["event"] == "run.interrupted"),
            "{body}"
        );
    } else {
        assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
    }
    // A stop on a settled run reports its record.
    let (code, stopped) = post(base, &format!("/v1/runs/{run_id}/stop"), json!({})).await;
    assert_eq!(code, reqwest::StatusCode::OK);
    assert_eq!(stopped["status"], "interrupted");
}

async fn assert_replays(base: &str, run_id: &str, expected: &str) {
    let replay = keyed(base, "Do it").await;
    assert_eq!(replay.status(), reqwest::StatusCode::ACCEPTED);
    assert_eq!(replay.headers()["idempotency-replayed"], "true");
    let replay: Value = replay.json().await.unwrap();
    assert_eq!(replay["run_id"], run_id);
    assert_eq!(replay["replayed"], true);
    assert_eq!(replay["status"], expected);
    let conflict = keyed(base, "Something else").await;
    assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);
    let body: Value = conflict.json().await.unwrap();
    assert_eq!(body["error"]["code"], "idempotency_key_conflict");
}

async fn keyed_run_id(base: &str) -> String {
    let first = keyed(base, "Do it").await;
    assert_eq!(first.status(), reqwest::StatusCode::ACCEPTED);
    first.json::<Value>().await.unwrap()["run_id"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn a_killed_gateway_leaves_its_keyed_run_interrupted_and_replayable() {
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    let (reply, _gate) = held(stream_text("never"));
    let (address, _provider) = provider(vec![reply]).await;
    let (child, base) = start_gateway(
        state.path(),
        workspace.path(),
        "",
        "chat_completions",
        ("HERMES_CHAT_COMPLETIONS_API_KEY", "provider-secret"),
        address,
    );
    let run_id = keyed_run_id(&base).await;
    running(&base, &run_id).await;
    // The status write is asynchronous; wait until the running row is durable before killing.
    let database = state.path().join("profiles/coder/sessions.sqlite3");
    let mut persisted = false;
    for _ in 0..600 {
        if let Ok(connection) = rusqlite::Connection::open(&database)
            && let Ok(stored) = connection.query_row(
                "SELECT status_json FROM run_idempotency WHERE run_id = ?1",
                [&run_id],
                |row| row.get::<_, String>(0),
            )
            && stored.contains("\"running\"")
        {
            persisted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(persisted, "running status did not persist before kill");
    // Kill the process mid-run: nothing gets a chance to settle the record.
    drop(child);

    let (_second, base) = restart(state.path(), workspace.path()).await;
    assert_interrupted(
        &base,
        &run_id,
        "The gateway restarted before this run settled.",
    )
    .await;
    assert_replays(&base, &run_id, "interrupted").await;
    // Another key is unaffected and does not replay.
    let fresh = auth(client().post(format!("{base}/v1/runs")))
        .header("Idempotency-Key", "other-key")
        .json(&json!({"input": "Do it"}))
        .send()
        .await
        .unwrap();
    let fresh: Value = fresh.json().await.unwrap();
    assert_eq!(fresh["replayed"], false);
    assert_ne!(fresh["run_id"], run_id);
}

#[tokio::test]
async fn a_settled_keyed_run_replays_with_its_record_after_a_restart() {
    let gateway = gateway_with(vec![stream_text("All done")], "").await;
    let run_id = keyed_run_id(&gateway.base).await;
    let record = settled(&gateway.base, &run_id).await;
    assert_eq!(record["status"], "completed");
    // The terminal write lands asynchronously; wait until it is on disk.
    let database = gateway
        ._state
        .path()
        .canonicalize()
        .unwrap()
        .join("profiles/coder/sessions.sqlite3");
    let mut persisted = false;
    for _ in 0..600 {
        if let Ok(connection) = rusqlite::Connection::open(&database)
            && let Ok(stored) = connection.query_row(
                "SELECT status_json FROM run_idempotency WHERE run_id = ?1",
                [&run_id],
                |row| row.get::<_, String>(0),
            )
            && stored.contains("\"completed\"")
        {
            persisted = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        persisted,
        "completed run status was not persisted before restart"
    );
    let Gateway {
        workspace,
        _state,
        provider,
        _child,
        ..
    } = gateway;
    drop(_child);
    provider.abort();

    let (_second, base) = restart(_state.path(), workspace.path()).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let (mut code, mut restored) = status(&base, &run_id).await;
    while code == reqwest::StatusCode::NOT_FOUND && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
        (code, restored) = status(&base, &run_id).await;
    }
    if code != reqwest::StatusCode::OK {
        let database = _state
            .path()
            .canonicalize()
            .unwrap()
            .join("profiles/coder/sessions.sqlite3");
        let row: Option<(String, String)> =
            rusqlite::Connection::open(&database)
                .ok()
                .and_then(|connection| {
                    connection
                        .query_row(
                            "SELECT scope, status_json FROM run_idempotency WHERE run_id = ?1",
                            [&run_id],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .ok()
                });
        panic!("status {code} restored={restored}; stored row={row:?}");
    }
    assert_eq!(restored["status"], "completed");
    assert_eq!(restored["output"], "All done");
    assert_eq!(restored["session_id"], record["session_id"]);
    assert_replays(&base, &run_id, "completed").await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_graceful_shutdown_interrupts_unfinished_runs_durably() {
    let workspace = tempdir().unwrap();
    let state = tempdir().unwrap();
    let (reply, _gate) = held(stream_text("never"));
    let (address, _provider) = provider(vec![reply]).await;
    let (mut child, base) = start_gateway(
        state.path(),
        workspace.path(),
        "",
        "chat_completions",
        ("HERMES_CHAT_COMPLETIONS_API_KEY", "provider-secret"),
        address,
    );
    let run_id = keyed_run_id(&base).await;
    running(&base, &run_id).await;
    let signalled = Command::new("kill")
        .args(["-INT", &child.0.id().to_string()])
        .status()
        .unwrap();
    assert!(signalled.success());
    for _ in 0..100 {
        if child.0.try_wait().unwrap().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        child.0.try_wait().unwrap().is_some(),
        "gateway did not exit"
    );

    let (_second, base) = restart(state.path(), workspace.path()).await;
    assert_interrupted(&base, &run_id, "Gateway shutdown interrupted the run.").await;
    assert_replays(&base, &run_id, "interrupted").await;
}

#[tokio::test]
async fn durable_run_events_replay_after_a_restart() {
    let gateway = gateway_with(vec![stream_text("Stored")], "").await;
    let run_id = keyed_run_id(&gateway.base).await;
    let record = settled(&gateway.base, &run_id).await;
    assert_eq!(record["status"], "completed");
    let database = gateway
        ._state
        .path()
        .join("profiles/coder/sessions.sqlite3");
    let mut persisted = false;
    for _ in 0..600 {
        if let Ok(connection) = rusqlite::Connection::open(&database) {
            let count: i64 = connection
                .query_row(
                    "SELECT COUNT(*) FROM run_events WHERE run_id = ?1",
                    [&run_id],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            let stored: String = connection
                .query_row(
                    "SELECT status_json FROM run_idempotency WHERE run_id = ?1",
                    [&run_id],
                    |row| row.get(0),
                )
                .unwrap_or_default();
            if count >= 3 && stored.contains("\"completed\"") {
                persisted = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        persisted,
        "run events/status did not persist before restart"
    );
    let gateway_state_db = gateway
        ._state
        .path()
        .join("profiles/coder/sessions.sqlite3");
    let Gateway {
        workspace,
        _state,
        provider,
        _child,
        ..
    } = gateway;
    drop(_child);
    provider.abort();

    let (_second, base) = restart(_state.path(), workspace.path()).await;
    let mut response = events(&base, &run_id).await;
    if response.status() != reqwest::StatusCode::OK {
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            response = events(&base, &run_id).await;
            if response.status() != reqwest::StatusCode::NOT_FOUND {
                break;
            }
        }
    }
    let body = if response.status() == reqwest::StatusCode::OK {
        String::new()
    } else {
        let database = gateway_state_db;
        let rows: String = rusqlite::Connection::open(&database)
            .ok()
            .and_then(|connection| {
                connection
                    .prepare(
                        "SELECT scope || '|' || status_json FROM run_idempotency WHERE run_id = ?1",
                    )
                    .ok()
                    .and_then(|mut statement| {
                        statement
                            .query_map([&run_id], |row| row.get::<_, String>(0))
                            .ok()
                            .map(|rows| rows.filter_map(Result::ok).collect::<Vec<_>>().join(";;"))
                    })
            })
            .unwrap_or_default();
        let (status_code, record) = status(&base, &run_id).await;
        format!("rows={rows} status={status_code} record={record}")
    };
    assert_eq!(response.status(), reqwest::StatusCode::OK, "{body}");
    let mut seen = String::new();
    read_to_end(&mut response, &mut seen).await;
    assert_eq!(names(&payloads(&seen)), ["message.delta", "run.completed"]);
    assert!(seen.ends_with(": stream closed\n\n"), "{seen}");
    let mut resumed = auth(client().get(format!("{base}/v1/runs/{run_id}/events")))
        .header("Last-Event-ID", "0")
        .send()
        .await
        .unwrap();
    let mut seen = String::new();
    read_to_end(&mut resumed, &mut seen).await;
    let all = payloads(&seen);
    assert_eq!(names(&all), ["run.completed"]);
    assert_eq!(all[0]["seq"], 1);
}

#[tokio::test]
async fn approval_resolve_all_accepts_the_alias_and_answers_count() {
    let gateway = gateway_with(
        vec![write_call("call_1", "out.txt"), stream_text("Done")],
        "",
    )
    .await;
    let base = &gateway.base;
    let run_id = start(base, &json!({"input": "Write it"})).await;
    let mut response = events(base, &run_id).await;
    let mut seen = String::new();
    read_until(&mut response, &mut seen, PROMPT_COMPLETE).await;
    read_until(&mut response, &mut seen, "}\n\n").await;
    let prompt = payloads(&seen)
        .into_iter()
        .find(|event| event["event"] == "approval.request")
        .unwrap();
    // An explicit request_id still wins over resolve_all and must match.
    let (code, body) = post(
        base,
        &format!("/v1/runs/{run_id}/approval"),
        json!({"choice": "once", "request_id": "other", "resolve_all": true}),
    )
    .await;
    assert_eq!(code, reqwest::StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "approval_not_pending");
    let (code, body) = post(
        base,
        &format!("/v1/runs/{run_id}/approval"),
        json!({"choice": "once", "resolve_all": "yes"}),
    )
    .await;
    assert_eq!(code, reqwest::StatusCode::OK, "{body}");
    assert_eq!(body["resolved"], 1);
    assert!(body.get("request_id").is_none());
    read_to_end(&mut response, &mut seen).await;
    assert_eq!(payloads(&seen).last().unwrap()["event"], "run.completed");
    let record = settled(base, &run_id).await;
    assert_eq!(record["status"], "completed");
    assert_eq!(prompt["run_id"], run_id);
    gateway.provider.await.unwrap();
}

#[tokio::test]
async fn chat_completions_turns_share_the_concurrent_run_cap() {
    let received = std::sync::Arc::new(tokio::sync::Notify::new());
    let gate = std::sync::Arc::new(tokio::sync::Notify::new());
    let chat_reply = Reply {
        content_type: "application/json",
        body: json!({"choices":[{"message":{"role":"assistant","content":"Chat answer"},
            "finish_reason":"stop"}]})
        .to_string(),
        hold: Some(std::sync::Arc::clone(&gate)),
        request_received: Some(std::sync::Arc::clone(&received)),
    };
    let gateway = gateway_with(
        vec![chat_reply, stream_text("Run answer")],
        "gateway:\n  api_server:\n    max_concurrent_runs: 1\n",
    )
    .await;
    let base = gateway.base.clone();
    let chat = tokio::spawn(async move {
        auth(client().post(format!("{base}/v1/chat/completions")))
            .json(&json!({"messages":[{"role":"user","content":"Hi"}]}))
            .send()
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(30), received.notified())
        .await
        .expect("chat request reached the provider");
    let refused = create(&gateway.base, &json!({"input": "Another"})).await;
    assert_eq!(refused.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.headers()["retry-after"], "1");
    let body: Value = refused.json().await.unwrap();
    assert_eq!(body["error"]["message"], "Too many concurrent runs (max 1)");
    // A second streamed chat request is refused by the same cap before its turn starts.
    let streamed = auth(client().post(format!("{}/v1/chat/completions", gateway.base)))
        .json(&json!({"stream": true, "messages":[{"role":"user","content":"Hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(streamed.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);
    gate.notify_one();
    let response = chat.await.unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::OK);
    let _: Value = response.json().await.unwrap();
    let run_id = start(&gateway.base, &json!({"input": "Now"})).await;
    let record = settled(&gateway.base, &run_id).await;
    assert_eq!(record["status"], "completed");
    let requests = gateway.provider.await.unwrap();
    assert_eq!(requests.len(), 2);
}
