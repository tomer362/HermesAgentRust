#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, TokenUsage, ToolCall, TurnEvent};
use hermes_rpc::RpcServer;
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use hermes_rpc::transport::serve_stdio;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

struct Wire {
    reader: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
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

    async fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        self.writer
            .write_all(format!("{}\n", serde_json::to_string(&frame).unwrap()).as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        loop {
            let frame = self.read_frame().await;
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return frame;
            }
        }
    }

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let frame = self.request(method, params).await;
        assert!(frame.get("error").is_none(), "{method} failed: {frame}");
        frame["result"].clone()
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

    async fn wait_completion_and_todo(&mut self) -> (Value, Option<Value>) {
        let mut todo_update = None;
        loop {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) != Some("event") {
                continue;
            }
            match frame["params"]["type"].as_str() {
                Some("todo.updated") => {
                    todo_update = Some(frame["params"]["payload"].clone());
                }
                Some("message.complete") => {
                    return (frame["params"]["payload"].clone(), todo_update);
                }
                _ => {}
            }
        }
    }
}

struct TodoRunner;

#[async_trait]
impl TurnRunner for TodoRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
        }
    }

    async fn run(
        &self,
        request: TurnRunRequest,
        _events: tokio::sync::mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        let result = json!({
            "todos": [
                {"id": "a", "content": "Finished task", "status": "completed"},
                {"id": "b", "content": "Pending task", "status": "in_progress"}
            ],
            "revision": 1
        })
        .to_string();
        Ok(TurnOutcome {
            response: "Tasks ready".to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: Some(vec![
                Message::User {
                    content: request.text,
                },
                Message::AssistantToolCalls {
                    calls: vec![ToolCall {
                        id: "call-todos".to_owned(),
                        name: "todo_list".to_owned(),
                        arguments: json!({"todos": [{"id": "a", "content": "Finished task", "status": "completed"}]}),
                    }],
                    content: None,
                    reasoning: Vec::new(),
                },
                Message::Tool {
                    tool_call_id: "call-todos".to_owned(),
                    content: result,
                    effect_disposition: None,
                },
                Message::Assistant {
                    content: "Tasks ready".to_owned(),
                    reasoning: Vec::new(),
                },
            ]),
        })
    }
}

#[tokio::test]
async fn todo_snapshot_projects_on_resume_events_and_message_complete_context() {
    let dir = tempfile::tempdir().unwrap();
    let server = RpcServer::new(dir.path().to_path_buf(), Arc::new(TodoRunner));
    let mut wire = Wire::connect(server).await;
    let created = wire
        .result("session.create", json!({"title": "Todo session"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    assert_eq!(created["todo_state"], Value::Null);

    let submitted = wire
        .result(
            "prompt.submit",
            json!({"session_id": sid, "text": "plan tasks"}),
        )
        .await;
    assert_eq!(submitted, json!({"status": "streaming"}));
    let (complete, todo_update) = wire.wait_completion_and_todo().await;
    assert_eq!(complete["status"], "complete");
    assert_eq!(complete["text"], "Tasks ready");
    assert_eq!(complete["context_estimated"], true);
    assert!(complete["context_used"].is_number());
    assert!(
        complete["context_length"]
            .as_u64()
            .is_some_and(|max| max > 0)
    );
    assert!(complete["context_percent"].is_number());
    let todo_update = todo_update.expect("todo.updated event before message.complete");
    assert_eq!(todo_update["revision"], 1);
    assert_eq!(todo_update["todos"][0]["id"], "a");
    assert_eq!(todo_update["todos"][0]["content"], "Finished task");
    assert_eq!(todo_update["todos"][0]["status"], "completed");
    assert_eq!(todo_update["todos"][1]["id"], "b");
    assert_eq!(todo_update["todos"][1]["status"], "in_progress");
    assert!(
        !todo_update["todos"][0]
            .get("parent")
            .is_some_and(|value| !value.is_null())
    );

    let resumed = wire
        .result("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(resumed["session_id"], sid);
    assert_eq!(resumed["todo_state"], todo_update);
    assert_eq!(resumed["todo_state"]["todos"].as_array().unwrap().len(), 2);

    // `session.stats` exposes the same effective context length the message carries.
    let stats = wire
        .result("session.stats", json!({"session_id": sid}))
        .await;
    assert_eq!(stats["context_length"], complete["context_length"]);
    assert_eq!(stats["context_estimated"], true);
}
