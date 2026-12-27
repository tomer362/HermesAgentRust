use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures_util::SinkExt;
use hermes_contracts::{TokenUsage, TurnEvent};
use hermes_rpc::RpcServer;
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use hermes_rpc::transport::{accept_websocket, serve_stdio};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream,
    ReadHalf, WriteHalf,
};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::CancellationToken;

struct Wire {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: u64,
}

impl Wire {
    async fn connect(server: RpcServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(512 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        tokio::spawn(async move {
            let _ = serve_stdio(server, server_read, server_write).await;
        });
        let (client_read, client_write) = tokio::io::split(client_io);
        let mut wire = Self {
            reader: BufReader::new(client_read),
            writer: client_write,
            next_id: 1,
        };
        let ready = wire.read_frame().await;
        assert_eq!(ready["params"]["type"], "gateway.ready");
        wire
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    async fn send(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id();
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.write_frame(&frame).await;
        id
    }

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params).await;
        loop {
            let frame = self.read_frame().await;
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return frame;
            }
        }
    }

    async fn write_frame(&mut self, frame: &Value) {
        self.writer
            .write_all(format!("{}\n", serde_json::to_string(frame).unwrap()).as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
    }

    async fn read_frame(&mut self) -> Value {
        loop {
            let mut line = String::new();
            let read =
                tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
                    .await
                    .expect("timed out waiting for frame")
                    .expect("read frame");
            assert!(read > 0, "server closed before a frame arrived");
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            return serde_json::from_str(line).expect("valid frame json");
        }
    }

    async fn capabilities(&mut self) -> Value {
        self.request(
            "client.capabilities",
            json!({
                "server_requests": true,
                "client": {"name": "test", "kind": "tui", "version": "test"}
            }),
        )
        .await
    }

    async fn create_session(&mut self, params: Value) -> String {
        let created = self.request("session.create", params).await;
        assert!(created.get("error").is_none(), "create failed: {created}");
        created["result"]["session_id"].as_str().unwrap().to_owned()
    }

    async fn wait_for_request(&mut self, method: &str) -> Value {
        loop {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some(method) {
                return frame;
            }
        }
    }

    async fn wait_for_event(&mut self, event_type: &str) -> Value {
        loop {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some("event")
                && frame["params"]["type"].as_str() == Some(event_type)
            {
                return frame;
            }
        }
    }
}

fn write_fixture(dir: &tempfile::TempDir, steps: &str) -> PathBuf {
    let path = dir.path().join("fixture.json");
    std::fs::write(&path, steps).expect("write fixture");
    path
}

#[tokio::test]
async fn stdio_real_clarify_turn_round_trips_with_open_requests_and_validation() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-1", "name": "clarify", "arguments": {"questions": [
                    {"question": "Pick a color", "choices": ["red", "blue"]}
                ]}}
            ]}},
            {"reply": {"type": "text", "chunks": ["Done"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let mut wire = Wire::connect(server).await;

    let caps = wire.capabilities().await;
    let advertised = caps["result"]["server_requests"].as_array().unwrap();
    for method in [
        "approval",
        "clarify",
        "secret",
        "sudo",
        "vault.unlock_prompt",
    ] {
        assert!(
            advertised.iter().any(|value| value == method),
            "missing {method} in {advertised:?}"
        );
    }
    assert_eq!(caps["result"]["canonical_clarify_batch"], true);

    let sid = wire.create_session(json!({})).await;
    let submitted = wire
        .request("prompt.submit", json!({"session_id": sid, "text": "ask"}))
        .await;
    assert_eq!(submitted["result"], json!({"status": "streaming"}));

    let request = wire.wait_for_request("clarify").await;
    let request_id = request["id"].as_str().unwrap().to_owned();
    assert!(request_id.starts_with("srq-"), "{request_id}");
    assert_eq!(request["params"]["session_id"], sid);
    let questions = request["params"]["questions"].as_array().unwrap();
    assert_eq!(questions[0]["qid"], "q0");
    assert_eq!(questions[0]["question"], "Pick a color");
    assert_eq!(questions[0]["choices"][0], "red (Recommended)");

    // Reconnect snapshot exposes the still-open request and waiting status.
    let resumed = wire
        .request("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(resumed["result"]["status"], "waiting");
    assert_eq!(resumed["result"]["open_requests"][0]["id"], request_id);
    assert_eq!(resumed["result"]["open_requests"][0]["method"], "clarify");

    // A malformed result is ignored, leaving the request open for a valid answer.
    wire.write_frame(&json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "result": {"answers": {"q0": 42}}
    }))
    .await;
    let still_open = wire
        .request("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(
        still_open["result"]["open_requests"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    wire.write_frame(&json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "result": {"answers": {"q0": "blue"}, "outcome": "submitted"}
    }))
    .await;
    let completion = wire.wait_for_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["status"], "complete");
    assert_eq!(completion["params"]["payload"]["text"], "Done");

    let resumed = wire
        .request("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(resumed["result"]["status"], "idle");
    assert_eq!(resumed["result"]["open_requests"], json!([]));
    let tool = resumed["result"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["role"] == "tool")
        .expect("clarify tool row");
    assert!(
        tool["content"].as_str().unwrap().contains("\"blue\""),
        "{tool}"
    );
}

#[tokio::test]
async fn stdio_real_write_approval_round_trips_and_persists_turn() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-w", "name": "write_file",
                 "arguments": {"path": "note.txt", "content": "hello"}}
            ]}},
            {"reply": {"type": "text", "chunks": ["Wrote"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let mut wire = Wire::connect(server).await;
    wire.capabilities().await;
    let sid = wire
        .create_session(json!({"cwd": workspace.path().to_string_lossy()}))
        .await;
    let submitted = wire
        .request("prompt.submit", json!({"session_id": sid, "text": "write"}))
        .await;
    assert_eq!(submitted["result"], json!({"status": "streaming"}));

    let request = wire.wait_for_request("approval").await;
    let request_id = request["id"].as_str().unwrap().to_owned();
    assert_eq!(request["params"]["tool_name"], "write_file");
    let choices = request["params"]["choices"].as_array().unwrap();
    assert!(choices.iter().any(|choice| choice == "once"), "{choices:?}");
    assert!(choices.iter().any(|choice| choice == "deny"), "{choices:?}");
    assert!(
        request["params"]["command"]
            .as_str()
            .unwrap()
            .contains("note.txt")
    );

    let pending = wire
        .request("approval.pending", json!({"session_id": sid}))
        .await;
    assert_eq!(pending["result"]["approvals"].as_array().unwrap().len(), 1);
    let received = wire
        .request(
            "approval.received",
            json!({"session_id": sid, "request_id": request_id}),
        )
        .await;
    assert_eq!(received["result"]["acknowledged"], true);

    wire.write_frame(&json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "result": {"choice": "once"}
    }))
    .await;
    let completion = wire.wait_for_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["status"], "complete");
    assert_eq!(completion["params"]["payload"]["text"], "Wrote");
    assert_eq!(
        std::fs::read_to_string(workspace.path().join("note.txt")).unwrap(),
        "hello"
    );
}

#[tokio::test]
async fn stdio_approval_denial_fails_closed_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-w", "name": "write_file",
                 "arguments": {"path": "denied.txt", "content": "nope"}}
            ]}},
            {"reply": {"type": "text", "chunks": ["After"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let mut wire = Wire::connect(server).await;
    wire.capabilities().await;
    let sid = wire
        .create_session(json!({"cwd": workspace.path().to_string_lossy()}))
        .await;
    wire.request("prompt.submit", json!({"session_id": sid, "text": "write"}))
        .await;
    let request = wire.wait_for_request("approval").await;
    let request_id = request["id"].as_str().unwrap().to_owned();
    // approval.respond proxy settles the open approval request.
    let responded = wire
        .request(
            "approval.respond",
            json!({"session_id": sid, "request_id": request_id, "choice": "deny"}),
        )
        .await;
    assert_eq!(responded["result"]["resolved"], 1);
    let _ = wire.wait_for_event("message.complete").await;
    assert!(!workspace.path().join("denied.txt").exists());
}

#[tokio::test]
async fn stdio_approval_timeout_emits_request_cancel_and_fails_closed() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        "approvals:\n  mode: manual\n  timeout: 1\n",
    )
    .unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-w", "name": "write_file",
                 "arguments": {"path": "timeout.txt", "content": "no"}}
            ]}},
            {"reply": {"type": "text", "chunks": ["After"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let mut wire = Wire::connect(server).await;
    wire.capabilities().await;
    let sid = wire
        .create_session(json!({"cwd": workspace.path().to_string_lossy()}))
        .await;
    wire.request("prompt.submit", json!({"session_id": sid, "text": "write"}))
        .await;
    let request = wire.wait_for_request("approval").await;
    let request_id = request["id"].as_str().unwrap().to_owned();
    let cancel = wire.wait_for_event("request.cancel").await;
    assert_eq!(cancel["params"]["payload"]["id"], request_id);
    assert_eq!(cancel["params"]["payload"]["method"], "approval");
    assert_eq!(cancel["params"]["payload"]["reason"], "timeout");
    assert!(!workspace.path().join("timeout.txt").exists());
    let _ = wire.wait_for_event("message.complete").await;
}

#[tokio::test]
async fn stdio_interrupt_cancels_pending_clarify() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-1", "name": "clarify", "arguments": {"questions": [
                    {"question": "Wait?"}
                ]}}
            ]}},
            {"reply": {"type": "text", "chunks": ["Never"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let mut wire = Wire::connect(server).await;
    wire.capabilities().await;
    let sid = wire.create_session(json!({})).await;
    wire.request("prompt.submit", json!({"session_id": sid, "text": "ask"}))
        .await;
    let request = wire.wait_for_request("clarify").await;
    let request_id = request["id"].as_str().unwrap().to_owned();
    wire.send("session.interrupt", json!({"session_id": sid}))
        .await;
    let cancel = wire.wait_for_event("request.cancel").await;
    assert_eq!(cancel["params"]["payload"]["id"], request_id);
    assert_eq!(cancel["params"]["payload"]["reason"], "interrupted");
    let completion = wire.wait_for_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["status"], "interrupted");
    let resumed = wire
        .request("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(resumed["result"]["open_requests"], json!([]));
}

#[tokio::test]
async fn stdio_disconnect_fails_pending_prompt_closed_and_cancels_in_replay() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-1", "name": "clarify", "arguments": {"questions": [
                    {"question": "Anyone there?"}
                ]}}
            ]}},
            {"reply": {"type": "text", "chunks": ["Finished"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let mut wire = Wire::connect(server.clone()).await;
    wire.capabilities().await;
    let sid = wire.create_session(json!({})).await;
    wire.request("prompt.submit", json!({"session_id": sid, "text": "ask"}))
        .await;
    let request = wire.wait_for_request("clarify").await;
    let request_id = request["id"].as_str().unwrap().to_owned();
    drop(wire);

    tokio::time::sleep(Duration::from_millis(150)).await;
    let mut reconnected = Wire::connect(server).await;
    reconnected.capabilities().await;
    let mut found_cancel = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let replay = reconnected
            .request(
                "session.events.since",
                json!({"session_id": sid, "last_seen": 0}),
            )
            .await;
        assert_eq!(replay["result"]["open_requests"], json!([]));
        for event in replay["result"]["events"].as_array().unwrap() {
            if event["type"] == "request.cancel"
                && event["payload"]["id"] == request_id
                && event["payload"]["reason"] == "shutdown"
            {
                found_cancel = true;
            }
        }
        if found_cancel || tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(found_cancel, "disconnect must emit request.cancel shutdown");
}

struct ValueRunner;

#[async_trait]
impl TurnRunner for ValueRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "value-model".to_owned(),
            provider: "fake".to_owned(),
        }
    }

    async fn run(
        &self,
        request: TurnRunRequest,
        events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        let prompts = request.prompts.expect("prompt bridge");
        let timeout = Duration::from_secs(5);
        let sudo = prompts
            .prompt_value("sudo", json!({"command": "sudo true"}), timeout)
            .await;
        let secret = prompts
            .prompt_value(
                "secret",
                json!({"env_var": "API_KEY", "prompt": "Paste API key"}),
                timeout,
            )
            .await;
        let vault = prompts
            .prompt_value(
                "vault.unlock_prompt",
                json!({"backend": "op", "display_name": "Work"}),
                timeout,
            )
            .await;
        let code = prompts
            .prompt_value("vault.code", json!({"site": "example"}), timeout)
            .await;
        let declined = prompts
            .prompt_value(
                "vault.save_login",
                json!({"origin": "https://example", "site": "example"}),
                timeout,
            )
            .await;
        let response = format!("{sudo:?}|{secret:?}|{vault:?}|{code:?}|{declined:?}");
        let _ = events
            .send(TurnEvent::Text {
                delta: response.clone(),
            })
            .await;
        Ok(TurnOutcome {
            response,
            usage: TokenUsage::default(),
            model: "value-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

#[tokio::test]
async fn stdio_value_prompts_route_answers_and_error_frames() {
    let dir = tempfile::tempdir().unwrap();
    let server = RpcServer::new(dir.path().to_path_buf(), Arc::new(ValueRunner));
    let mut wire = Wire::connect(server).await;
    wire.capabilities().await;
    let sid = wire.create_session(json!({})).await;
    wire.request("prompt.submit", json!({"session_id": sid, "text": "go"}))
        .await;
    let mut seen = Vec::new();
    let completion = loop {
        let frame = wire.read_frame().await;
        let Some(method) = frame.get("method").and_then(Value::as_str) else {
            continue;
        };
        if method == "event" {
            if frame["params"]["type"] == "message.complete" {
                break frame;
            }
            continue;
        }
        let params = &frame["params"];
        assert_eq!(params["session_id"], sid);
        let id = frame["id"].clone();
        seen.push(method.to_owned());
        match method {
            "sudo" => {
                assert_eq!(params["command"], "sudo true");
                wire.write_frame(&json!({
                    "jsonrpc": "2.0", "id": id, "result": {"value": "hunter2"}
                }))
                .await;
            }
            "secret" => {
                assert_eq!(params["env_var"], "API_KEY");
                wire.write_frame(&json!({
                    "jsonrpc": "2.0", "id": id, "result": {"value": "sk-secret"}
                }))
                .await;
            }
            "vault.unlock_prompt" => {
                assert_eq!(params["display_name"], "Work");
                wire.write_frame(&json!({
                    "jsonrpc": "2.0", "id": id, "result": {"value": "master-pw"}
                }))
                .await;
            }
            "vault.code" => {
                wire.write_frame(&json!({
                    "jsonrpc": "2.0", "id": id, "result": {"value": "123456"}
                }))
                .await;
            }
            "vault.save_login" => {
                wire.write_frame(&json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": "unsupported"}
                }))
                .await;
            }
            other => panic!("unexpected server request {other}"),
        }
    };
    assert_eq!(
        seen,
        [
            "sudo",
            "secret",
            "vault.unlock_prompt",
            "vault.code",
            "vault.save_login"
        ]
    );
    assert_eq!(
        completion["params"]["payload"]["text"],
        "Some(\"hunter2\")|Some(\"sk-secret\")|Some(\"master-pw\")|Some(\"123456\")|None"
    );
}

async fn ws_send<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>, frame: &Value) {
    let text = serde_json::to_string(frame).unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        ws.send(WsMessage::Text(text.into())),
    )
    .await
    .expect("send timeout")
    .expect("send frame");
}

async fn ws_recv<S: AsyncRead + AsyncWrite + Unpin>(ws: &mut WebSocketStream<S>) -> Value {
    loop {
        let message =
            tokio::time::timeout(Duration::from_secs(10), futures_util::StreamExt::next(ws))
                .await
                .expect("timed out waiting for ws frame")
                .expect("ws closed")
                .expect("ws frame error");
        match message {
            WsMessage::Text(text) => {
                return serde_json::from_str(text.as_str()).expect("valid json frame");
            }
            WsMessage::Binary(bytes) => {
                return serde_json::from_slice(&bytes).expect("valid json frame");
            }
            WsMessage::Close(_) => panic!("ws closed before a frame arrived"),
            WsMessage::Ping(_) | WsMessage::Pong(_) | WsMessage::Frame(_) => {}
        }
    }
}

#[tokio::test]
async fn websocket_real_clarify_round_trip_uses_clarify_lock() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-1", "name": "clarify", "arguments": {"questions": [
                    {"question": "Pick", "choices": ["a", "b"]}
                ]}}
            ]}},
            {"reply": {"type": "text", "chunks": ["Locked"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        accept_websocket(server, stream).await.unwrap();
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
        .await
        .unwrap();
    let ready = ws_recv(&mut ws).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");

    ws_send(
        &mut ws,
        &json!({"jsonrpc": "2.0", "id": 1, "method": "client.capabilities",
                "params": {"server_requests": true}}),
    )
    .await;
    let caps = ws_recv(&mut ws).await;
    assert!(
        caps["result"]["server_requests"]
            .as_array()
            .unwrap()
            .iter()
            .any(|value| value == "clarify")
    );
    ws_send(
        &mut ws,
        &json!({"jsonrpc": "2.0", "id": 2, "method": "session.create", "params": {}}),
    )
    .await;
    let created = ws_recv(&mut ws).await;
    let sid = created["result"]["session_id"].as_str().unwrap().to_owned();
    ws_send(
        &mut ws,
        &json!({"jsonrpc": "2.0", "id": 3, "method": "prompt.submit",
                "params": {"session_id": sid, "text": "ask"}}),
    )
    .await;
    let request_id = loop {
        let frame = ws_recv(&mut ws).await;
        if frame.get("method").and_then(Value::as_str) == Some("clarify") {
            break frame["id"].as_str().map(str::to_owned);
        }
    }
    .expect("clarify request id");
    ws_send(
        &mut ws,
        &json!({"jsonrpc": "2.0", "id": 4, "method": "clarify.lock",
                "params": {"request_id": request_id, "question_id": "q0", "answer": "b"}}),
    )
    .await;
    let mut completion = None;
    let mut lock_response = None;
    while completion.is_none() || lock_response.is_none() {
        let frame = ws_recv(&mut ws).await;
        if frame.get("id") == Some(&json!(4)) {
            lock_response = Some(frame.clone());
        }
        if frame.get("method").and_then(Value::as_str) == Some("event")
            && frame["params"]["type"] == "message.complete"
        {
            completion = Some(frame);
        }
    }
    let lock_response = lock_response.unwrap();
    assert_eq!(
        lock_response["result"],
        json!({"status": "ok", "remaining": []})
    );
    assert_eq!(completion.unwrap()["params"]["payload"]["text"], "Locked");
    let _ = ws.close(None).await;
    let _ = task.await;
}

#[tokio::test]
async fn rpc_turns_call_configured_mcp_tools() {
    let Some(python) = ["python3", "python"].into_iter().find_map(|name| {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    }) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tools/tests/fake_mcp_server.py");
    let trace = dir.path().join("trace.jsonl");
    std::fs::write(
        dir.path().join("config.yaml"),
        format!(
            "mcp_servers:\n  fake:\n    command: {}\n    args: [{}]\n    env:\n      FAKE_MCP_TRACE: {}\n",
            json!(python),
            json!(script),
            json!(trace)
        ),
    )
    .unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-1", "name": "mcp__fake__echo", "arguments": {"text": "over mcp"}}
            ]}},
            {"reply": {"type": "text", "chunks": ["Done"]}}
        ]"#,
    );
    let mut wire = Wire::connect(RpcServer::with_fixture(dir.path().to_path_buf(), fixture)).await;
    wire.capabilities().await;
    let sid = wire.create_session(json!({})).await;
    wire.request("prompt.submit", json!({"session_id": sid, "text": "go"}))
        .await;
    let completion = wire.wait_for_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["text"], "Done");
    let calls = std::fs::read_to_string(&trace)
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| message["method"] == "tools/call")
        .count();
    assert_eq!(calls, 1);
}

fn python_path() -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    ["python3", "python"].into_iter().find_map(|name| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

fn interactive_mcp_config(trace: &Path, extra_env: &str) -> String {
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../tools/tests/fake_mcp_server.py");
    format!(
        "mcp_servers:\n  fake:\n    command: {}\n    args: [{}]\n    env:\n      FAKE_MCP_MODE: interactive\n      FAKE_MCP_TRACE: {}\n{extra_env}",
        json!(python_path().unwrap()),
        json!(script),
        json!(trace),
    )
}

async fn loopback_model_server(reply: Value) -> (std::net::SocketAddr, oneshot::Receiver<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "request ended early");
            bytes.extend_from_slice(&chunk[..read]);
            if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
        };
        let headers = String::from_utf8_lossy(&bytes[..header_end]).to_ascii_lowercase();
        let length: usize = headers
            .lines()
            .find_map(|line| line.strip_prefix("content-length: "))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        while bytes.len() < header_end + length {
            let read = stream.read(&mut chunk).await.unwrap();
            assert!(read > 0, "request ended early");
            bytes.extend_from_slice(&chunk[..read]);
        }
        let body: Value = serde_json::from_slice(&bytes[header_end..]).unwrap();
        let _ = tx.send(body);
        let reply = reply.to_string();
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
            reply.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
    });
    (address, rx)
}

fn trace_entries(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

#[tokio::test]
async fn rpc_mcp_elicitation_routes_through_clarify_server_request() {
    let Some(_python) = python_path() else { return };
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("trace.jsonl");
    std::fs::write(
        dir.path().join("config.yaml"),
        interactive_mcp_config(&trace, ""),
    )
    .unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-e", "name": "mcp__fake__elicit", "arguments": {}}
            ]}},
            {"reply": {"type": "text", "chunks": ["Done"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let mut wire = Wire::connect(server).await;
    wire.capabilities().await;
    let sid = wire.create_session(json!({})).await;
    wire.request("prompt.submit", json!({"session_id": sid, "text": "go"}))
        .await;
    let request = wire.wait_for_request("clarify").await;
    let request_id = request["id"].as_str().unwrap().to_owned();
    assert_eq!(request["params"]["session_id"], sid);
    let question = &request["params"]["questions"][0];
    let text = question["question"].as_str().unwrap();
    assert!(text.contains("Approve access"), "{text}");
    assert!(!text.contains("secret-value"), "{text}");
    assert_eq!(question["choices"], json!(["Yes", "No"]));
    wire.write_frame(&json!({
        "jsonrpc": "2.0",
        "id": request_id,
        "result": {"answers": {"q0": "Yes"}, "outcome": "submitted"}
    }))
    .await;
    let completion = wire.wait_for_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["status"], "complete");
    assert_eq!(completion["params"]["payload"]["text"], "Done");
    let entries = trace_entries(&trace);
    assert!(
        entries.iter().any(|entry| {
            entry["id"] == json!(9001)
                && entry["result"]["action"] == json!("accept")
                && entry["result"]["content"]["approved"] == json!(true)
        }),
        "{entries:?}"
    );
}

#[tokio::test]
async fn rpc_mcp_elicitation_falls_back_to_host_registry_without_a_prompt_peer() {
    let Some(_python) = python_path() else { return };
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("trace.jsonl");
    std::fs::write(
        dir.path().join("config.yaml"),
        interactive_mcp_config(&trace, ""),
    )
    .unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-e", "name": "mcp__fake__elicit", "arguments": {}}
            ]}},
            {"reply": {"type": "text", "chunks": ["Done"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let host = server.mcp_host();
    let mut wire = Wire::connect(server).await;
    let sid = wire.create_session(json!({})).await;
    wire.request("prompt.submit", json!({"session_id": sid, "text": "go"}))
        .await;
    assert!(
        host.wait_for_pending(1, Duration::from_secs(5)).await,
        "MCP elicitation never reached the host registry"
    );
    let pending = wire
        .request("mcp.interactive.pending", json!({"server": "fake"}))
        .await;
    let entry = &pending["result"]["requests"][0];
    assert_eq!(entry["method"], json!("elicitation/create"));
    assert_eq!(entry["params"]["mode"], json!("form"));
    assert!(
        !entry["params"]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("secret-value"),
        "{entry}"
    );
    let id = entry["id"].as_str().unwrap().to_owned();
    let responded = wire
        .request(
            "mcp.interactive.respond",
            json!({"id": id, "result": {"action": "accept", "content": {"approved": true}}}),
        )
        .await;
    assert_eq!(responded["result"]["ok"], json!(true));
    let completion = wire.wait_for_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["text"], "Done");
    let entries = trace_entries(&trace);
    assert!(
        entries.iter().any(|entry| {
            entry["id"] == json!(9001)
                && entry["result"]["action"] == json!("accept")
                && entry["result"]["content"]["approved"] == json!(true)
        }),
        "{entries:?}"
    );
}

#[tokio::test]
async fn rpc_mcp_sampling_falls_back_to_host_registry_without_a_model_route() {
    let Some(_python) = python_path() else { return };
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("trace.jsonl");
    std::fs::write(
        dir.path().join("config.yaml"),
        interactive_mcp_config(&trace, ""),
    )
    .unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-s", "name": "mcp__fake__sample", "arguments": {}}
            ]}},
            {"reply": {"type": "text", "chunks": ["Done"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let host = server.mcp_host();
    let mut wire = Wire::connect(server).await;
    let sid = wire.create_session(json!({})).await;
    wire.request("prompt.submit", json!({"session_id": sid, "text": "go"}))
        .await;
    assert!(
        host.wait_for_pending(1, Duration::from_secs(5)).await,
        "MCP sampling never reached the host registry"
    );
    let pending = wire
        .request("mcp.interactive.pending", json!({"server": "fake"}))
        .await;
    let entry = &pending["result"]["requests"][0];
    assert_eq!(entry["method"], json!("sampling/createMessage"));
    assert_eq!(entry["params"]["systemPrompt"], json!("be nice"));
    let id = entry["id"].as_str().unwrap().to_owned();
    let responded = wire
        .request(
            "mcp.interactive.respond",
            json!({
                "id": id,
                "result": {
                    "role": "assistant",
                    "content": {"type": "text", "text": "host sampled"},
                    "model": "host-model",
                    "stopReason": "endTurn"
                }
            }),
        )
        .await;
    assert_eq!(responded["result"]["ok"], json!(true));
    let completion = wire.wait_for_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["text"], "Done");
    let entries = trace_entries(&trace);
    assert!(
        entries.iter().any(|entry| {
            entry["id"] == json!(9000)
                && entry["result"]["content"]["text"] == json!("host sampled")
                && entry["result"]["model"] == json!("host-model")
        }),
        "{entries:?}"
    );
}

#[tokio::test]
async fn rpc_mcp_sampling_uses_auxiliary_model_with_tools_and_records_usage() {
    let Some(_python) = python_path() else { return };
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("trace.jsonl");
    let reply = json!({
        "choices": [{
            "finish_reason": "tool_calls",
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": "call-weather",
                    "type": "function",
                    "function": {
                        "name": "get_weather",
                        "arguments": "{\"city\":\"Paris\"}"
                    }
                }]
            }
        }],
        "usage": {"prompt_tokens": 7, "completion_tokens": 3}
    });
    let (address, model_request) = loopback_model_server(reply).await;
    let config = format!(
        "model:\n  provider: custom\n  base_url: http://{address}/v1\n  default: main-model\n{}",
        interactive_mcp_config(&trace, "      FAKE_MCP_SAMPLE_TOOLS: \"1\"\n")
    );
    std::fs::write(dir.path().join("config.yaml"), config).unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-s", "name": "mcp__fake__sample", "arguments": {}}
            ]}},
            {"reply": {"type": "text", "chunks": ["Done"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let mut wire = Wire::connect(server).await;
    let sid = wire.create_session(json!({})).await;
    wire.request("prompt.submit", json!({"session_id": sid, "text": "go"}))
        .await;
    let completion = wire.wait_for_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["text"], "Done");
    let body = tokio::time::timeout(Duration::from_secs(5), model_request)
        .await
        .expect("timed out waiting for sampling model request")
        .unwrap();
    assert_eq!(body["model"], json!("fake-model"), "{body}");
    assert_eq!(body["max_tokens"], json!(50), "{body}");
    assert!(body["messages"].to_string().contains("be nice"), "{body}");
    assert!(
        body["messages"].to_string().contains("hello <b>world</b>"),
        "{body}"
    );
    assert_eq!(
        body["tools"][0]["function"]["name"],
        json!("get_weather"),
        "{body}"
    );
    let entries = trace_entries(&trace);
    assert!(
        entries.iter().any(|entry| {
            entry["id"] == json!(9000)
                && entry["result"]["content"][0]["type"] == json!("tool_use")
                && entry["result"]["content"][0]["name"] == json!("get_weather")
                && entry["result"]["content"][0]["input"]["city"] == json!("Paris")
        }),
        "{entries:?}"
    );
    let session_id = hermes_contracts::SessionId::try_from(sid.clone()).unwrap();
    let session = hermes_sqlite::SqliteSession::open(dir.path().to_path_buf(), session_id, true)
        .await
        .unwrap();
    let rows = session.model_usage().await.unwrap();
    assert!(
        rows.iter()
            .any(|row| row.task == "mcp" && row.model == "fake-model"),
        "missing auxiliary mcp usage row: {rows:?}"
    );
}

#[tokio::test]
async fn rpc_mcp_progress_emits_bounded_session_events() {
    let Some(_python) = python_path() else { return };
    let dir = tempfile::tempdir().unwrap();
    let trace = dir.path().join("trace.jsonl");
    std::fs::write(
        dir.path().join("config.yaml"),
        interactive_mcp_config(&trace, ""),
    )
    .unwrap();
    let fixture = write_fixture(
        &dir,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-p", "name": "mcp__fake__progress", "arguments": {}}
            ]}},
            {"reply": {"type": "text", "chunks": ["Done"]}}
        ]"#,
    );
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let mut wire = Wire::connect(server).await;
    wire.capabilities().await;
    let sid = wire.create_session(json!({})).await;
    wire.request("prompt.submit", json!({"session_id": sid, "text": "go"}))
        .await;
    let progress = wire.wait_for_event("mcp.progress").await;
    assert_eq!(progress["params"]["session_id"], json!(sid));
    let payload = &progress["params"]["payload"];
    assert_eq!(payload["progress"], json!(1.0));
    assert_eq!(payload["total"], json!(2.0));
    assert_eq!(payload["message"], json!("stage one [REDACTED]"));
    assert!(!payload.to_string().contains("secret-value"));
    let completion = wire.wait_for_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["text"], "Done");
}
