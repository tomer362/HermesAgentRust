#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_acp::content::{MAX_PROMPT_BLOCKS, normalize_prompt_blocks};
use hermes_acp::permissions::{
    ApprovalPrompt, FnApprovalPrompt, PermissionOutcome, PermissionRequest,
};
use hermes_acp::runner::{AcpRunner, AcpTurnRequest};
use hermes_acp::{AcpServer, AcpServerConfig, serve_stdio};
use hermes_contracts::{Message, TokenUsage, TurnEvent};
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome};
use hermes_runtime::approval::{ApprovalRequest, ApprovalScope, PromptChoice};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const ONE_PX_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

struct Wire {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: u64,
}

impl Wire {
    async fn connect(server: AcpServer) -> (Self, tokio::task::JoinHandle<std::io::Result<()>>) {
        let (client_io, server_io) = tokio::io::duplex(1024 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let task =
            tokio::spawn(async move { serve_stdio(server, server_read, server_write).await });
        let (client_read, client_write) = tokio::io::split(client_io);
        (
            Self {
                reader: BufReader::new(client_read),
                writer: client_write,
                next_id: 1,
            },
            task,
        )
    }

    fn next_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    async fn write_frame(&mut self, frame: &Value) {
        self.writer
            .write_all(format!("{}\n", serde_json::to_string(frame).unwrap()).as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
    }

    async fn send(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id();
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

    async fn respond(&mut self, id: Value, result: Value) {
        self.write_frame(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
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

    async fn request(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let id = self.send(method, params).await;
        self.until_response(id).await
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

    async fn initialize(&mut self) -> (Value, Vec<Value>) {
        self.request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {"readTextFile": true, "writeTextFile": true}
                },
                "clientInfo": {"name": "fake-editor", "version": "1.0"},
            }),
        )
        .await
    }

    async fn new_session(&mut self, cwd: &std::path::Path) -> (String, Value, Vec<Value>) {
        let (response, frames) = self
            .request(
                "session/new",
                json!({"cwd": cwd.to_string_lossy(), "mcpServers": []}),
            )
            .await;
        let session_id = response["result"]["sessionId"]
            .as_str()
            .expect("sessionId")
            .to_owned();
        (session_id, response, frames)
    }
}

fn text_prompt(text: &str) -> Value {
    json!([{"type": "text", "text": text}])
}

fn file_uri(path: &std::path::Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let mut uri = String::from("file://");
    if !text.starts_with('/') {
        uri.push('/');
    }
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            uri.push(byte as char);
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

fn session_updates(frames: &[Value]) -> Vec<&Value> {
    frames
        .iter()
        .filter(|frame| frame.get("method").and_then(Value::as_str) == Some("session/update"))
        .filter_map(|frame| frame.pointer("/params/update"))
        .collect()
}

fn concat_chunks(frames: &[Value], kind: &str) -> String {
    let mut text = String::new();
    for update in session_updates(frames) {
        if update.get("sessionUpdate").and_then(Value::as_str) == Some(kind)
            && let Some(chunk) = update.pointer("/content/text").and_then(Value::as_str)
        {
            text.push_str(chunk);
        }
    }
    text
}

struct StreamRunner {
    calls: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl AcpRunner for StreamRunner {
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
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        self.calls
            .lock()
            .unwrap()
            .push((request.text.clone(), request.input_id.clone()));
        let _ = events
            .send(TurnEvent::Text {
                delta: "Hel".to_owned(),
            })
            .await;
        let _ = events
            .send(TurnEvent::Text {
                delta: "lo".to_owned(),
            })
            .await;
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
        let _ = events
            .send(TurnEvent::Usage {
                counts: TokenUsage {
                    input_tokens: 7,
                    output_tokens: 5,
                    ..TokenUsage::default()
                },
            })
            .await;
        Ok(TurnOutcome {
            response: "Hello".to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: Some(vec![
                Message::User {
                    content: request.text.clone(),
                },
                Message::Assistant {
                    content: "Hello".to_owned(),
                    reasoning: Vec::new(),
                },
            ]),
        })
    }
}

struct SlowRunner {
    cancelled: Mutex<Option<oneshot::Sender<()>>>,
}

#[async_trait]
impl AcpRunner for SlowRunner {
    async fn run(
        &self,
        _request: AcpTurnRequest,
        events: mpsc::Sender<TurnEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        let _ = events
            .send(TurnEvent::Text {
                delta: "partial".to_owned(),
            })
            .await;
        cancel.cancelled().await;
        if let Some(sender) = self.cancelled.lock().unwrap().take() {
            let _ = sender.send(());
        }
        Err(TurnFailure {
            cancelled: true,
            message: "turn cancelled".to_owned(),
            transcript: None,
        })
    }
}

struct ApprovalRunner {
    choice: Arc<Mutex<Option<String>>>,
}

#[async_trait]
impl AcpRunner for ApprovalRunner {
    async fn run(
        &self,
        request: AcpTurnRequest,
        _events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        let prompts = request.prompts.expect("prompt bridge");
        let approval = ApprovalRequest {
            tool_name: "terminal",
            description: "Run command flagged as dangerous (delete): rm -rf /",
            scope: ApprovalScope::Permanent("delete"),
        };
        let choice = match prompts
            .approval(&request.session_id, &approval, Duration::from_secs(5))
            .await
        {
            PromptChoice::Once => "once",
            PromptChoice::Session => "session",
            PromptChoice::Always => "always",
            PromptChoice::Deny => "deny",
            PromptChoice::TimedOut => "timeout",
            PromptChoice::Unavailable => "unavailable",
        };
        *self.choice.lock().unwrap() = Some(choice.to_owned());
        Ok(TurnOutcome {
            response: format!("approved:{choice}"),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

struct ReattachRunner {
    cancelled: Mutex<Option<oneshot::Sender<()>>>,
}

#[async_trait]
impl AcpRunner for ReattachRunner {
    async fn run(
        &self,
        request: AcpTurnRequest,
        events: mpsc::Sender<TurnEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        if request.text == "slow" {
            let _ = events
                .send(TurnEvent::Text {
                    delta: "partial".to_owned(),
                })
                .await;
            cancel.cancelled().await;
            if let Some(sender) = self.cancelled.lock().unwrap().take() {
                let _ = sender.send(());
            }
            return Err(TurnFailure {
                cancelled: true,
                message: "turn cancelled".to_owned(),
                transcript: None,
            });
        }
        Ok(TurnOutcome {
            response: format!("quick:{text}", text = request.text),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

struct CaptureRunner {
    texts: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl AcpRunner for CaptureRunner {
    async fn run(
        &self,
        request: AcpTurnRequest,
        _events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        self.texts.lock().unwrap().push(request.text.clone());
        Ok(TurnOutcome {
            response: "ok".to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: Some(vec![Message::User {
                content: request.text,
            }]),
        })
    }
}

#[tokio::test]
async fn initialize_session_new_prompt_streams_updates_and_usage() {
    let workspace = tempfile::tempdir().unwrap();
    let runner = Arc::new(StreamRunner {
        calls: Mutex::new(Vec::new()),
    });
    let server = AcpServer::new(runner.clone(), AcpServerConfig::default());
    let (mut wire, task) = Wire::connect(server.clone()).await;

    let (init, _) = wire.initialize().await;
    assert!(init.get("error").is_none(), "{init}");
    let result = &init["result"];
    assert_eq!(result["protocolVersion"], 1);
    assert_eq!(result["agentInfo"]["name"], "hermes-agent");
    assert_eq!(result["agentInfo"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(result["agentCapabilities"]["loadSession"], true);
    assert_eq!(
        result["agentCapabilities"]["promptCapabilities"]["image"],
        true
    );
    assert_eq!(
        result["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
        true
    );
    assert!(result["agentCapabilities"]["sessionCapabilities"]["list"].is_object());
    let methods = result["authMethods"].as_array().unwrap();
    assert!(methods.iter().any(|method| method["id"] == "hermes-setup"
        && method["type"] == "terminal"
        && method["args"] == json!(["--setup"])));
    assert_eq!(server.client_fs_capabilities(), (true, true));
    assert_eq!(server.client_name().as_deref(), Some("fake-editor"));

    let (session_id, created, _) = wire.new_session(workspace.path()).await;
    assert_eq!(created["result"]["sessionId"], session_id);
    assert_eq!(created["result"]["modes"]["currentModeId"], "default");
    let mode_ids: Vec<&str> = created["result"]["modes"]["availableModes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|mode| mode["id"].as_str())
        .collect();
    assert_eq!(mode_ids, vec!["default", "accept_edits", "dont_ask"]);
    let config_options = created["result"]["configOptions"].as_array().unwrap();
    let option_ids: Vec<&str> = config_options
        .iter()
        .filter_map(|option| option["id"].as_str())
        .collect();
    assert!(option_ids.contains(&"edit_approval_policy"));
    assert!(option_ids.contains(&"model"));
    assert!(option_ids.contains(&"reasoning_effort"));
    assert!(!option_ids.contains(&"service_tier"));
    assert_eq!(
        created["result"]["models"]["currentModelId"],
        "fake:fake-model"
    );
    assert_eq!(
        created["result"]["_meta"]["hermes"]["sessionProvenance"]["acpSessionId"],
        session_id
    );

    let id = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": text_prompt("hello")}),
        )
        .await;
    let (response, frames) = wire.until_response(id).await;
    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert_eq!(response["result"]["usage"]["inputTokens"], 7);
    assert_eq!(response["result"]["usage"]["outputTokens"], 5);
    assert_eq!(response["result"]["usage"]["totalTokens"], 12);
    assert_eq!(concat_chunks(&frames, "agent_message_chunk"), "Hello");
    // Streamed chunks share one UUID messageId and never duplicate the final response.
    let ids: Vec<&str> = session_updates(&frames)
        .into_iter()
        .filter(|update| update["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|update| update["messageId"].as_str())
        .collect();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1]);
    assert!(uuid::Uuid::parse_str(ids[0]).is_ok());
    let tool_updates: Vec<&Value> = session_updates(&frames)
        .into_iter()
        .filter(|update| {
            matches!(
                update["sessionUpdate"].as_str(),
                Some("tool_call") | Some("tool_call_update")
            )
        })
        .collect();
    assert_eq!(tool_updates.len(), 2);
    assert_eq!(tool_updates[0]["sessionUpdate"], "tool_call");
    assert_eq!(tool_updates[0]["toolCallId"], "tc-1");
    assert_eq!(tool_updates[0]["kind"], "execute");
    assert_eq!(tool_updates[0]["status"], "in_progress");
    assert_eq!(tool_updates[1]["sessionUpdate"], "tool_call_update");
    assert_eq!(tool_updates[1]["status"], "completed");

    let calls = runner.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "hello");
    assert!(uuid::Uuid::parse_str(&calls[0].1).is_ok());

    let (listed, _) = wire
        .request(
            "session/list",
            json!({"cwd": workspace.path().to_string_lossy()}),
        )
        .await;
    let sessions = listed["result"]["sessions"].as_array().unwrap();
    assert!(sessions.iter().any(|row| row["sessionId"] == session_id));

    // A second identical prompt after the ack is new work with a fresh input id.
    let id = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": text_prompt("hello")}),
        )
        .await;
    let (response, _) = wire.until_response(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let calls = runner.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].1, calls[1].1);

    // Stable session settings accepted.
    let (mode, _) = wire
        .request(
            "session/set_mode",
            json!({"sessionId": session_id, "modeId": "accept_edits"}),
        )
        .await;
    assert_eq!(mode["result"], json!({}));
    let (config, _) = wire
        .request(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "edit_approval_policy", "value": "workspace_session"}),
        )
        .await;
    let options = config["result"]["configOptions"].as_array().unwrap();
    assert_eq!(
        options
            .iter()
            .find(|option| option["id"] == "edit_approval_policy")
            .unwrap()["currentValue"],
        "workspace_session"
    );
    let (model, _) = wire
        .request(
            "session/set_model",
            json!({"sessionId": session_id, "modelId": "other-model"}),
        )
        .await;
    assert_eq!(model["result"], json!({}));

    drop(wire);
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("server task finished")
        .unwrap();
    assert!(result.is_ok());
    assert_eq!(server.session_count(), 0);
}

#[tokio::test]
async fn session_cancel_interrupts_running_turn_and_returns_cancelled() {
    let workspace = tempfile::tempdir().unwrap();
    let (tx, rx) = oneshot::channel();
    let runner = Arc::new(SlowRunner {
        cancelled: Mutex::new(Some(tx)),
    });
    let server = AcpServer::new(runner, AcpServerConfig::default());
    let (mut wire, task) = Wire::connect(server).await;
    wire.initialize().await;
    let (session_id, _, _) = wire.new_session(workspace.path()).await;

    let prompt_id = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": text_prompt("slow")}),
        )
        .await;
    loop {
        let frame = wire.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("session/update")
            && frame
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
                == Some("partial")
        {
            break;
        }
    }
    wire.notify("session/cancel", json!({"sessionId": session_id}))
        .await;
    let (response, _) = wire.until_response(prompt_id).await;
    assert_eq!(response["result"]["stopReason"], "cancelled");
    tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("runner observed cancel")
        .unwrap();
    drop(wire);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn permission_request_round_trips_and_closes_card() {
    let workspace = tempfile::tempdir().unwrap();
    let choice = Arc::new(Mutex::new(None));
    let runner = Arc::new(ApprovalRunner {
        choice: Arc::clone(&choice),
    });
    let server = AcpServer::new(runner, AcpServerConfig::default());
    let (mut wire, task) = Wire::connect(server).await;
    wire.initialize().await;
    let (session_id, _, _) = wire.new_session(workspace.path()).await;
    let prompt_id = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": text_prompt("danger")}),
        )
        .await;
    let mut frames = Vec::new();
    let permission = loop {
        let frame = wire.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            break frame;
        }
        frames.push(frame);
    };
    let params = &permission["params"];
    assert_eq!(params["sessionId"], session_id);
    let tool_call = &params["toolCall"];
    assert_eq!(tool_call["kind"], "execute");
    assert_eq!(tool_call["status"], "pending");
    assert!(tool_call["title"].as_str().unwrap().contains("rm -rf /"));
    assert!(
        tool_call["content"][0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("dangerous")
    );
    assert_eq!(tool_call["rawInput"]["tool"], "terminal");
    let options: Vec<&str> = params["options"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|option| option["optionId"].as_str())
        .collect();
    assert_eq!(
        options,
        vec![
            "allow_once",
            "allow_session",
            "allow_always",
            "deny",
            "deny_always"
        ]
    );
    wire.respond(
        permission["id"].clone(),
        json!({"outcome": {"outcome": "selected", "optionId": "allow_session"}}),
    )
    .await;
    let (response, rest) = wire.until_response(prompt_id).await;
    frames.extend(rest);
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert_eq!(
        concat_chunks(&frames, "agent_message_chunk"),
        "approved:session"
    );
    assert_eq!(*choice.lock().unwrap(), Some("session".to_owned()));
    let closed = session_updates(&frames)
        .into_iter()
        .find(|update| update["sessionUpdate"] == "tool_call_update")
        .expect("permission card closed");
    assert_eq!(closed["toolCallId"], tool_call["toolCallId"]);
    assert_eq!(closed["status"], "completed");
    drop(wire);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn cancelled_permission_denies_and_marks_card_failed() {
    let workspace = tempfile::tempdir().unwrap();
    let choice = Arc::new(Mutex::new(None));
    let runner = Arc::new(ApprovalRunner {
        choice: Arc::clone(&choice),
    });
    let server = AcpServer::new(runner, AcpServerConfig::default());
    let (mut wire, task) = Wire::connect(server).await;
    wire.initialize().await;
    let (session_id, _, _) = wire.new_session(workspace.path()).await;
    let prompt_id = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": text_prompt("danger")}),
        )
        .await;
    let mut frames = Vec::new();
    let permission = loop {
        let frame = wire.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            break frame;
        }
        frames.push(frame);
    };
    wire.respond(
        permission["id"].clone(),
        json!({"outcome": {"outcome": "cancelled"}}),
    )
    .await;
    let (_response, rest) = wire.until_response(prompt_id).await;
    frames.extend(rest);
    assert_eq!(*choice.lock().unwrap(), Some("deny".to_owned()));
    let closed = session_updates(&frames)
        .into_iter()
        .find(|update| update["sessionUpdate"] == "tool_call_update")
        .expect("permission card closed");
    assert_eq!(closed["status"], "failed");
    drop(wire);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn injectable_approval_prompt_bypasses_wire_permission_request() {
    let workspace = tempfile::tempdir().unwrap();
    let seen: Arc<Mutex<Option<PermissionRequest>>> = Arc::new(Mutex::new(None));
    let seen_clone = Arc::clone(&seen);
    let approval: Arc<dyn ApprovalPrompt> =
        Arc::new(FnApprovalPrompt(move |request: &PermissionRequest| {
            *seen_clone.lock().unwrap() = Some(request.clone());
            PermissionOutcome::selected("allow_always", "allow_always")
        }));
    let choice = Arc::new(Mutex::new(None));
    let runner = Arc::new(ApprovalRunner {
        choice: Arc::clone(&choice),
    });
    let server = AcpServer::new(
        runner,
        AcpServerConfig::default().with_approval_prompt(approval),
    );
    let (mut wire, task) = Wire::connect(server).await;
    wire.initialize().await;
    let (session_id, _, _) = wire.new_session(workspace.path()).await;
    let id = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": text_prompt("danger")}),
        )
        .await;
    let (response, frames) = wire.until_response(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    assert!(
        !frames
            .iter()
            .any(|frame| frame.get("method").and_then(Value::as_str)
                == Some("session/request_permission"))
    );
    assert_eq!(*choice.lock().unwrap(), Some("always".to_owned()));
    let request = seen.lock().unwrap().clone().expect("approval request seen");
    assert_eq!(request.session_id, session_id);
    assert_eq!(request.tool_name.as_deref(), Some("terminal"));
    assert!(request.allow_permanent && request.allow_session);
    drop(wire);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn content_boundaries_hold_over_stdio() {
    let workspace = tempfile::tempdir().unwrap();
    let notes = workspace.path().join("notes.md");
    std::fs::write(&notes, "# Notes\n\nAttached body").unwrap();
    let texts = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(CaptureRunner {
        texts: Arc::clone(&texts),
    });
    let server = AcpServer::new(runner, AcpServerConfig::default());
    let (mut wire, task) = Wire::connect(server).await;
    wire.initialize().await;
    let (session_id, _, _) = wire.new_session(workspace.path()).await;

    // Unsupported image format degrades to a text note; the prompt still runs.
    let mut bmp_bytes = vec![b'B', b'M'];
    bmp_bytes.extend_from_slice(&[0u8; 64]);
    let bmp = BASE64.encode(bmp_bytes);
    let id = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [
                {"type": "text", "text": "what is this?"},
                {"type": "image", "data": bmp, "mimeType": "image/bmp"},
            ]}),
        )
        .await;
    let (response, _) = wire.until_response(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let text = texts.lock().unwrap().last().cloned().unwrap();
    assert!(text.contains("what is this?"));
    assert!(text.contains("[Image omitted: unsupported image format]"));

    // Supported image is normalized to an image part but stays bounded in the text prompt.
    let png = BASE64.encode(ONE_PX_PNG);
    let id = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [
                {"type": "text", "text": "describe"},
                {"type": "image", "data": png, "mimeType": "application/octet-stream"},
            ]}),
        )
        .await;
    let (response, _) = wire.until_response(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let text = texts.lock().unwrap().last().cloned().unwrap();
    assert!(text.contains("describe"));
    assert!(text.contains("[Attached image:"));

    // Invalid base64 is a strict invalid-params rejection and never runs the turn.
    let before = texts.lock().unwrap().len();
    let id = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [
                {"type": "text", "text": "bad"},
                {"type": "image", "data": "!!!", "mimeType": "image/png"},
            ]}),
        )
        .await;
    let (response, _) = wire.until_response(id).await;
    assert_eq!(response["error"]["code"], -32602);
    assert_eq!(texts.lock().unwrap().len(), before);

    // Resource link is inlined as text.
    let id = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [
                {"type": "text", "text": "read this"},
                {"type": "resource_link", "uri": file_uri(&notes), "name": "notes.md", "mimeType": "text/markdown"},
            ]}),
        )
        .await;
    let (response, _) = wire.until_response(id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let text = texts.lock().unwrap().last().cloned().unwrap();
    assert!(text.contains("[Attached file: notes.md]"));
    assert!(text.contains("Attached body"));

    // Unknown block type is rejected at the boundary.
    let id = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "audio", "data": "x"}]}),
        )
        .await;
    let (response, _) = wire.until_response(id).await;
    assert_eq!(response["error"]["code"], -32602);

    // Unknown method and malformed frame preserve the connection.
    let (unknown, _) = wire.request("bogus/method", json!({})).await;
    assert_eq!(unknown["error"]["code"], -32601);
    wire.writer.write_all(b"not json\n").await.unwrap();
    wire.writer.flush().await.unwrap();
    let parse_error = wire.read_frame().await;
    assert_eq!(parse_error["error"]["code"], -32700);

    drop(wire);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn disconnect_cancels_turns_cleans_sessions_and_records_lost_turn() {
    let workspace = tempfile::tempdir().unwrap();
    let (tx, rx) = oneshot::channel();
    let runner = Arc::new(SlowRunner {
        cancelled: Mutex::new(Some(tx)),
    });
    let server = AcpServer::new(runner, AcpServerConfig::default());
    let (mut wire, task) = Wire::connect(server.clone()).await;
    wire.initialize().await;
    let (session_id, _, _) = wire.new_session(workspace.path()).await;
    let _prompt_id = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": text_prompt("slow")}),
        )
        .await;
    loop {
        let frame = wire.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("session/update")
            && frame
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
                == Some("partial")
        {
            break;
        }
    }
    drop(wire);
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("server finished after disconnect")
        .unwrap();
    assert!(result.is_ok());
    tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("runner observed disconnect cancellation")
        .unwrap();
    assert_eq!(server.session_count(), 0);
    assert!(server.lost_turn_id(&session_id).is_some());
}

#[tokio::test]
async fn content_module_normalizes_blocks_and_enforces_limits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("notes with spaces.md");
    std::fs::write(&file, "# Notes\n\nbody").unwrap();
    let blocks = json!([
        {"type": "text", "text": "Please read this file"},
        {"type": "resource_link", "uri": file_uri(&file), "name": "notes with spaces.md", "title": "Project notes", "mimeType": "text/markdown"},
    ]);
    let normalized = normalize_prompt_blocks(&blocks, Some(dir.path())).unwrap();
    assert!(!normalized.text_only);
    let expected = format!(
        "[Attached file: Project notes (notes with spaces.md)]\nURI: {}\n\n# Notes\n\nbody",
        file_uri(&file)
    );
    assert_eq!(
        normalized.openai_content(),
        Value::String(format!("Please read this file\n{expected}"))
    );
    assert!(
        normalized
            .text
            .contains("[Attached file: Project notes (notes with spaces.md)]")
    );

    let text = normalize_prompt_blocks(&json!([{"type": "text", "text": "/help"}]), None).unwrap();
    assert_eq!(text.openai_content(), Value::String("/help".to_owned()));
    assert!(text.text_only);

    let image = normalize_prompt_blocks(
        &json!([
            {"type": "text", "text": "What is in this image?"},
            {"type": "image", "data": BASE64.encode(ONE_PX_PNG), "mimeType": "image/png"},
        ]),
        None,
    )
    .unwrap();
    let content = image.openai_content();
    let parts = content.as_array().unwrap();
    assert_eq!(
        parts[0],
        json!({"type": "text", "text": "What is in this image?"})
    );
    assert!(
        parts[1]["image_url"]["url"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );
    assert!(image.text.contains("[Attached image: image/png]"));
    assert_eq!(image.attachments, 1);

    // Mislabeled jpg named png: sniffed bytes win.
    let mislabeled = normalize_prompt_blocks(
        &json!([{"type": "image", "data": BASE64.encode(ONE_PX_PNG), "mimeType": "image/jpeg"}]),
        None,
    )
    .unwrap();
    let url = mislabeled.openai_content()[0]["image_url"]["url"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(url.starts_with("data:image/png;base64,"), "{url}");

    // Unsupported bytes degrade to a note, never reject.
    let bmp = normalize_prompt_blocks(
        &json!([{"type": "text", "text": "hi"}, {"type": "image", "data": BASE64.encode(b"BM0000"), "mimeType": "image/bmp"}]),
        None,
    )
    .unwrap();
    assert_eq!(bmp.text, "hi\n[Image omitted: unsupported image format]");
    assert_eq!(bmp.attachments, 0);

    assert_eq!(
        normalize_prompt_blocks(&json!([{"type": "image", "data": "***"}]), None)
            .unwrap_err()
            .code,
        -32602
    );
    assert_eq!(
        normalize_prompt_blocks(&json!([{"type": "video", "data": "x"}]), None)
            .unwrap_err()
            .code,
        -32602
    );
    let too_many: Vec<Value> = (0..=MAX_PROMPT_BLOCKS)
        .map(|_| json!({"type": "text", "text": "x"}))
        .collect();
    assert_eq!(
        normalize_prompt_blocks(&Value::Array(too_many), None)
            .unwrap_err()
            .code,
        -32602
    );

    // Binary files are omitted, oversize text is truncated with a note.
    let binary = dir.path().join("data.bin");
    std::fs::write(&binary, [0u8, 1, 2, 3, 4]).unwrap();
    let binary_blocks = json!([{"type": "resource_link", "uri": file_uri(&binary), "mimeType": "application/octet-stream"}]);
    let normalized = normalize_prompt_blocks(&binary_blocks, None).unwrap();
    assert!(
        normalized
            .text
            .contains("[Binary file omitted: 5 bytes, mime=application/octet-stream]")
    );
    let big = dir.path().join("big.txt");
    std::fs::write(&big, vec![b'a'; 512 * 1024 + 10]).unwrap();
    let big_blocks =
        json!([{"type": "resource_link", "uri": file_uri(&big), "mimeType": "text/plain"}]);
    let normalized = normalize_prompt_blocks(&big_blocks, None).unwrap();
    assert!(
        normalized
            .text
            .contains("truncated to 524288 of 524298 bytes")
    );

    // Embedded resource text and blob.
    let embedded = normalize_prompt_blocks(
        &json!([{"type": "resource", "resource": {"uri": "file:///x.txt", "mimeType": "text/plain", "text": "hello"}}]),
        None,
    )
    .unwrap();
    assert!(embedded.text.contains("hello"));
    let embedded_blob = normalize_prompt_blocks(
        &json!([{"type": "resource", "resource": {"uri": "file:///x.bin", "mimeType": "application/octet-stream", "blob": BASE64.encode(b"abc")}}]),
        None,
    )
    .unwrap();
    assert!(embedded_blob.text.contains("abc"));
}

#[tokio::test]
async fn reattach_after_disconnect_loads_unknown_notice_and_discard_recovers() {
    let workspace = tempfile::tempdir().unwrap();
    let (tx, rx) = oneshot::channel();
    let runner = Arc::new(ReattachRunner {
        cancelled: Mutex::new(Some(tx)),
    });
    let server = AcpServer::new(runner, AcpServerConfig::default());
    let (mut wire, task) = Wire::connect(server.clone()).await;
    wire.initialize().await;
    let (session_id, _, _) = wire.new_session(workspace.path()).await;
    let _ = wire
        .send(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": text_prompt("slow")}),
        )
        .await;
    loop {
        let frame = wire.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("session/update")
            && frame
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
                == Some("partial")
        {
            break;
        }
    }
    drop(wire);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("first connection task finished")
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), rx)
        .await
        .expect("runner cancelled")
        .unwrap();
    let lost_id = server
        .lost_turn_id(&session_id)
        .expect("lost turn marker survives disconnect");

    let (mut wire, task) = Wire::connect(server.clone()).await;
    wire.initialize().await;
    let (loaded, frames) = wire
        .request(
            "session/load",
            json!({
                "cwd": workspace.path().to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": [],
            }),
        )
        .await;
    assert!(loaded.get("error").is_none(), "{loaded}");
    assert_eq!(loaded["result"]["sessionId"], session_id);
    let notice = concat_chunks(&frames, "agent_message_chunk");
    assert!(notice.contains("do not resend"), "{notice}");
    assert!(notice.contains(&format!("/discard {lost_id}")), "{notice}");
    assert!(
        notice.contains(&format!("sessions discard {session_id}")),
        "{notice}"
    );

    let (refused, _) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": text_prompt("next input")}),
        )
        .await;
    assert_eq!(refused["error"]["code"], -32000);
    assert!(
        refused["error"]["message"]
            .as_str()
            .unwrap()
            .contains("unknown_execution")
    );

    let (discarded, frames) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": text_prompt(&format!("/discard {lost_id}"))}),
        )
        .await;
    assert_eq!(discarded["result"]["stopReason"], "end_turn");
    assert!(concat_chunks(&frames, "agent_message_chunk").contains("Discarded lost turn"));
    assert_eq!(server.lost_turn_id(&session_id), None);

    let (recovered, frames) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": text_prompt("quick")}),
        )
        .await;
    assert_eq!(recovered["result"]["stopReason"], "end_turn");
    assert_eq!(concat_chunks(&frames, "agent_message_chunk"), "quick:quick");
    drop(wire);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn client_fs_capability_routes_server_file_seam_over_the_wire() {
    let workspace = tempfile::tempdir().unwrap();
    let texts = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(CaptureRunner { texts });
    let server = AcpServer::new(runner, AcpServerConfig::default());
    let (mut wire, task) = Wire::connect(server.clone()).await;
    wire.initialize().await;
    let (session_id, _, _) = wire.new_session(workspace.path()).await;

    let server_for_read = server.clone();
    let sid = session_id.clone();
    let read_task = tokio::spawn(async move {
        server_for_read
            .read_text_file(&sid, &json!({"path": "note.txt"}))
            .await
    });
    let request = loop {
        let frame = wire.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("fs/read_text_file") {
            break frame;
        }
    };
    assert_eq!(request["params"]["path"], "note.txt");
    wire.respond(request["id"].clone(), json!({"content": "from-client"}))
        .await;
    let read = read_task.await.unwrap().unwrap();
    assert_eq!(read["content"], "from-client");

    let server_for_write = server.clone();
    let sid_write = session_id.clone();
    let write_task = tokio::spawn(async move {
        server_for_write
            .write_text_file(&sid_write, &json!({"path": "out.txt", "content": "hello"}))
            .await
    });
    let request = loop {
        let frame = wire.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("fs/write_text_file") {
            break frame;
        }
    };
    assert_eq!(request["params"]["path"], "out.txt");
    assert_eq!(request["params"]["content"], "hello");
    wire.respond(request["id"].clone(), Value::Null).await;
    let written = write_task.await.unwrap().unwrap();
    assert_eq!(written, Value::Null);

    drop(wire);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn session_redaction_logging_and_resume_unknown_basics() {
    let workspace = tempfile::tempdir().unwrap();
    let runner = Arc::new(StreamRunner {
        calls: Mutex::new(Vec::new()),
    });
    let server = AcpServer::new(runner, AcpServerConfig::default());
    let (mut wire, task) = Wire::connect(server).await;
    wire.initialize().await;
    let (sid, _, _) = wire.new_session(workspace.path()).await;
    // `session/load` for an unknown id returns a null result (upstream direct API returns None).
    let (loaded, _) = wire
        .request(
            "session/load",
            json!({"cwd": workspace.path().to_string_lossy(), "sessionId": "bogus", "mcpServers": []}),
        )
        .await;
    assert!(loaded.get("error").is_none());
    assert_eq!(loaded["result"], Value::Null);
    // `session/resume` for an unknown id creates a fresh session and replays nothing.
    let (resumed, frames) = wire
        .request(
            "session/resume",
            json!({"cwd": workspace.path().to_string_lossy(), "sessionId": "unknown", "mcpServers": []}),
        )
        .await;
    assert!(
        resumed["result"]["sessionId"]
            .as_str()
            .is_some_and(|id| !id.is_empty() && id != "unknown")
    );
    assert!(session_updates(&frames).is_empty());
    // Fork copies a live session's transcript into a new id.
    let (forked, _) = wire
        .request(
            "session/fork",
            json!({"cwd": workspace.path().to_string_lossy(), "sessionId": sid, "mcpServers": []}),
        )
        .await;
    let forked_id = forked["result"]["sessionId"].as_str().unwrap();
    assert!(!forked_id.is_empty() && forked_id != sid);
    drop(wire);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;

    let buffer = Arc::new(Mutex::new(Vec::<u8>::new()));
    struct SharedBuffer(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for SharedBuffer {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let logger = hermes_acp::logging::AcpLogger::new(SharedBuffer(Arc::clone(&buffer)));
    logger.info("request failed: OPENROUTER_API_KEY=sk-proj-AbCdEf1234567890SecretValue999");
    let output = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
    assert!(output.contains("OPENROUTER_API_KEY="));
    assert!(!output.contains("AbCdEf1234567890SecretValue999"));
}
