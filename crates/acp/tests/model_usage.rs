#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_acp::model_catalog::ModelCatalogSource;
use hermes_acp::runner::{AcpRunner, AcpTurnRequest};
use hermes_acp::{AcpServer, AcpServerConfig, serve_stdio};
use hermes_contracts::{Message, TokenUsage, TurnEvent};
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

struct Wire {
    reader: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    next_id: u64,
    task: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.task.abort();
    }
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
                tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
                    .await
                    .expect("timed out waiting for frame")
                    .expect("read frame");
            assert!(read > 0, "server closed before a frame");
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            return serde_json::from_str(text).expect("valid frame json");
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

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let (frame, _) = self.request(method, params).await;
        assert!(frame.get("error").is_none(), "{method} failed: {frame}");
        frame["result"].clone()
    }

    async fn error(&mut self, method: &str, params: Value) -> Value {
        let (frame, _) = self.request(method, params).await;
        frame
            .get("error")
            .cloned()
            .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {frame}"))
    }
}

struct RecordingRunner {
    model: &'static str,
    provider: &'static str,
    seen: Arc<Mutex<Vec<AcpTurnRequest>>>,
}

#[async_trait]
impl AcpRunner for RecordingRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: self.model.to_owned(),
            provider: self.provider.to_owned(),
        }
    }

    async fn run(
        &self,
        request: AcpTurnRequest,
        events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        self.seen.lock().unwrap().push(request);
        let _ = events
            .send(TurnEvent::Text {
                delta: "ok".to_owned(),
            })
            .await;
        Ok(TurnOutcome {
            response: "ok".to_owned(),
            usage: TokenUsage {
                input_tokens: 120,
                output_tokens: 30,
                ..TokenUsage::default()
            },
            model: self.model.to_owned(),
            provider: self.provider.to_owned(),
            transcript: Some(vec![
                Message::User {
                    content: "hello world".to_owned(),
                },
                Message::Assistant {
                    content: "ok".to_owned(),
                    reasoning: Vec::new(),
                },
            ]),
        })
    }
}

struct TestCatalog {
    openai: Vec<String>,
    relay: Vec<String>,
}

impl ModelCatalogSource for TestCatalog {
    fn live_models(&self, _root: Option<&Path>, provider: &str) -> Vec<String> {
        match provider {
            "openai" => self.openai.clone(),
            "custom:relay" => self.relay.clone(),
            _ => Vec::new(),
        }
    }
}

fn server(
    profile: &Path,
    runner: Arc<RecordingRunner>,
    catalog: Option<Arc<TestCatalog>>,
) -> AcpServer {
    let mut config = AcpServerConfig::default().with_profile_root(profile.to_path_buf());
    if let Some(catalog) = catalog {
        config = config.with_model_catalog(catalog);
    }
    AcpServer::new(runner, config)
}

#[tokio::test]
async fn model_catalog_merges_live_rows_custom_providers_and_validates_switching() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "providers:\n  relay:\n    name: Relay\n    base_url: https://relay.example/v1\n    api_key: test-key\n    default_model: relay-base\n",
    )
    .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(RecordingRunner {
        model: "gpt-5.4",
        provider: "openai",
        seen: Arc::clone(&seen),
    });
    let catalog = Arc::new(TestCatalog {
        openai: vec!["gpt-live-x".to_owned(), "gpt-5.4".to_owned()],
        relay: vec!["relay-live-x".to_owned()],
    });
    let server = server(&profile, runner, Some(catalog));
    let mut wire = Wire::connect(server).await;
    wire.result("initialize", json!({"protocolVersion": 1}))
        .await;
    let created = wire
        .result(
            "session/new",
            json!({"cwd": workspace.to_string_lossy(), "mcpServers": []}),
        )
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let ids: Vec<String> = created["models"]["availableModels"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["modelId"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(ids[0], "openai:gpt-5.4");
    assert!(ids.contains(&"openai:gpt-live-x".to_owned()), "{ids:?}");
    assert!(
        ids.contains(&"custom:relay:relay-base".to_owned()),
        "{ids:?}"
    );
    assert!(
        ids.contains(&"custom:relay:relay-live-x".to_owned()),
        "{ids:?}"
    );
    assert_eq!(
        ids.iter().filter(|id| *id == "openai:gpt-5.4").count(),
        1,
        "duplicate rows must be deduped: {ids:?}"
    );

    let unknown = wire
        .error(
            "session/set_model",
            json!({"sessionId": session_id, "modelId": "notaprovider:whatever"}),
        )
        .await;
    assert_eq!(unknown["code"], -32602, "{unknown}");
    assert!(
        unknown["data"]["details"]
            .as_str()
            .unwrap()
            .contains("Unknown provider"),
        "{unknown}"
    );

    let generation = wire
        .error(
            "session/set_model",
            json!({"sessionId": session_id, "modelId": "openai:gpt-image-1"}),
        )
        .await;
    assert_eq!(generation["code"], -32602, "{generation}");

    let switched = wire
        .result(
            "session/set_model",
            json!({"sessionId": session_id, "modelId": "custom:relay:relay-base"}),
        )
        .await;
    assert_eq!(switched, json!({}));
    let loaded = wire
        .result(
            "session/load",
            json!({
                "cwd": workspace.to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": []
            }),
        )
        .await;
    assert_eq!(
        loaded["models"]["currentModelId"],
        "custom:relay:relay-base"
    );

    // The next turn receives the switched provider/model route.
    let (prompt, _) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "hi"}]}),
        )
        .await;
    assert_eq!(prompt["result"]["stopReason"], "end_turn");
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.last().unwrap().provider.as_deref(),
        Some("custom:relay")
    );
    assert_eq!(seen.last().unwrap().model.as_deref(), Some("relay-base"));
}

#[tokio::test]
async fn prompt_emits_context_window_usage_update_indicator() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: gpt-5.4\n  provider: openai\n  context_length: 100000\n",
    )
    .unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(RecordingRunner {
        model: "gpt-5.4",
        provider: "openai",
        seen,
    });
    let server = server(&profile, runner, None);
    let mut wire = Wire::connect(server).await;
    wire.result("initialize", json!({"protocolVersion": 1}))
        .await;
    let created = wire
        .result(
            "session/new",
            json!({"cwd": workspace.to_string_lossy(), "mcpServers": []}),
        )
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    let (response, frames) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "hello"}]}),
        )
        .await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    let usage = frames
        .iter()
        .filter_map(|frame| frame.pointer("/params/update"))
        .rfind(|update| update["sessionUpdate"] == "usage_update")
        .expect("usage_update notification");
    assert_eq!(usage["size"], 100000);
    assert_eq!(usage["used"], 150);
    assert_eq!(response["result"]["usage"]["totalTokens"], 150);
}
