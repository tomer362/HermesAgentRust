#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_acp::runner::{AcpRunner, AcpTurnRequest};
use hermes_acp::{AcpServer, AcpServerConfig, serve_stdio};
use hermes_contracts::{Message, TokenUsage, TurnEvent};
use hermes_rpc::backend::{
    CompressOutcome, CompressRunRequest, RouteInfo, TurnFailure, TurnOutcome,
};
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

    async fn write_frame(&mut self, frame: &Value) {
        self.writer
            .write_all(format!("{}\n", serde_json::to_string(frame).unwrap()).as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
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

    async fn notify(&mut self, method: &str, params: Value) {
        self.write_frame(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await;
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

    async fn result_with_frames(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let (frame, seen) = self.request(method, params).await;
        assert!(frame.get("error").is_none(), "{method} failed: {frame}");
        (frame["result"].clone(), seen)
    }

    async fn result(&mut self, method: &str, params: Value) -> Value {
        self.result_with_frames(method, params).await.0
    }

    async fn initialize(&mut self) {
        let _ = self
            .result(
                "initialize",
                json!({"protocolVersion": 1, "clientInfo": {"name": "controls-test"}}),
            )
            .await;
    }

    async fn new_session(&mut self, cwd: &std::path::Path) -> String {
        let created = self
            .result(
                "session/new",
                json!({"cwd": cwd.to_string_lossy(), "mcpServers": []}),
            )
            .await;
        created["sessionId"].as_str().unwrap().to_owned()
    }

    async fn reply_text(&mut self, session_id: &str, text: &str) -> String {
        let (frame, seen) = self
            .request(
                "session/prompt",
                json!({"sessionId": session_id, "prompt": [{"type": "text", "text": text}]}),
            )
            .await;
        assert!(frame.get("error").is_none(), "{text} failed: {frame}");
        assert_eq!(frame["result"]["stopReason"], "end_turn", "{text}: {frame}");
        seen.iter()
            .filter_map(|frame| {
                frame
                    .pointer("/params/update/content/text")
                    .and_then(Value::as_str)
            })
            .collect::<Vec<_>>()
            .join("")
    }

    async fn close(mut self) {
        let _ = self.writer.shutdown().await;
        drop(self.writer);
        drop(self.reader);
        let _ = tokio::time::timeout(Duration::from_secs(5), &mut self.task).await;
    }
}

struct ControlRunner {
    runs: mpsc::UnboundedSender<String>,
    hooks: Mutex<Vec<(String, Value)>>,
    compress_started: Arc<Notify>,
    compress_release: Arc<Notify>,
    compress_requests: Mutex<Vec<CompressRunRequest>>,
}

impl ControlRunner {
    fn new() -> (
        Arc<Self>,
        mpsc::UnboundedReceiver<String>,
        Arc<Notify>,
        Arc<Notify>,
    ) {
        let (runs_tx, runs_rx) = mpsc::unbounded_channel();
        let compress_started = Arc::new(Notify::new());
        let compress_release = Arc::new(Notify::new());
        let runner = Arc::new(Self {
            runs: runs_tx,
            hooks: Mutex::new(Vec::new()),
            compress_started: Arc::clone(&compress_started),
            compress_release: Arc::clone(&compress_release),
            compress_requests: Mutex::new(Vec::new()),
        });
        (runner, runs_rx, compress_started, compress_release)
    }

    fn hooks_named(&self, name: &str) -> Vec<Value> {
        self.hooks
            .lock()
            .unwrap()
            .iter()
            .filter(|(hook, _)| hook == name)
            .map(|(_, payload)| payload.clone())
            .collect()
    }
}

#[async_trait]
impl AcpRunner for ControlRunner {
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
        self.runs.send(request.text.clone()).ok();
        if request.text == "slow" {
            let _ = events
                .send(TurnEvent::Text {
                    delta: "partial".to_owned(),
                })
                .await;
            cancel.cancelled().await;
            return Err(TurnFailure {
                cancelled: true,
                message: "turn cancelled".to_owned(),
                transcript: None,
            });
        }
        let transcript = if request.text == "look at this" {
            Some(vec![Message::User {
                content: "[Attached image: image/png]\nplease inspect".to_owned(),
            }])
        } else {
            Some(vec![
                Message::User {
                    content: request.text.clone(),
                },
                Message::Assistant {
                    content: format!("ok:{}", request.text),
                    reasoning: Vec::new(),
                },
            ])
        };
        let _ = events
            .send(TurnEvent::Text {
                delta: format!("ok:{}", request.text),
            })
            .await;
        Ok(TurnOutcome {
            response: format!("ok:{}", request.text),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript,
        })
    }

    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.hooks.lock().unwrap().push((name.to_owned(), payload));
        Vec::new()
    }

    async fn compress(&self, request: CompressRunRequest) -> Result<CompressOutcome, String> {
        self.compress_requests.lock().unwrap().push(request.clone());
        self.compress_started.notify_one();
        self.compress_release.notified().await;
        Ok(CompressOutcome {
            status: "compressed".to_owned(),
            removed: 1,
            before_messages: 2,
            after_messages: 1,
            before_tokens: 40,
            after_tokens: 12,
            summary: json!({"headline": "compressed"}),
            compressed: true,
            message: Some("Context compressed".to_owned()),
            preview_lines: None,
            messages: Some(vec![Message::User {
                content: "summary".to_owned(),
            }]),
        })
    }
}

#[tokio::test]
async fn interrupt_rewrite_attaches_cancelled_prompt_to_follow_up_and_idle_steer() {
    let workspace = tempfile::tempdir().unwrap();
    let (runner, mut runs, _started, _release) = ControlRunner::new();
    let server = AcpServer::new(runner.clone(), AcpServerConfig::default());
    let mut wire = Wire::connect(server).await;
    wire.initialize().await;
    let session_id = wire.new_session(workspace.path()).await;

    let prompt_id = wire
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "slow"}]}),
        )
        .await;
    loop {
        let frame = wire.read_frame().await;
        if frame
            .pointer("/params/update/content/text")
            .and_then(Value::as_str)
            == Some("partial")
        {
            break;
        }
    }
    wire.notify("session/cancel", json!({"sessionId": session_id}))
        .await;
    let (cancelled, _) = wire.until_response(prompt_id).await;
    assert_eq!(cancelled["result"]["stopReason"], "cancelled");
    let _ = tokio::time::timeout(Duration::from_secs(2), runs.recv())
        .await
        .expect("slow recorded")
        .expect("run channel");

    // Plain follow-up after cancel keeps the cancelled request attached.
    let follow = wire.reply_text(&session_id, "use the simpler fix").await;
    assert_eq!(
        follow,
        "ok:slow\n\nUser correction/guidance after interrupt: use the simpler fix"
    );
    let recorded = tokio::time::timeout(Duration::from_secs(2), runs.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        recorded,
        "slow\n\nUser correction/guidance after interrupt: use the simpler fix"
    );

    // The marker was consumed once; a normal next prompt is untouched.
    assert_eq!(wire.reply_text(&session_id, "plain").await, "ok:plain");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), runs.recv())
            .await
            .unwrap()
            .unwrap(),
        "plain"
    );

    // Cancel again: an idle `/steer` becomes the correction of the cancelled prompt and is not
    // dispatched as a slash command (no pre_command hook for it).
    let prompt_id = wire
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "slow"}]}),
        )
        .await;
    loop {
        let frame = wire.read_frame().await;
        if frame
            .pointer("/params/update/content/text")
            .and_then(Value::as_str)
            == Some("partial")
        {
            break;
        }
    }
    wire.notify("session/cancel", json!({"sessionId": session_id}))
        .await;
    let (cancelled, _) = wire.until_response(prompt_id).await;
    assert_eq!(cancelled["result"]["stopReason"], "cancelled");
    let _ = tokio::time::timeout(Duration::from_secs(2), runs.recv())
        .await
        .unwrap()
        .unwrap();
    let steered = wire.reply_text(&session_id, "/steer prefer tests").await;
    assert_eq!(
        steered,
        "ok:slow\n\nUser correction/guidance after interrupt: prefer tests"
    );
    let recorded = tokio::time::timeout(Duration::from_secs(2), runs.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        recorded,
        "slow\n\nUser correction/guidance after interrupt: prefer tests"
    );
    let commands = runner.hooks_named("pre_command");
    assert!(
        commands.iter().all(|payload| payload["command"] != "steer"),
        "{commands:?}"
    );

    // Idle `/steer` without a cancelled prompt is submitted as plain guidance.
    assert_eq!(
        wire.reply_text(&session_id, "/steer focus").await,
        "ok:focus"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), runs.recv())
            .await
            .unwrap()
            .unwrap(),
        "focus"
    );

    wire.close().await;
}

#[tokio::test]
async fn mutating_slash_command_gates_turn_claim_and_drains_queue_after_response() {
    let workspace = tempfile::tempdir().unwrap();
    let (runner, mut runs, started, release) = ControlRunner::new();
    let server = AcpServer::new(runner.clone(), AcpServerConfig::default());
    let mut wire = Wire::connect(server).await;
    wire.initialize().await;
    let session_id = wire.new_session(workspace.path()).await;

    assert_eq!(wire.reply_text(&session_id, "first").await, "ok:first");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), runs.recv())
            .await
            .unwrap()
            .unwrap(),
        "first"
    );

    let compress_id = wire
        .send_request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "/compress here 1"}]
            }),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("compress started");

    // A prompt arriving while /compress is mutating queues behind it and does not run a turn.
    let queued_id = wire
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "after compress"}]}),
        )
        .await;
    let (queued_response, seen) = wire.until_response(queued_id).await;
    assert_eq!(queued_response["result"]["stopReason"], "end_turn");
    let queued_text: String = seen
        .iter()
        .filter_map(|frame| {
            frame
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .collect();
    assert!(
        queued_text.contains("Queued for the next turn. (1 queued)"),
        "{queued_text}"
    );
    assert!(
        runs.try_recv().is_err(),
        "queued prompt ran during /compress"
    );

    release.notify_one();
    let (compress_response, seen) = wire.until_response(compress_id).await;
    assert_eq!(compress_response["result"]["stopReason"], "end_turn");
    let compress_text: String = seen
        .iter()
        .filter_map(|frame| {
            frame
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .collect();
    assert!(
        compress_text.contains("Context compressed: 2 -> 1 messages"),
        "{compress_text}"
    );
    assert!(
        compress_text.contains("~40 -> ~12 tokens"),
        "{compress_text}"
    );
    {
        let requests = runner.compress_requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].source, "acp");
        assert_eq!(requests[0].focus_topic.as_deref(), Some("here 1"));
        assert_eq!(requests[0].transcript.len(), 2);
    }

    let drained = tokio::time::timeout(Duration::from_secs(2), runs.recv())
        .await
        .expect("queued prompt drained")
        .unwrap();
    assert_eq!(drained, "after compress");
    // The queued prompt is announced as a user message chunk.
    let saw_user_chunk = loop {
        let frame = tokio::time::timeout(Duration::from_secs(2), wire.read_frame())
            .await
            .expect("queued user_message_chunk frame");
        if frame
            .pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str)
            == Some("user_message_chunk")
            && frame
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
                == Some("after compress")
        {
            break true;
        }
    };
    assert!(saw_user_chunk, "drained prompt user_message_chunk missing");

    // Aggressive compression is refused locally before calling the runner.
    let aggressive = wire.reply_text(&session_id, "/compress --aggressive").await;
    assert!(
        aggressive.contains("--aggressive is not supported"),
        "{aggressive}"
    );
    assert_eq!(runner.compress_requests.lock().unwrap().len(), 1);

    wire.close().await;
}

#[tokio::test]
async fn slash_alias_hooks_reset_title_undo_retry_and_mcp_tools_fidelity() {
    let workspace = tempfile::tempdir().unwrap();
    let (runner, mut runs, _started, _release) = ControlRunner::new();
    let server = AcpServer::new(runner.clone(), AcpServerConfig::default());
    let mut wire = Wire::connect(server).await;
    wire.initialize().await;
    let created = wire
        .result(
            "session/new",
            json!({
                "cwd": workspace.path().to_string_lossy(),
                "mcpServers": [{"type": "http", "name": "docs", "url": "https://example.test/mcp"}]
            }),
        )
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_owned();

    let tools = wire.reply_text(&session_id, "/tools").await;
    assert!(tools.contains("Editor MCP servers: docs"), "{tools}");

    let undone = wire.reply_text(&session_id, "remember this").await;
    assert_eq!(undone, "ok:remember this");
    let _ = runs.recv().await;
    let undo = wire.reply_text(&session_id, "/undo").await;
    assert!(undo.contains("Undid 1 turn(s) (2 message(s))."), "{undo}");
    assert!(undo.contains("Removed message: remember this"), "{undo}");

    // A media transcript turn is refused by /retry before any destructive rewind.
    let media = wire.reply_text(&session_id, "look at this").await;
    assert_eq!(media, "ok:look at this");
    let _ = runs.recv().await;
    let retry = wire.reply_text(&session_id, "/retry").await;
    assert!(
        retry.contains("/retry: retry does not support media"),
        "{retry}"
    );
    assert!(runs.try_recv().is_err());

    let (frame, seen) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "/title Saved Chat"}]}),
        )
        .await;
    assert_eq!(frame["result"]["stopReason"], "end_turn");
    let info = seen
        .iter()
        .find(|frame| {
            frame
                .pointer("/params/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some("session_info_update")
        })
        .expect("session_info_update");
    assert_eq!(
        info.pointer("/params/update/_meta/hermes/sessionProvenance/acpSessionId")
            .and_then(Value::as_str),
        Some(session_id.as_str())
    );
    assert_eq!(wire.reply_text(&session_id, "/title").await, "Saved Chat");
    let listed = wire
        .result(
            "session/list",
            json!({"cwd": workspace.path().to_string_lossy()}),
        )
        .await;
    assert!(
        listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["sessionId"] == session_id && row["title"] == "Saved Chat"),
        "{listed}"
    );

    // /new dispatches canonical reset with the original alias in pre_command and fires reset hook.
    let cleared = wire.reply_text(&session_id, "/new").await;
    assert!(
        cleared.contains("Conversation history cleared"),
        "{cleared}"
    );
    let commands = runner.hooks_named("pre_command");
    let new_command = commands
        .iter()
        .find(|payload| payload["alias_used"] == "new")
        .expect("pre_command for /new");
    assert_eq!(new_command["command"], "reset");
    assert_eq!(new_command["surface"], "acp");
    assert_eq!(new_command["platform"], "acp");
    let resets = runner.hooks_named("on_session_reset");
    assert_eq!(resets.len(), 1, "{resets:?}");
    assert_eq!(resets[0]["session_id"], session_id);
    assert_eq!(resets[0]["old_session_id"], session_id);
    assert_eq!(resets[0]["new_session_id"], session_id);
    assert_eq!(resets[0]["reason"], "new_session");
    assert_eq!(resets[0]["platform"], "acp");

    wire.close().await;
}
