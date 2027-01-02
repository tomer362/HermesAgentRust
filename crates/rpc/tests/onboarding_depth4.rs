//! Depth slice 4 RPC coverage: `onboarding.start` submits the hidden opening turn through the
//! prompt FIFO (with a deterministic submission id) and `session.delete` ends the chat's onboarding
//! run through the shared delete hook.

use std::path::PathBuf;
use std::time::Duration;

use hermes_rpc::RpcServer;
use hermes_tools::setup_beat::{self, Facts};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

struct Wire {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: u64,
    events: Vec<Value>,
}

impl Wire {
    async fn connect(server: RpcServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(512 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        tokio::spawn(async move {
            let _ = hermes_rpc::transport::serve_stdio(server, server_read, server_write).await;
        });
        let (client_read, client_write) = tokio::io::split(client_io);
        let mut wire = Self {
            reader: BufReader::new(client_read),
            writer: client_write,
            next_id: 1,
            events: Vec::new(),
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
            self.events.push(frame);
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

    async fn wait_completion(&mut self) -> Value {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(index) = self.events.iter().position(|frame| {
                frame.get("method").and_then(Value::as_str) == Some("event")
                    && frame["params"]["type"] == "message.complete"
            }) {
                let frame = self.events.remove(index);
                return frame["params"]["payload"].clone();
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for message.complete"
            );
            let mut line = String::new();
            let read = tokio::time::timeout(remaining, self.reader.read_line(&mut line))
                .await
                .expect("timed out waiting for message.complete")
                .expect("read frame");
            assert!(read > 0, "server closed before completion");
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let frame: Value = serde_json::from_str(line).expect("valid frame json");
            if frame.get("method").and_then(Value::as_str) == Some("event")
                && frame["params"]["type"] == "message.complete"
            {
                return frame["params"]["payload"].clone();
            }
            self.events.push(frame);
        }
    }
}

fn profile_dir(dir: &tempfile::TempDir) -> PathBuf {
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn facts() -> Facts {
    Facts {
        locale: Some("en".to_owned()),
        ..Facts::default()
    }
}

#[tokio::test]
async fn onboarding_start_submits_hidden_opening_turn_and_delete_ends_run() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: fixture-model\n",
    )
    .unwrap();
    let fixture = root.join("fixture.json");
    std::fs::write(
        &fixture,
        r#"[{"reply": {"type": "text", "chunks": ["Hello from onboarding"]}}]"#,
    )
    .unwrap();
    let mut wire = Wire::connect(RpcServer::with_fixture(root.clone(), fixture)).await;
    let started = wire
        .result("onboarding.start", json!({"locale": "en"}))
        .await;
    let session_id = started["stored_session_id"].as_str().unwrap().to_owned();
    let run_id = started["run_id"].as_str().unwrap().to_owned();
    let opening = started["opening_prompt"].as_str().unwrap().to_owned();
    assert!(opening.contains("first time opening the Hermes desktop app"));
    let completion = wire.wait_completion().await;
    assert_eq!(completion["text"], "Hello from onboarding");
    let admission_id = format!("onboarding-opening:{run_id}");
    let receipt = wire
        .result(
            "prompt.receipt",
            json!({"session_id": session_id, "admission_id": admission_id}),
        )
        .await;
    assert_eq!(receipt["status"], "terminal", "{receipt}");
    assert_eq!(receipt["outcome"], "completed", "{receipt}");
    let history = wire
        .result("session.history", json!({"session_id": session_id}))
        .await;
    let messages = history["messages"].as_array().unwrap();
    assert!(
        messages.iter().any(|message| message["text"]
            .as_str()
            .is_some_and(|text| text.contains("first time opening the Hermes desktop app"))),
        "{messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message["text"] == "Hello from onboarding"),
        "{messages:?}"
    );

    // A second start resumes the same chat and does not submit a duplicate opening turn.
    let resumed = wire
        .result("onboarding.start", json!({"locale": "en"}))
        .await;
    assert_eq!(resumed["stored_session_id"], session_id);
    assert_eq!(resumed["resumed"], true);

    // Deleting the chat closes its run through the shared delete hook.
    wire.result("session.close", json!({"session_id": session_id}))
        .await;
    let deleted = wire
        .result("session.delete", json!({"session_id": session_id}))
        .await;
    assert_eq!(deleted["deleted"], session_id);
    assert!(!profile_has_session(&root, &session_id));
    let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config.contains("run: false"), "{config}");
    assert!(config.contains("profile_build_offered: true"), "{config}");
    let state = wire.result("onboarding.state", json!({})).await;
    assert_eq!(state["session_id"], Value::Null);
}

fn profile_has_session(profile: &std::path::Path, session_id: &str) -> bool {
    hermes_sqlite::session_metadata_exists(profile, session_id).unwrap_or(false)
}

#[tokio::test]
async fn session_delete_on_non_onboarding_chat_is_a_noop_for_records() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let mut wire = Wire::connect(RpcServer::with_profile_backend(root.clone())).await;
    hermes_sqlite::create_session_api(
        &root,
        hermes_sqlite::NewSession {
            id: Some("plain-chat".to_owned()),
            source: "tui".to_owned(),
            ..hermes_sqlite::NewSession::default()
        },
    )
    .unwrap();
    let deleted = wire
        .result("session.delete", json!({"session_id": "plain-chat"}))
        .await;
    assert_eq!(deleted["deleted"], "plain-chat");
    assert!(!root.join("config.yaml").exists());
    assert!(setup_beat::load_record(&root, "plain-chat").is_none());
    // A separate session with an active record keeps the install flag until it is deleted.
    hermes_sqlite::create_session_api(
        &root,
        hermes_sqlite::NewSession {
            id: Some("onboard-chat".to_owned()),
            source: "desktop".to_owned(),
            ..hermes_sqlite::NewSession::default()
        },
    )
    .unwrap();
    setup_beat::start_onboarding(&root, "onboard-chat", facts()).unwrap();
    assert!(setup_beat::active_record(&root).is_some());
    wire.result("session.delete", json!({"session_id": "onboard-chat"}))
        .await;
    assert!(setup_beat::active_record(&root).is_none());
}
