#![forbid(unsafe_code)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_acp::runner::{AcpRunner, AcpTurnRequest};
use hermes_acp::{AcpServer, AcpServerConfig, serve_stdio};
use hermes_contracts::{Message, SessionId, TokenUsage, TurnEvent};
use hermes_rpc::backend::{
    CompressOutcome, CompressRunRequest, RouteInfo, TurnFailure, TurnOutcome,
};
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

    async fn read_frame(&mut self) -> Value {
        loop {
            let mut line = String::new();
            let read =
                tokio::time::timeout(Duration::from_secs(5), self.reader.read_line(&mut line))
                    .await
                    .expect("timed out waiting for frame")
                    .expect("read frame");
            assert!(read > 0, "server closed before frame");
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            return serde_json::from_str(text).expect("valid frame json");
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
            let frame = self.read_frame().await;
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

    async fn read_update(&mut self, kind: &str) -> Value {
        for _ in 0..8 {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some("session/update")
                && frame
                    .pointer("/params/update/sessionUpdate")
                    .and_then(Value::as_str)
                    == Some(kind)
            {
                return frame;
            }
        }
        panic!("no {kind} update received");
    }
}

struct ScriptedRunner {
    seen: Arc<Mutex<Vec<AcpTurnRequest>>>,
    rotate_to: Option<&'static str>,
}

impl ScriptedRunner {
    fn new(seen: Arc<Mutex<Vec<AcpTurnRequest>>>) -> Self {
        Self {
            seen,
            rotate_to: None,
        }
    }
}

#[async_trait]
impl AcpRunner for ScriptedRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "gpt-6.1-sol".to_owned(),
            provider: "openai".to_owned(),
        }
    }

    async fn run(
        &self,
        request: AcpTurnRequest,
        events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        self.seen.lock().unwrap().push(request);
        if let Some(head) = self.rotate_to {
            let head: SessionId = head.parse().unwrap();
            let _ = events
                .send(TurnEvent::Committed {
                    session_id: head,
                    response: "ok".to_owned(),
                })
                .await;
        }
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
            model: "gpt-6.1-sol".to_owned(),
            provider: "openai".to_owned(),
            transcript: None,
        })
    }

    async fn compress(&self, _request: CompressRunRequest) -> Result<CompressOutcome, String> {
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

fn profile_with_context(dir: &std::path::Path) -> std::path::PathBuf {
    let profile = dir.join("profile");
    let workspace = dir.join("workspace");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: gpt-6.1-sol\n  provider: openai\n  context_length: 100000\nagent:\n  service_tier: fast\n",
    )
    .unwrap();
    profile
}

#[tokio::test]
async fn attach_and_compress_reset_emit_context_usage_and_service_tier_flows_to_runner() {
    let dir = tempfile::tempdir().unwrap();
    let profile = profile_with_context(dir.path());
    let workspace = dir.path().join("workspace");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let server = AcpServer::new(
        Arc::new(ScriptedRunner::new(Arc::clone(&seen))),
        AcpServerConfig::default().with_profile_root(profile.clone()),
    );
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
    let tier = created["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["id"] == "service_tier")
        .unwrap();
    assert_eq!(tier["currentValue"], "fast");

    // Post-attach indicator is emitted after the session reply with the profile context window.
    let attach_usage = wire.read_update("usage_update").await;
    assert_eq!(
        attach_usage.pointer("/params/update/size"),
        Some(&json!(100000))
    );
    assert_eq!(attach_usage.pointer("/params/update/used"), Some(&json!(0)));

    let (prompted, _) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "hello"}]}),
        )
        .await;
    assert_eq!(prompted["result"]["stopReason"], "end_turn", "{prompted}");
    assert_eq!(seen.lock().unwrap().last().unwrap().service_tier, None);

    let (invalid, _) = wire
        .request(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "service_tier", "value": "ufast"}),
        )
        .await;
    assert_eq!(invalid["error"]["code"], -32602, "{invalid}");
}

#[tokio::test]
async fn service_tier_pick_and_usage_updates_survive_compress_reset_and_reload() {
    let dir = tempfile::tempdir().unwrap();
    let profile = profile_with_context(dir.path());
    let workspace = dir.path().join("workspace");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let server = AcpServer::new(
        Arc::new(ScriptedRunner::new(Arc::clone(&seen))),
        AcpServerConfig::default().with_profile_root(profile.clone()),
    );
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
    hermes_sqlite::create_session_api(
        &profile,
        hermes_sqlite::NewSession {
            id: Some(session_id.clone()),
            source: "acp".to_owned(),
            ..hermes_sqlite::NewSession::default()
        },
    )
    .unwrap();
    let _ = wire.read_update("usage_update").await;

    let (prompted, frames) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "hello"}]}),
        )
        .await;
    assert_eq!(prompted["result"]["stopReason"], "end_turn", "{prompted}");
    let prompt_usage = frames
        .iter()
        .filter_map(|frame| frame.pointer("/params/update"))
        .rfind(|update| update["sessionUpdate"] == "usage_update")
        .expect("prompt usage_update");
    assert_eq!(prompt_usage["size"], 100000);
    assert_eq!(prompt_usage["used"], 150);

    let chosen = wire
        .result(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "service_tier", "value": "fast"}),
        )
        .await;
    assert_eq!(
        chosen["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == "service_tier")
            .unwrap()["currentValue"],
        "fast"
    );
    let (second, _) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "again"}]}),
        )
        .await;
    assert_eq!(second["result"]["stopReason"], "end_turn", "{second}");
    assert_eq!(
        seen.lock().unwrap().last().unwrap().service_tier.as_deref(),
        Some("fast")
    );
    let stored = hermes_sqlite::session_model_config(&profile, &session_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored["acp"]["config"]["service_tier"], "fast");

    // `/compress` refreshes the context indicator from the replaced transcript.
    let (compressed, compress_frames) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "/compress"}]}),
        )
        .await;
    assert_eq!(
        compressed["result"]["stopReason"], "end_turn",
        "{compressed}"
    );
    let compressed_usage = compress_frames
        .iter()
        .filter_map(|frame| frame.pointer("/params/update"))
        .rfind(|update| update["sessionUpdate"] == "usage_update")
        .expect("compress usage_update");
    assert_eq!(compressed_usage["size"], 100000);
    // estimate([User("summary")]) = ceil(7 / 4) + 4 = 6
    assert_eq!(compressed_usage["used"], 6);

    // `/reset` clears the transcript and reports zero occupancy.
    let (reset, reset_frames) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "/reset"}]}),
        )
        .await;
    assert_eq!(reset["result"]["stopReason"], "end_turn", "{reset}");
    let reset_usage = reset_frames
        .iter()
        .filter_map(|frame| frame.pointer("/params/update"))
        .rfind(|update| update["sessionUpdate"] == "usage_update")
        .expect("reset usage_update");
    assert_eq!(reset_usage["used"], 0);

    // A fresh server restores the persisted service-tier pick and attach-time indicators.
    drop(wire);
    let seen_after = Arc::new(Mutex::new(Vec::new()));
    let server = AcpServer::new(
        Arc::new(ScriptedRunner::new(Arc::clone(&seen_after))),
        AcpServerConfig::default().with_profile_root(profile.clone()),
    );
    let mut wire = Wire::connect(server).await;
    wire.result("initialize", json!({"protocolVersion": 1}))
        .await;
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
    let tier = loaded["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["id"] == "service_tier")
        .unwrap();
    assert_eq!(tier["currentValue"], "fast");
    let _ = wire.read_update("usage_update").await;
    let (prompted, _) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "resumed"}]}),
        )
        .await;
    assert_eq!(prompted["result"]["stopReason"], "end_turn", "{prompted}");
    assert_eq!(
        seen_after
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .service_tier
            .as_deref(),
        Some("fast")
    );
}

#[tokio::test]
async fn provenance_walks_compression_chain_and_emits_rotation_update() {
    let dir = tempfile::tempdir().unwrap();
    let profile = profile_with_context(dir.path());
    let workspace = dir.path().join("workspace");
    for (id, parent) in [
        ("root-1", None),
        ("mid-1", Some("root-1")),
        ("head-1", Some("mid-1")),
    ] {
        hermes_sqlite::create_session_api(
            &profile,
            hermes_sqlite::NewSession {
                id: Some(id.to_owned()),
                source: "acp".to_owned(),
                parent_session_id: parent.map(str::to_owned),
                ..hermes_sqlite::NewSession::default()
            },
        )
        .unwrap();
    }
    hermes_sqlite::patch_session_api(
        &profile,
        "root-1",
        hermes_sqlite::SessionPatch {
            end_reason: Some("compression".to_owned()),
            ..hermes_sqlite::SessionPatch::default()
        },
    )
    .unwrap();
    hermes_sqlite::patch_session_api(
        &profile,
        "mid-1",
        hermes_sqlite::SessionPatch {
            end_reason: Some("compression".to_owned()),
            ..hermes_sqlite::SessionPatch::default()
        },
    )
    .unwrap();

    let seen = Arc::new(Mutex::new(Vec::new()));
    let server = AcpServer::new(
        Arc::new(ScriptedRunner {
            seen: Arc::clone(&seen),
            rotate_to: Some("rotated-head"),
        }),
        AcpServerConfig::default().with_profile_root(profile.clone()),
    );
    let mut wire = Wire::connect(server).await;
    wire.result("initialize", json!({"protocolVersion": 1}))
        .await;
    let loaded = wire
        .result(
            "session/load",
            json!({
                "cwd": workspace.to_string_lossy(),
                "sessionId": "head-1",
                "mcpServers": []
            }),
        )
        .await;
    let provenance = &loaded["_meta"]["hermes"]["sessionProvenance"];
    assert_eq!(provenance["acpSessionId"], "head-1");
    assert_eq!(provenance["currentHermesSessionId"], "head-1");
    assert_eq!(provenance["rootHermesSessionId"], "root-1");
    assert_eq!(provenance["parentHermesSessionId"], "mid-1");
    assert_eq!(provenance["sessionKind"], "continuation");
    assert_eq!(provenance["compressionDepth"], 2);

    let (prompted, frames) = wire
        .request(
            "session/prompt",
            json!({"sessionId": "head-1", "prompt": [{"type": "text", "text": "hello"}]}),
        )
        .await;
    assert_eq!(prompted["result"]["stopReason"], "end_turn", "{prompted}");
    let rotation = frames
        .iter()
        .filter_map(|frame| frame.pointer("/params/update"))
        .find(|update| update["sessionUpdate"] == "session_info_update")
        .expect("rotation session_info_update");
    let rotated = &rotation["_meta"]["hermes"]["sessionProvenance"];
    assert_eq!(rotated["currentHermesSessionId"], "rotated-head");
    assert_eq!(rotated["previousHermesSessionId"], "head-1");
    assert_eq!(rotated["reason"], "compression");
    assert_eq!(rotated["creatorKind"], "compression");
    assert_eq!(rotated["rootHermesSessionId"], "rotated-head");
    assert_eq!(rotated["sessionKind"], "root");
}
