#![forbid(unsafe_code)]

use std::time::Duration;

use hermes_acp::{AcpServer, serve_stdio};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::io::{ReadHalf, WriteHalf};

struct Wire {
    reader: BufReader<ReadHalf<tokio::io::DuplexStream>>,
    writer: WriteHalf<tokio::io::DuplexStream>,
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
                tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
                    .await
                    .expect("timed out waiting for frame")
                    .expect("read frame");
            assert!(read > 0, "server closed before a response");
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
}

fn text_chunks(frames: &[Value], kind: &str) -> String {
    let mut out = String::new();
    for frame in frames {
        if frame.get("method").and_then(Value::as_str) == Some("session/update")
            && frame
                .pointer("/params/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some(kind)
            && let Some(text) = frame
                .pointer("/params/update/content/text")
                .and_then(Value::as_str)
        {
            out.push_str(text);
        }
    }
    out
}

#[tokio::test]
async fn native_fixture_turn_streams_and_persisted_history_replays_on_load() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    let fixture = profile.join("fixture.json");
    std::fs::write(
        &fixture,
        r#"[{"expected_messages": [{"role": "user", "content": "hello"}], "reply": {"type": "text", "chunks": ["Hello ", "world"]}}]"#,
    )
    .unwrap();

    let server = AcpServer::with_fixture(profile.clone(), fixture.clone());
    let (mut wire, task) = Wire::connect(server).await;
    let (init, _) = wire
        .request(
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "fake-editor", "version": "1.0"},
            }),
        )
        .await;
    assert_eq!(init["result"]["protocolVersion"], 1);
    let (created, _) = wire
        .request(
            "session/new",
            json!({"cwd": workspace.to_string_lossy(), "mcpServers": []}),
        )
        .await;
    let session_id = created["result"]["sessionId"].as_str().unwrap().to_owned();
    let (prompted, frames) = wire
        .request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "hello"}],
            }),
        )
        .await;
    assert!(prompted.get("error").is_none(), "{prompted}");
    assert_eq!(prompted["result"]["stopReason"], "end_turn");
    assert_eq!(text_chunks(&frames, "agent_message_chunk"), "Hello world");

    let stored = hermes_sqlite::session_history_messages(&profile, &session_id).unwrap();
    assert!(!stored.is_empty());
    let api = hermes_sqlite::get_session_api(&profile, &session_id)
        .unwrap()
        .expect("persisted session row");
    assert_eq!(api.source.as_deref(), Some("acp"));

    drop(wire);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("server task finished")
        .unwrap()
        .unwrap();
    let ended = hermes_sqlite::get_session_api(&profile, &session_id)
        .unwrap()
        .unwrap();
    assert_eq!(ended.end_reason.as_deref(), Some("acp_disconnect"));

    // A fresh server/process-level server restores the persisted session and replays its transcript
    // before the load response.
    let server = AcpServer::with_fixture(profile.clone(), fixture);
    let (mut wire, task) = Wire::connect(server).await;
    wire.request(
        "initialize",
        json!({"protocolVersion": 1, "clientCapabilities": {}}),
    )
    .await;
    let (loaded, frames) = wire
        .request(
            "session/load",
            json!({
                "cwd": workspace.to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": [],
            }),
        )
        .await;
    assert!(loaded.get("error").is_none(), "{loaded}");
    assert_eq!(loaded["result"]["sessionId"], session_id);
    let reopened = hermes_sqlite::get_session_api(&profile, &session_id)
        .unwrap()
        .unwrap();
    assert_eq!(reopened.ended_at, None);
    assert_eq!(reopened.end_reason, None);
    assert_eq!(text_chunks(&frames, "user_message_chunk"), "hello");
    assert_eq!(text_chunks(&frames, "agent_message_chunk"), "Hello world");

    // Persisted session inventory includes it.
    let (listed, _) = wire
        .request("session/list", json!({"cwd": workspace.to_string_lossy()}))
        .await;
    assert!(
        listed["result"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["sessionId"] == session_id)
    );

    drop(wire);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}
