#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_acp::runner::{AcpRunner, AcpTurnRequest};
use hermes_acp::{AcpServer, AcpServerConfig, serve_stdio};
use hermes_contracts::{TokenUsage, TurnEvent};
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome};
use hermes_runtime::approval::{ApprovalRequest, ApprovalScope, PromptChoice};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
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

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        loop {
            let frame = self.read_frame().await;
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                assert!(frame.get("error").is_none(), "{method} failed: {frame}");
                return frame["result"].clone();
            }
        }
    }

    async fn initialize(&mut self) {
        let _ = self
            .result("initialize", json!({"protocolVersion": 1}))
            .await;
    }

    async fn until_request_permission(&mut self) -> Value {
        loop {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
                return frame;
            }
        }
    }

    async fn until_close_card(&mut self, tool_call_id: &str) -> Value {
        loop {
            let frame = self.read_frame().await;
            if frame
                .pointer("/params/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some("tool_call_update")
                && frame
                    .pointer("/params/update/toolCallId")
                    .and_then(Value::as_str)
                    == Some(tool_call_id)
                && frame
                    .pointer("/params/update/status")
                    .and_then(Value::as_str)
                    .is_some_and(|status| status != "pending")
            {
                return frame;
            }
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
}

struct ApprovalRunner {
    choice: Arc<Mutex<Option<String>>>,
}

#[async_trait]
impl AcpRunner for ApprovalRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
        }
    }

    async fn run(
        &self,
        request: AcpTurnRequest,
        _events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        let Some(prompts) = request.prompts else {
            return Ok(TurnOutcome {
                response: "no-prompts".to_owned(),
                usage: TokenUsage::default(),
                model: "fake-model".to_owned(),
                provider: "fake".to_owned(),
                transcript: None,
            });
        };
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

fn server() -> (AcpServer, Arc<Mutex<Option<String>>>) {
    let choice = Arc::new(Mutex::new(None));
    let runner = Arc::new(ApprovalRunner {
        choice: Arc::clone(&choice),
    });
    (AcpServer::new(runner, AcpServerConfig::default()), choice)
}

async fn create_shared_session(
    workspace: &std::path::Path,
) -> (AcpServer, Arc<Mutex<Option<String>>>, Wire, Wire, String) {
    let (server, choice) = server();
    let mut first = Wire::connect(server.clone()).await;
    let mut second = Wire::connect(server.clone()).await;
    first.initialize().await;
    second.initialize().await;
    let created = first
        .result(
            "session/new",
            json!({"cwd": workspace.to_string_lossy(), "mcpServers": []}),
        )
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let loaded = second
        .result(
            "session/load",
            json!({
                "cwd": workspace.to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": []
            }),
        )
        .await;
    assert_eq!(loaded["sessionId"], session_id);
    (server, choice, first, second, session_id)
}

fn permission_tool_call_id(frame: &Value) -> String {
    frame
        .pointer("/params/toolCall/toolCallId")
        .and_then(Value::as_str)
        .expect("permission tool call id")
        .to_owned()
}

fn assert_update_has_text(frames: &[Value], text: &str) {
    let chunks: String = frames
        .iter()
        .filter_map(|frame| {
            frame
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
        })
        .collect();
    assert!(chunks.contains(text), "missing {text:?} in {frames:?}");
}

#[tokio::test]
async fn multi_viewer_permission_first_answer_settles_and_reaches_every_viewer() {
    let workspace = tempfile::tempdir().unwrap();
    let (server, choice, mut first, mut second, session_id) =
        create_shared_session(workspace.path()).await;

    let prompt_id = first
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "danger"}]}),
        )
        .await;
    let first_permission = first.until_request_permission().await;
    let second_permission = second.until_request_permission().await;
    let tool_call_id = permission_tool_call_id(&first_permission);
    assert_eq!(permission_tool_call_id(&second_permission), tool_call_id);
    assert_eq!(first_permission["params"]["sessionId"], session_id);
    assert_eq!(second_permission["params"]["sessionId"], session_id);

    let snapshot = server.relay_snapshot();
    let pending = snapshot["sessions"][0]["pending_permissions"]
        .as_array()
        .unwrap();
    assert_eq!(pending.len(), 1, "{snapshot}");
    assert_eq!(pending[0]["tool_call_id"], tool_call_id);
    assert_eq!(pending[0]["viewers"].as_array().unwrap().len(), 2);

    // The second viewer answers; the first viewer's card closes and the prompt resolves once.
    second
        .write_frame(&json!({
            "jsonrpc": "2.0",
            "id": second_permission["id"],
            "result": {"outcome": {"outcome": "selected", "optionId": "allow_session"}}
        }))
        .await;
    let close = second.until_close_card(&tool_call_id).await;
    assert_eq!(close["params"]["update"]["status"], "completed");
    let (response, seen) = first.until_response(prompt_id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    let mut all = seen;
    if !all
        .iter()
        .any(|frame| frame.pointer("/params/update/status") == Some(&json!("completed")))
    {
        all.push(first.until_close_card(&tool_call_id).await);
    }
    assert_update_has_text(&all, "approved:session");
    assert_eq!(*choice.lock().unwrap(), Some("session".to_owned()));
    assert_eq!(
        server.relay_snapshot()["sessions"][0]["pending_permissions"],
        json!([])
    );

    // A late answer from the first viewer is ignored (its request was withdrawn on settlement).
    first
        .write_frame(&json!({
            "jsonrpc": "2.0",
            "id": first_permission["id"],
            "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}
        }))
        .await;
    assert_eq!(*choice.lock().unwrap(), Some("session".to_owned()));
    assert_eq!(server.session_count(), 1);
    drop(first);
    drop(second);
}

#[tokio::test]
async fn disconnecting_viewer_leaves_permission_answerable_by_another_viewer() {
    let workspace = tempfile::tempdir().unwrap();
    let (server, choice, first, mut second, session_id) =
        create_shared_session(workspace.path()).await;
    let mut first = first;
    let prompt_id = first
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "danger"}]}),
        )
        .await;
    let first_permission = first.until_request_permission().await;
    let second_permission = second.until_request_permission().await;
    let tool_call_id = permission_tool_call_id(&first_permission);
    assert_eq!(permission_tool_call_id(&second_permission), tool_call_id);

    // Closing the prompting viewer must not deny the execution or end the session.
    first.close().await;
    let snapshot = server.relay_snapshot();
    assert_eq!(snapshot["sessions"][0]["viewers"], json!([2]));
    assert_eq!(server.session_count(), 1);
    assert_eq!(*choice.lock().unwrap(), None);

    second
        .write_frame(&json!({
            "jsonrpc": "2.0",
            "id": second_permission["id"],
            "result": {"outcome": {"outcome": "selected", "optionId": "allow_once"}}
        }))
        .await;
    let close = second.until_close_card(&tool_call_id).await;
    assert_eq!(close["params"]["update"]["status"], "completed");
    // Wait deterministically for the runner choice to settle without wall-clock polling.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if choice.lock().unwrap().as_deref() == Some("once") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "runner did not settle after second viewer answered"
        );
        tokio::task::yield_now().await;
    }
    let _ = prompt_id;
    assert_eq!(
        server.relay_snapshot()["sessions"][0]["pending_permissions"],
        json!([])
    );
    assert_eq!(server.session_count(), 1);
    drop(second);
}

#[tokio::test]
async fn session_cancel_withdraws_pending_permission_on_all_viewers() {
    let workspace = tempfile::tempdir().unwrap();
    let (_server, choice, mut first, mut second, session_id) =
        create_shared_session(workspace.path()).await;
    let prompt_id = first
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "danger"}]}),
        )
        .await;
    let first_permission = first.until_request_permission().await;
    let second_permission = second.until_request_permission().await;
    let tool_call_id = permission_tool_call_id(&first_permission);
    assert_eq!(permission_tool_call_id(&second_permission), tool_call_id);

    first
        .write_frame(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": session_id}
        }))
        .await;
    let (response, _) = first.until_response(prompt_id).await;
    assert_eq!(response["result"]["stopReason"], "cancelled");
    let close = second.until_close_card(&tool_call_id).await;
    assert_eq!(close["params"]["update"]["status"], "failed");
    assert_eq!(*choice.lock().unwrap(), Some("unavailable".to_owned()));
    drop(first);
    drop(second);
}
