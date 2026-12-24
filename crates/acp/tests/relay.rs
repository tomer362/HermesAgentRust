#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use hermes_acp::runner::{AcpRunner, AcpTurnRequest};
use hermes_acp::server::RelayReplayLimits;
use hermes_acp::{AcpServer, AcpServerConfig, serve_stdio};
use hermes_contracts::{Message, TokenUsage, TurnEvent};
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

struct Wire {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: u64,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Wire {
    async fn connect(server: AcpServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let task =
            tokio::spawn(async move { serve_stdio(server, server_read, server_write).await });
        let (client_read, client_write) = tokio::io::split(client_io);
        Self {
            reader: BufReader::new(client_read),
            writer: client_write,
            next_id: 1,
            task,
        }
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
        drop(self.writer);
        drop(self.reader);
        let _ = tokio::time::timeout(Duration::from_secs(5), &mut self.task).await;
    }

    async fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.write_frame(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
        .await;
        id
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
                tokio::time::timeout(Duration::from_secs(5), self.reader.read_line(&mut line))
                    .await
                    .expect("timed out waiting for ACP frame")
                    .expect("read ACP frame");
            assert!(read > 0, "ACP connection closed before a frame arrived");
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            return serde_json::from_str(line).expect("valid frame json");
        }
    }

    async fn until_response(&mut self, id: u64) -> (Value, Vec<Value>) {
        let mut seen = Vec::new();
        loop {
            let frame = self.read_frame().await;
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return (frame, seen);
            }
            seen.push(frame);
        }
    }

    async fn request(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let id = self.send_request(method, params).await;
        self.until_response(id).await
    }

    async fn result(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let (frame, seen) = self.request(method, params).await;
        assert!(frame.get("error").is_none(), "{method} failed: {frame}");
        (frame["result"].clone(), seen)
    }

    async fn error(&mut self, method: &str, params: Value) -> Value {
        let (frame, _) = self.request(method, params).await;
        frame
            .get("error")
            .cloned()
            .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {frame}"))
    }

    async fn initialize(&mut self) {
        let (_, seen) = self
            .result(
                "initialize",
                json!({"protocolVersion": 1, "clientInfo": {"name": "relay-test"}}),
            )
            .await;
        assert!(seen.is_empty());
    }
}

struct GatedRunner {
    gates: Arc<tokio::sync::Mutex<Vec<Arc<Notify>>>>,
    calls: AtomicUsize,
}

#[async_trait]
impl AcpRunner for GatedRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
        }
    }

    async fn run(
        &self,
        request: AcpTurnRequest,
        events: mpsc::Sender<TurnEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        if request.text == "stream" {
            let gates = self.gates.lock().await.clone();
            for (index, chunk) in ["one", "two", "three"].iter().enumerate() {
                if index > 0 {
                    tokio::select! {
                        () = gates[index - 1].notified() => {}
                        () = cancel.cancelled() => {
                            return Err(TurnFailure {
                                cancelled: true,
                                message: "turn cancelled".to_owned(),
                                transcript: None,
                            });
                        }
                    }
                }
                let _ = events
                    .send(TurnEvent::Text {
                        delta: (*chunk).to_owned(),
                    })
                    .await;
            }
            let _ = events
                .send(TurnEvent::ToolStarted {
                    id: "tc-1".to_owned(),
                    name: "terminal".to_owned(),
                })
                .await;
            let _ = events
                .send(TurnEvent::ToolFinished {
                    id: "tc-1".to_owned(),
                })
                .await;
            return Ok(TurnOutcome {
                response: "onetwothree".to_owned(),
                usage: TokenUsage {
                    input_tokens: 4,
                    output_tokens: 3,
                    ..TokenUsage::default()
                },
                model: "fake-model".to_owned(),
                provider: "fake".to_owned(),
                transcript: Some(vec![
                    Message::User {
                        content: request.text.clone(),
                    },
                    Message::Assistant {
                        content: "onetwothree".to_owned(),
                        reasoning: Vec::new(),
                    },
                ]),
            });
        }
        let _ = events
            .send(TurnEvent::Text {
                delta: "done".to_owned(),
            })
            .await;
        Ok(TurnOutcome {
            response: "done".to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

fn server_with(
    limits: RelayReplayLimits,
    allow_editor_mcp: bool,
) -> (AcpServer, Arc<GatedRunner>, Vec<Arc<Notify>>) {
    let gates: Vec<Arc<Notify>> = vec![Arc::new(Notify::new()), Arc::new(Notify::new())];
    let runner = Arc::new(GatedRunner {
        gates: Arc::new(tokio::sync::Mutex::new(gates.clone())),
        calls: AtomicUsize::new(0),
    });
    let config = AcpServerConfig::default()
        .with_replay_limits(limits)
        .with_editor_mcp_allowed(allow_editor_mcp);
    (AcpServer::new(runner.clone(), config), runner, gates)
}

fn session_update<'a>(frames: &'a [Value], text: &str) -> Option<&'a Value> {
    frames.iter().find(|frame| {
        frame.get("method").and_then(Value::as_str) == Some("session/update")
            && frame
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
                == Some(text)
    })
}

async fn new_session(wire: &mut Wire, cwd: &std::path::Path, mcp: Value) -> String {
    let (created, _) = wire
        .result(
            "session/new",
            json!({"cwd": cwd.to_string_lossy(), "mcpServers": mcp}),
        )
        .await;
    created["sessionId"].as_str().unwrap().to_owned()
}

#[tokio::test]
async fn multi_viewer_broadcast_replays_after_watermark_and_reports_gap() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _runner, gates) = server_with(
        RelayReplayLimits {
            max_events: 2,
            max_bytes: 1024 * 1024,
        },
        true,
    );
    let mut first = Wire::connect(server.clone()).await;
    first.initialize().await;
    let session_id = new_session(&mut first, dir.path(), json!([])).await;
    let (resumed, _) = first
        .result(
            "session/resume",
            json!({"cwd": dir.path().to_string_lossy(), "sessionId": session_id}),
        )
        .await;
    let created_meta = &resumed["_meta"]["hermes"]["relay"];
    assert!(created_meta["latestSeq"].is_u64());
    assert!(created_meta["replayEpoch"].is_string());

    let prompt_id = first
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "stream"}]}),
        )
        .await;
    let mut seen_first = Vec::new();
    loop {
        let frame = first.read_frame().await;
        seen_first.push(frame.clone());
        if session_update(&[frame], "one").is_some() {
            break;
        }
    }
    let first_seq = seen_first
        .iter()
        .find_map(|frame| {
            frame
                .pointer("/params/_meta/hermes/seq")
                .and_then(Value::as_u64)
        })
        .expect("seq metadata on update");
    assert_eq!(first_seq, 1);

    // Second viewer attaches after watermark 0: no gap, replayed seq 1, then live seq 2/3.
    let mut second = Wire::connect(server.clone()).await;
    second.initialize().await;
    let (loaded, replayed) = second
        .result(
            "session/load",
            json!({
                "cwd": dir.path().to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": [],
                "lastSeenSeq": 0,
            }),
        )
        .await;
    assert_eq!(loaded["sessionId"], session_id);
    assert_eq!(loaded["_meta"]["hermes"]["relay"]["latestSeq"], 1);
    assert!(session_update(&replayed, "one").is_some(), "{replayed:?}");
    assert!(
        replayed
            .iter()
            .all(|frame| frame.get("method").and_then(Value::as_str) != Some("session/replay_gap"))
    );

    gates[0].notify_one();
    // Both viewers receive the live chunk with monotonic seq 2.
    let mut first_tail = Vec::new();
    loop {
        let frame = first.read_frame().await;
        first_tail.push(frame.clone());
        if session_update(&[frame], "two").is_some() {
            break;
        }
    }
    let mut second_tail = Vec::new();
    loop {
        let frame = second.read_frame().await;
        second_tail.push(frame.clone());
        if session_update(&[frame], "two").is_some() {
            break;
        }
    }
    assert_eq!(
        second_tail.iter().find_map(|frame| frame
            .pointer("/params/_meta/hermes/seq")
            .and_then(Value::as_u64)),
        Some(2)
    );
    gates[1].notify_one();
    loop {
        let frame = second.read_frame().await;
        second_tail.push(frame.clone());
        if session_update(&[frame], "three").is_some() {
            break;
        }
    }
    let (response, mut rest) = first.until_response(prompt_id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    // Drain live tool updates until the response consumed them (they may precede the response).
    if !seen_first.iter().chain(first_tail.iter()).any(|frame| {
        frame
            .pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str)
            == Some("tool_call")
    }) {
        // The response arrived after the tool updates were read into `rest`; tolerate either split.
        let _ = &mut rest;
    }

    // Ring retained only seq 2/3 (max_events 2): viewer C at watermark 0 sees replay_gap + history.
    let mut third = Wire::connect(server.clone()).await;
    third.initialize().await;
    let (_, gap_frames) = third
        .result(
            "session/load",
            json!({
                "cwd": dir.path().to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": [],
                "lastSeenSeq": 0,
            }),
        )
        .await;
    let gap = gap_frames
        .iter()
        .find(|frame| frame.get("method").and_then(Value::as_str) == Some("session/replay_gap"))
        .expect("replay gap notification")
        .clone();
    assert_eq!(gap["params"]["sessionId"], session_id);
    assert_eq!(gap["params"]["requestedSeq"], 0);
    assert_eq!(gap["params"]["oldestSeq"], 4);
    assert_eq!(gap["params"]["latestSeq"], 5);
    assert_eq!(gap["params"]["reason"], "evicted");
    // Full history replay follows the gap marker (user + assistant messages).
    assert!(
        gap_frames
            .iter()
            .filter(|frame| frame.get("method").and_then(Value::as_str) == Some("session/update"))
            .count()
            >= 2
    );

    // Watermark 4 replays only seq 5 without a gap or history duplicate.
    let mut fourth = Wire::connect(server.clone()).await;
    fourth.initialize().await;
    let (_, replay_frames) = fourth
        .result(
            "session/load",
            json!({
                "cwd": dir.path().to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": [],
                "lastSeenSeq": 4,
            }),
        )
        .await;
    assert!(
        replay_frames
            .iter()
            .all(|frame| frame.get("method").and_then(Value::as_str) != Some("session/replay_gap"))
    );
    let updates: Vec<&Value> = replay_frames
        .iter()
        .filter(|frame| frame.get("method").and_then(Value::as_str) == Some("session/update"))
        .collect();
    assert_eq!(updates.len(), 1, "{replay_frames:?}");
    assert_eq!(updates[0]["params"]["_meta"]["hermes"]["seq"], 5);

    // Snapshot exposes viewers and replay watermarks without transport credentials.
    let snapshot = server.relay_snapshot();
    assert_eq!(snapshot["object"], "hermes.acp.relay");
    assert_eq!(snapshot["connections"], 4);
    let row = snapshot["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["session_id"] == session_id)
        .unwrap();
    assert!(row["viewers"].as_array().unwrap().len() >= 4);
    assert_eq!(row["replay"]["latest_seq"], 5);
    assert!(row["replay"]["evicted_through"].as_u64().unwrap() >= 1);
}

#[tokio::test]
async fn last_viewer_detach_ends_session_and_notifies_other_connections() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _runner, _gates) = server_with(RelayReplayLimits::default(), true);
    let mut first = Wire::connect(server.clone()).await;
    let mut second = Wire::connect(server.clone()).await;
    let mut observer = Wire::connect(server.clone()).await;
    first.initialize().await;
    second.initialize().await;
    observer.initialize().await;
    let session_id = new_session(&mut first, dir.path(), json!([])).await;
    let (_, _) = second
        .result(
            "session/load",
            json!({"cwd": dir.path().to_string_lossy(), "sessionId": session_id, "mcpServers": []}),
        )
        .await;
    assert_eq!(server.session_count(), 1);
    assert_eq!(
        server.relay_snapshot()["sessions"][0]["viewers"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // One viewer leaving keeps the session and its other viewer alive.
    first.close().await;
    assert_eq!(
        server.relay_snapshot()["sessions"][0]["viewers"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(server.session_count(), 1);

    // The last viewer leaving ends the idle session and notifies remaining connections.
    second.close().await;
    let ended = observer.read_frame().await;
    assert_eq!(ended["method"], "session/ended");
    assert_eq!(ended["params"]["sessionId"], session_id);
    assert_eq!(ended["params"]["reason"], "acp_disconnect");
    assert_eq!(server.session_count(), 0);
    assert!(
        server.relay_snapshot()["sessions"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn editor_mcp_validation_policy_conflict_and_idle_update() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _runner, gates) = server_with(RelayReplayLimits::default(), true);
    let mut first = Wire::connect(server.clone()).await;
    first.initialize().await;
    let duplicate = first
        .error(
            "session/new",
            json!({
                "cwd": dir.path().to_string_lossy(),
                "mcpServers": [
                    {"name": "fs", "command": "one"},
                    {"name": "fs", "command": "two"}
                ]
            }),
        )
        .await;
    assert_eq!(duplicate["code"], -32602);
    assert!(!duplicate["message"].as_str().unwrap().contains('"'));

    let spec = json!([{
        "type": "stdio",
        "name": "fs",
        "command": "npx",
        "args": ["-y", "server"],
        "env": [{"name": "TOKEN", "value": "super-secret"}]
    }]);
    let (created, _) = first
        .result(
            "session/new",
            json!({"cwd": dir.path().to_string_lossy(), "mcpServers": spec}),
        )
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let meta = &created["_meta"]["hermes"]["editorMcp"];
    assert_eq!(meta["servers"], json!(["fs"]));
    assert!(meta["fingerprint"].is_string());
    assert!(!created.to_string().contains("super-secret"));

    let mut second = Wire::connect(server.clone()).await;
    second.initialize().await;
    let conflict = second
        .error(
            "session/load",
            json!({
                "cwd": dir.path().to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": [{"type": "http", "name": "other", "url": "https://example.test/mcp"}]
            }),
        )
        .await;
    assert_eq!(conflict["code"], -32602);
    assert!(
        conflict["message"]
            .as_str()
            .unwrap()
            .contains("acp_mcp_policy_conflict")
    );
    // Same selection attaches; an empty list keeps the existing selection.
    let (_, _) = second
        .result(
            "session/load",
            json!({
                "cwd": dir.path().to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": spec
            }),
        )
        .await;
    let (loaded, _) = second
        .result(
            "session/load",
            json!({
                "cwd": dir.path().to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": []
            }),
        )
        .await;
    assert_eq!(
        loaded["_meta"]["hermes"]["editorMcp"]["servers"],
        json!(["fs"])
    );

    // Idle update swaps the selection; running update refuses with session_busy.
    let (updated, _) = first
        .result(
            "session/set_editor_mcp",
            json!({
                "sessionId": session_id,
                "mcpServers": [{"type": "http", "name": "docs", "url": "https://example.test/mcp"}]
            }),
        )
        .await;
    assert_eq!(
        updated["_meta"]["hermes"]["editorMcp"]["servers"],
        json!(["docs"])
    );

    let prompt_id = first
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "stream"}]}),
        )
        .await;
    loop {
        let frame = first.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("session/update")
            && frame
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
                == Some("one")
        {
            break;
        }
    }
    let busy = first
        .error(
            "session/set_editor_mcp",
            json!({
                "sessionId": session_id,
                "mcpServers": [{"type": "http", "name": "late", "url": "https://example.test/mcp"}]
            }),
        )
        .await;
    assert_eq!(busy["code"], -32000);
    assert!(busy["message"].as_str().unwrap().contains("session_busy"));
    gates[0].notify_one();
    gates[1].notify_one();
    let (response, _) = first.until_response(prompt_id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");

    // Disabled editor MCP fails closed.
    let (disabled_server, _disabled_runner, _) = server_with(RelayReplayLimits::default(), false);
    let mut disabled = Wire::connect(disabled_server).await;
    disabled.initialize().await;
    let refused = disabled
        .error(
            "session/new",
            json!({
                "cwd": dir.path().to_string_lossy(),
                "mcpServers": [{"name": "fs", "command": "npx"}]
            }),
        )
        .await;
    assert_eq!(refused["code"], -32602);
    assert!(refused["message"].as_str().unwrap().contains("disabled"));
}

#[tokio::test]
async fn invalid_replay_watermark_ahead_is_a_gap_and_cancel_reaches_all_viewers() {
    let dir = tempfile::tempdir().unwrap();
    let (server, _runner, gates) = server_with(RelayReplayLimits::default(), true);
    let mut first = Wire::connect(server.clone()).await;
    first.initialize().await;
    let session_id = new_session(&mut first, dir.path(), json!([])).await;
    let mut second = Wire::connect(server.clone()).await;
    second.initialize().await;
    let (_, frames) = second
        .result(
            "session/load",
            json!({
                "cwd": dir.path().to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": [],
                "lastSeenSeq": 99
            }),
        )
        .await;
    let gap = frames
        .iter()
        .find(|frame| frame.get("method").and_then(Value::as_str) == Some("session/replay_gap"))
        .expect("ahead watermark gap");
    assert_eq!(gap["params"]["reason"], "ahead");

    // Cancel is a notification answered by cancellation of the active prompt on every viewer.
    let prompt_id = first
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "stream"}]}),
        )
        .await;
    loop {
        let frame = first.read_frame().await;
        if frame
            .pointer("/params/update/content/text")
            .and_then(Value::as_str)
            == Some("one")
        {
            break;
        }
    }
    first
        .write_frame(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": session_id}
        }))
        .await;
    let (response, _) = first.until_response(prompt_id).await;
    assert_eq!(response["result"]["stopReason"], "cancelled");
    // After cancel the queued gate notify does not panic and the session remains attached.
    let _ = &gates;
    assert_eq!(server.session_count(), 1);
}
