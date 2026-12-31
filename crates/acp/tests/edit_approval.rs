#![forbid(unsafe_code)]

use std::time::Duration;

use hermes_acp::{AcpServer, serve_stdio};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

struct Wire {
    reader: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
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

    async fn respond(&mut self, id: Value, result: Value) {
        self.write_frame(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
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

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params).await;
        let (frame, _) = self.until_response(id).await;
        assert!(frame.get("error").is_none(), "{method} failed: {frame}");
        frame["result"].clone()
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    profile: std::path::PathBuf,
    workspace: std::path::PathBuf,
    server: AcpServer,
}

fn fixture_with_write(path: &str, content: &str) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    let fixture = profile.join("fixture.json");
    std::fs::write(
        &fixture,
        json!([
            {"reply": {"type": "tool_calls", "calls": [{
                "id": "edit-1",
                "name": "write_file",
                "arguments": {"path": path, "content": content}
            }]}},
            {"reply": {"type": "text", "chunks": ["done"]}}
        ])
        .to_string(),
    )
    .unwrap();
    let server = AcpServer::with_fixture(profile.clone(), fixture);
    Fixture {
        _dir: dir,
        profile,
        workspace,
        server,
    }
}

async fn start(fixture: &Fixture) -> (Wire, String, tokio::task::JoinHandle<std::io::Result<()>>) {
    let (mut wire, task) = Wire::connect(fixture.server.clone()).await;
    wire.result("initialize", json!({"protocolVersion": 1}))
        .await;
    let created = wire
        .result(
            "session/new",
            json!({"cwd": fixture.workspace.to_string_lossy(), "mcpServers": []}),
        )
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_owned();
    (wire, session_id, task)
}

#[tokio::test]
async fn default_mode_requests_edit_permission_with_diff_and_allows_once() {
    let fixture = fixture_with_write("demo.txt", "new\n");
    let (mut wire, session_id, task) = start(&fixture).await;
    let prompt_id = wire
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "write demo"}]}),
        )
        .await;
    let permission = loop {
        let frame = wire.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            break frame;
        }
    };
    let params = &permission["params"];
    let tool_call = &params["toolCall"];
    assert_eq!(tool_call["kind"], "edit");
    assert_eq!(tool_call["status"], "pending");
    assert!(
        tool_call["title"]
            .as_str()
            .unwrap()
            .starts_with("Approve edit:"),
        "{tool_call}"
    );
    let diff = &tool_call["content"][0];
    assert_eq!(diff["type"], "diff");
    assert!(diff["path"].as_str().unwrap().ends_with("demo.txt"));
    assert_eq!(diff["newText"], "new\n");
    assert_eq!(tool_call["rawInput"]["tool"], "write_file");
    assert_eq!(
        tool_call["rawInput"]["arguments"]["path"].as_str(),
        Some("demo.txt")
    );
    let options: Vec<(&str, &str, &str)> = params["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|option| {
            (
                option["optionId"].as_str().unwrap(),
                option["kind"].as_str().unwrap(),
                option["name"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        options,
        vec![
            ("allow_once", "allow_once", "Allow edit"),
            ("deny", "reject_once", "Deny")
        ]
    );
    wire.respond(
        permission["id"].clone(),
        json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}}),
    )
    .await;
    let (response, frames) = wire.until_response(prompt_id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("demo.txt")).unwrap(),
        "new\n"
    );
    let closed = frames
        .iter()
        .filter(|frame| frame.get("method").and_then(Value::as_str) == Some("session/update"))
        .filter_map(|frame| frame.pointer("/params/update"))
        .find(|update| {
            update["sessionUpdate"] == "tool_call_update"
                && update["toolCallId"] == tool_call["toolCallId"]
        })
        .expect("edit permission card closed");
    assert_eq!(closed["status"], "completed");
    task.abort();
}

#[tokio::test]
async fn accept_edits_auto_approves_workspace_write_without_permission_card() {
    let fixture = fixture_with_write("auto.txt", "auto\n");
    let (mut wire, session_id, task) = start(&fixture).await;
    wire.result(
        "session/set_mode",
        json!({"sessionId": session_id, "modeId": "accept_edits"}),
    )
    .await;
    let prompt_id = wire
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "write auto"}]}),
        )
        .await;
    let (response, frames) = wire.until_response(prompt_id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert!(
        frames
            .iter()
            .all(|frame| frame.get("method").and_then(Value::as_str)
                != Some("session/request_permission")),
        "{frames:?}"
    );
    assert_eq!(
        std::fs::read_to_string(fixture.workspace.join("auto.txt")).unwrap(),
        "auto\n"
    );
    task.abort();
}

#[tokio::test]
async fn dont_ask_still_asks_for_sensitive_paths_and_denial_blocks_write() {
    let fixture = fixture_with_write("id_rsa", "SECRET=x\n");
    let (mut wire, session_id, task) = start(&fixture).await;
    wire.result(
        "session/set_mode",
        json!({"sessionId": session_id, "modeId": "dont_ask"}),
    )
    .await;
    let prompt_id = wire
        .send_request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "write env"}]}),
        )
        .await;
    let permission = loop {
        let frame = wire.read_frame().await;
        if frame.get("method").and_then(Value::as_str) == Some("session/request_permission") {
            break frame;
        }
    };
    assert_eq!(permission["params"]["toolCall"]["kind"], "edit");
    wire.respond(
        permission["id"].clone(),
        json!({"outcome": {"outcome": "selected", "optionId": "deny"}}),
    )
    .await;
    let (response, frames) = wire.until_response(prompt_id).await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    assert!(!fixture.workspace.join("id_rsa").exists());
    let closed = frames
        .iter()
        .filter_map(|frame| frame.pointer("/params/update"))
        .find(|update| update["sessionUpdate"] == "tool_call_update")
        .expect("edit card closed");
    assert_eq!(closed["status"], "failed");
    let history = hermes_sqlite::session_history_messages(&fixture.profile, &session_id).unwrap();
    let tool_text = history
        .iter()
        .filter(|message| message.get("role").and_then(Value::as_str) == Some("tool"))
        .map(|message| {
            message
                .get("content")
                .and_then(Value::as_str)
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        tool_text.contains("Edit approval denied by ACP client"),
        "transcript: {tool_text}"
    );
    task.abort();
}
