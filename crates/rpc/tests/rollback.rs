#![forbid(unsafe_code)]

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use hermes_rpc::RpcServer;
use hermes_rpc::transport::serve_stdio;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Wire {
    reader: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
    next_id: u64,
}

impl Wire {
    async fn connect(server: RpcServer) -> Self {
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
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
}

fn git_available() -> bool {
    Command::new("git")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn profile_root(dir: &Path, fixture: &Path) -> std::path::PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(
        dir.join("config.yaml"),
        "model:\n  default: fixture\n  provider: fixture\ncheckpoints:\n  enabled: true\n",
    )
    .unwrap();
    std::fs::write(
        fixture,
        r#"[{"reply": {"type": "text", "chunks": ["ok"]}}]"#,
    )
    .unwrap();
    dir.to_path_buf()
}

#[tokio::test]
async fn rollback_rpc_lists_diffs_and_restores_with_hand_edit_semantics() {
    if !git_available() {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let root = profile_root(
        &temp.path().join("profile"),
        &temp.path().join("fixture.json"),
    );
    let project = temp.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("app.js"), "hello\n").unwrap();
    let server = RpcServer::with_fixture(root.clone(), temp.path().join("fixture.json"));
    let mut wire = Wire::connect(server).await;
    let created = wire
        .result(
            "session.create",
            json!({"cwd": project.to_string_lossy(), "source": "tui"}),
        )
        .await;
    let session_id = created["session_id"].as_str().unwrap().to_owned();
    let manager = hermes_tools::checkpoints::CheckpointManager::from_profile(
        &root,
        hermes_tools::checkpoints::CheckpointSettings {
            enabled: true,
            ..hermes_tools::checkpoints::CheckpointSettings::default()
        },
        Some(&session_id),
    );
    manager.begin_turn();
    assert!(manager.ensure_checkpoint(&project.to_string_lossy(), "before write"));
    let checkpoint = manager.list_checkpoints(&project.to_string_lossy())[0]
        .hash
        .clone();
    // Hermes wrote app.js; the ledger records its content hash.
    std::fs::write(project.join("app.js"), "v1\n").unwrap();
    manager.record_agent_write(&project.join("app.js"));
    let listed = wire
        .result("rollback.list", json!({"session_id": session_id}))
        .await;
    assert_eq!(listed["enabled"], true, "{listed}");
    assert_eq!(listed["checkpoints"][0]["hash"], checkpoint);
    assert_eq!(listed["checkpoints"][0]["message"], "before write");
    let diff = wire
        .result(
            "rollback.diff",
            json!({"session_id": session_id, "hash": checkpoint}),
        )
        .await;
    assert_eq!(diff["success"], true, "{diff}");
    assert!(
        diff["diff"].as_str().unwrap_or_default().contains("v1"),
        "{diff}"
    );
    // A user hand-edit is kept by default; `all: true` overrides it.
    std::fs::write(project.join("app.js"), "hand\n").unwrap();
    let safe = wire
        .result(
            "rollback.restore",
            json!({"session_id": session_id, "hash": checkpoint}),
        )
        .await;
    assert_eq!(safe["success"], true, "{safe}");
    assert_eq!(safe["skipped_user_edits"], json!(["app.js"]), "{safe}");
    assert_eq!(
        std::fs::read_to_string(project.join("app.js")).unwrap(),
        "hand\n"
    );
    let invalid = wire
        .request(
            "rollback.restore",
            json!({"session_id": session_id, "hash": checkpoint, "all": "yes"}),
        )
        .await;
    assert_eq!(
        invalid["error"]["data"]["field"], "all",
        "invalid all must be refused: {invalid}"
    );
    let restored = wire
        .result(
            "rollback.restore",
            json!({"session_id": session_id, "hash": checkpoint, "all": true}),
        )
        .await;
    assert_eq!(restored["success"], true, "{restored}");
    assert_eq!(
        std::fs::read_to_string(project.join("app.js")).unwrap(),
        "hello\n"
    );
    let slash = wire
        .result(
            "slash.exec",
            json!({"session_id": session_id, "command": "/rollback"}),
        )
        .await;
    assert!(
        slash["output"]
            .as_str()
            .unwrap_or_default()
            .contains("Checkpoints for"),
        "{slash}"
    );
}
