#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_acp::runner::{AcpRunner, AcpTurnRequest};
use hermes_acp::{AcpServer, AcpServerConfig, serve_stdio};
use hermes_contracts::{TokenUsage, TurnEvent};
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome};
use hermes_tools::clarify::{ClarifyQuestion, ClarifyReply};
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

    async fn read_frame(&mut self) -> Value {
        loop {
            let mut line = String::new();
            let read =
                tokio::time::timeout(Duration::from_secs(5), self.reader.read_line(&mut line))
                    .await
                    .expect("timed out waiting for frame")
                    .expect("read frame");
            assert!(read > 0, "closed before frame");
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            return serde_json::from_str(text).unwrap();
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

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        let (frame, _) = self.until_response(id).await;
        assert!(frame.get("error").is_none(), "{method} failed: {frame}");
        frame["result"].clone()
    }

    async fn close(mut self) -> std::io::Result<()> {
        let _ = self.writer.shutdown().await;
        drop(self.writer);
        drop(self.reader);
        match tokio::time::timeout(Duration::from_secs(5), &mut self.task).await {
            Ok(result) => result.unwrap_or_else(|error| Err(std::io::Error::other(error))),
            Err(_) => Err(std::io::Error::other("timed out waiting for ACP server")),
        }
    }
}

struct ClarifyRunner {
    replies: Arc<Mutex<Vec<ClarifyReply>>>,
}

#[async_trait]
impl AcpRunner for ClarifyRunner {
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
        let prompts = request.prompts.expect("prompt bridge");
        let questions = vec![ClarifyQuestion {
            qid: "q0".to_owned(),
            question: "Pick one".to_owned(),
            choices: Some(vec!["Alpha (Recommended)".to_owned(), "Beta".to_owned()]),
            choices_offered: Some(vec!["Alpha".to_owned(), "Beta".to_owned()]),
            multi_select: false,
        }];
        let reply = prompts
            .clarify(&questions, Some(Duration::from_secs(5)))
            .await;
        self.replies.lock().unwrap().push(reply);
        Ok(TurnOutcome {
            response: "done".to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

fn new_server() -> (AcpServer, Arc<Mutex<Vec<ClarifyReply>>>) {
    let replies = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(ClarifyRunner {
        replies: Arc::clone(&replies),
    });
    (AcpServer::new(runner, AcpServerConfig::default()), replies)
}

#[tokio::test]
async fn form_elicitation_capability_routes_clarify_to_elicitation_create() {
    let workspace = tempfile::tempdir().unwrap();
    let (server, replies) = new_server();
    let mut wire = Wire::connect(server.clone()).await;
    let init = wire
        .result(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {"elicitation": {"form": {}}},
                "clientInfo": {"name": "form-editor"}
            }),
        )
        .await;
    assert_eq!(init["protocolVersion"], 1);
    assert!(server.client_supports_elicitation());
    let created = wire
        .result(
            "session/new",
            json!({"cwd": workspace.path().to_string_lossy(), "mcpServers": []}),
        )
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_owned();

    let prompt_id = wire
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "ask"}]}),
        )
        .await;
    let request = loop {
        let frame = wire.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("elicitation/create") {
            break frame;
        }
    };
    assert_eq!(request["params"]["sessionId"], session_id);
    assert_eq!(request["params"]["mode"], "form");
    assert_eq!(request["params"]["message"], "Pick one");
    assert_eq!(
        request["params"]["requestedSchema"]["properties"]["answer"]["enum"],
        json!(["Alpha", "Beta"])
    );
    wire.write_frame(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"action": "accept", "content": {"answer": "Alpha"}}
    }))
    .await;
    let (response, _) = wire.until_response(prompt_id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    {
        let replies = replies.lock().unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(replies[0].outcome, "submitted");
        assert_eq!(replies[0].answers["q0"].as_deref(), Some("Alpha"));
    }
    assert!(wire.close().await.is_ok());
}

#[tokio::test]
async fn clients_without_form_capability_keep_permission_card_clarify_fallback() {
    let workspace = tempfile::tempdir().unwrap();
    let (server, replies) = new_server();
    let mut wire = Wire::connect(server).await;
    wire.result(
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )
    .await;
    let created = wire
        .result(
            "session/new",
            json!({"cwd": workspace.path().to_string_lossy(), "mcpServers": []}),
        )
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let prompt_id = wire
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "ask"}]}),
        )
        .await;
    let request = loop {
        let frame = wire.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            break frame;
        }
    };
    let options: Vec<&str> = request["params"]["options"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|option| option["optionId"].as_str())
        .collect();
    assert_eq!(options, vec!["choice-0", "choice-1", "skip"]);
    wire.write_frame(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"outcome": {"outcome": "selected", "optionId": "choice-1"}}
    }))
    .await;
    let (response, _) = wire.until_response(prompt_id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn");
    {
        let replies = replies.lock().unwrap();
        assert_eq!(replies[0].outcome, "submitted");
        assert_eq!(replies[0].answers["q0"].as_deref(), Some("Beta"));
    }
    assert!(wire.close().await.is_ok());
}
