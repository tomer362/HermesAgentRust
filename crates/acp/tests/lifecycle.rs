#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_acp::runner::{AcpRunner, AcpTurnRequest};
use hermes_acp::{AcpServer, AcpServerConfig, serve_stdio};
use hermes_contracts::{TokenUsage, TurnEvent};
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome};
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

    async fn request(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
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
        let mut seen = Vec::new();
        loop {
            let mut line = String::new();
            let read =
                tokio::time::timeout(Duration::from_secs(5), self.reader.read_line(&mut line))
                    .await
                    .expect("timed out waiting for frame")
                    .expect("read frame");
            assert!(read > 0, "closed before response");
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            let frame: Value = serde_json::from_str(text).unwrap();
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return (frame, seen);
            }
            seen.push(frame);
        }
    }

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let (frame, _) = self.request(method, params).await;
        assert!(frame.get("error").is_none(), "{method} failed: {frame}");
        frame["result"].clone()
    }

    async fn prompt(&mut self, session_id: &str, text: &str) -> (Value, Vec<Value>) {
        self.request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": text}]}),
        )
        .await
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

#[derive(Default)]
struct RecordingRunner {
    hooks: Mutex<Vec<(String, Value)>>,
    requests: Mutex<Vec<AcpTurnRequest>>,
}

impl RecordingRunner {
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
impl AcpRunner for RecordingRunner {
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
        self.requests.lock().unwrap().push(request);
        let _ = events
            .send(TurnEvent::Text {
                delta: "ok".to_owned(),
            })
            .await;
        Ok(TurnOutcome {
            response: "ok".to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }

    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        self.hooks.lock().unwrap().push((name.to_owned(), payload));
        if name == "on_session_finalize" {
            vec![json!({"message": "bye"})]
        } else {
            Vec::new()
        }
    }
}

#[tokio::test]
async fn plugin_lifecycle_hooks_and_mcp_pass_through_cover_session_methods() {
    let workspace = tempfile::tempdir().unwrap();
    let runner = Arc::new(RecordingRunner::default());
    let server = AcpServer::new(runner.clone(), AcpServerConfig::default());
    let mut wire = Wire::connect(server.clone()).await;

    let init = wire
        .result(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {
                    "fs": {"readTextFile": true, "writeTextFile": true},
                    "terminal": true,
                    "elicitation": {"form": {}}
                },
                "clientInfo": {"name": "depth-test"}
            }),
        )
        .await;
    assert_eq!(init["protocolVersion"], 1);
    assert!(server.client_terminal_capability());
    assert!(server.client_supports_elicitation());
    assert_eq!(server.client_fs_capabilities(), (true, true));

    let spec = json!([{
        "type": "stdio",
        "name": "fs",
        "command": "npx",
        "args": ["-y", "server"],
        "env": [{"name": "TOKEN", "value": "super-secret"}]
    }]);
    let created = wire
        .result(
            "session/new",
            json!({"cwd": workspace.path().to_string_lossy(), "mcpServers": spec}),
        )
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    assert!(!created.to_string().contains("super-secret"));
    assert_eq!(
        created["_meta"]["hermes"]["editorMcp"]["servers"],
        json!(["fs"])
    );

    let (prompted, _) = wire.prompt(&session_id, "hello").await;
    assert_eq!(prompted["result"]["stopReason"], "end_turn");
    {
        let requests = runner.requests.lock().unwrap();
        assert_eq!(requests.len(), 1);
        let request = &requests[0];
        assert_eq!(request.mcp_servers.len(), 1);
        let mcp = &request.mcp_servers[0];
        assert_eq!(mcp.name, "fs");
        assert_eq!(mcp.transport, "stdio");
        assert_eq!(mcp.args, vec!["-y", "server"]);
        assert_eq!(mcp.to_config_entry()["env"]["TOKEN"], json!("super-secret"));
        assert!(!format!("{mcp:?}").contains("super-secret"));
        assert!(!format!("{:?}", request.mcp_servers).contains("super-secret"));
    }

    // Local slash commands fire pre_command with the ACP surface metadata.
    let (status, _) = wire.prompt(&session_id, "/status").await;
    assert_eq!(status["result"]["stopReason"], "end_turn");
    let commands = runner.hooks_named("pre_command");
    assert_eq!(commands.len(), 1, "{commands:?}");
    assert_eq!(commands[0]["surface"], "acp");
    assert_eq!(commands[0]["command"], "status");
    assert_eq!(commands[0]["session_key"], session_id);
    assert_eq!(commands[0]["platform"], "acp");

    let loaded = wire
        .result(
            "session/load",
            json!({
                "cwd": workspace.path().to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": []
            }),
        )
        .await;
    assert_eq!(loaded["sessionId"], session_id);
    let resumed = wire
        .result(
            "session/resume",
            json!({
                "cwd": workspace.path().to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": []
            }),
        )
        .await;
    assert_eq!(resumed["sessionId"], session_id);
    let forked = wire
        .result(
            "session/fork",
            json!({
                "cwd": workspace.path().to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": []
            }),
        )
        .await;
    let forked_id = forked["sessionId"].as_str().unwrap();
    assert!(!forked_id.is_empty() && forked_id != session_id);
    let opens = runner.hooks_named("on_session_open");
    let reasons: Vec<&str> = opens
        .iter()
        .filter_map(|payload| payload["reason"].as_str())
        .collect();
    assert!(reasons.contains(&"create"), "{opens:?}");
    assert!(reasons.contains(&"load"), "{opens:?}");
    assert!(reasons.contains(&"resume"), "{opens:?}");
    assert!(reasons.contains(&"fork"), "{opens:?}");
    assert!(opens.iter().all(|payload| payload["platform"] == "acp"));

    // Updating editor MCP swaps the runner-visible specs; secrets stay out of responses.
    let updated = wire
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
    let (prompted, _) = wire.prompt(&session_id, "next").await;
    assert_eq!(prompted["result"]["stopReason"], "end_turn");
    {
        let requests = runner.requests.lock().unwrap();
        let mcp = &requests.last().unwrap().mcp_servers;
        assert_eq!(mcp.len(), 1);
        assert_eq!(mcp[0].name, "docs");
        assert_eq!(mcp[0].transport, "http");
        assert_eq!(mcp[0].url.as_deref(), Some("https://example.test/mcp"));
    }

    // Unknown methods return the typed unsupported-method error.
    let (unknown, _) = wire.request("bogus/method", json!({})).await;
    assert_eq!(unknown["error"]["code"], -32601);
    assert_eq!(unknown["error"]["data"]["kind"], "unsupported_method");
    assert_eq!(unknown["error"]["data"]["surface"], "agent");

    let snapshot = server.relay_snapshot();
    let row = snapshot["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["session_id"] == session_id)
        .unwrap();
    assert_eq!(row["mode"], "default");
    assert_eq!(row["model"], "fake-model");
    assert_eq!(row["editor_mcp_servers"][0]["name"], "docs");
    assert!(!snapshot.to_string().contains("super-secret"));

    let result = wire.close().await;
    assert!(result.is_ok());
    let finalize = runner.hooks_named("on_session_finalize");
    assert!(!finalize.is_empty(), "{finalize:?}");
    for expected in [session_id.as_str(), forked_id] {
        assert!(
            finalize.iter().any(|payload| {
                payload["session_id"] == expected
                    && payload["platform"] == "acp"
                    && payload["reason"] == "acp_disconnect"
            }),
            "missing finalize for {expected}: {finalize:?}"
        );
    }
}
