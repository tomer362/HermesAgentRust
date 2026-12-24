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

    async fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.writer
            .write_all(
                format!(
                    "{}\n",
                    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
        id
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

    async fn initialize(&mut self) {
        let _ = self
            .result("initialize", json!({"protocolVersion": 1}))
            .await;
    }

    async fn new_session(&mut self, cwd: &std::path::Path) -> (String, Value) {
        let created = self
            .result(
                "session/new",
                json!({"cwd": cwd.to_string_lossy(), "mcpServers": []}),
            )
            .await;
        let session_id = created["sessionId"].as_str().unwrap().to_owned();
        (session_id, created)
    }

    async fn available_commands_notice(&mut self) -> Value {
        loop {
            let frame = self.read_frame().await;
            if frame
                .pointer("/params/update/sessionUpdate")
                .and_then(Value::as_str)
                == Some("available_commands_update")
            {
                return frame["params"]["update"].clone();
            }
        }
    }

    async fn reply_text(&mut self, session_id: &str, text: &str) -> String {
        let (frame, seen) = self
            .request(
                "session/prompt",
                json!({"sessionId": session_id, "prompt": [{"type": "text", "text": text}]}),
            )
            .await;
        assert!(frame.get("error").is_none(), "/{text} failed: {frame}");
        assert_eq!(
            frame["result"]["stopReason"], "end_turn",
            "/{text}: {frame}"
        );
        seen.iter()
            .filter_map(|frame| {
                frame
                    .pointer("/params/update/content/text")
                    .and_then(Value::as_str)
            })
            .collect::<Vec<_>>()
            .join("")
    }
}

struct RecordingRunner {
    texts: Arc<Mutex<Vec<String>>>,
    model: &'static str,
    provider: &'static str,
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
        self.texts.lock().unwrap().push(request.text.clone());
        let _ = events
            .send(TurnEvent::Text {
                delta: format!("ok:{}", request.text),
            })
            .await;
        Ok(TurnOutcome {
            response: format!("ok:{}", request.text),
            usage: TokenUsage {
                input_tokens: 3,
                output_tokens: 2,
                ..TokenUsage::default()
            },
            model: self.model.to_owned(),
            provider: self.provider.to_owned(),
            transcript: None,
        })
    }
}

fn server_with(
    model: &'static str,
    provider: &'static str,
) -> (AcpServer, Arc<Mutex<Vec<String>>>) {
    let texts = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(RecordingRunner {
        texts: Arc::clone(&texts),
        model,
        provider,
    });
    (AcpServer::new(runner, AcpServerConfig::default()), texts)
}

#[tokio::test]
async fn slash_commands_advertise_answer_and_route_only_registered_commands() {
    let workspace = tempfile::tempdir().unwrap();
    let (server, texts) = server_with("fake-model", "fake");
    let mut wire = Wire::connect(server).await;
    wire.initialize().await;
    let (session_id, created) = wire.new_session(workspace.path()).await;
    assert_eq!(created["models"]["currentModelId"], "fake:fake-model");
    let notice = wire.available_commands_notice().await;
    assert_eq!(notice["sessionUpdate"], "available_commands_update");
    let names: Vec<&str> = notice["availableCommands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|command| command["name"].as_str())
        .collect();
    for expected in [
        "help", "model", "tools", "context", "reset", "compress", "steer", "queue", "version",
        "status", "usage", "title", "undo", "retry",
    ] {
        assert!(names.contains(&expected), "missing {expected}");
    }

    let help = wire.reply_text(&session_id, "/help").await;
    assert!(help.contains("Available commands"), "{help}");
    assert!(
        texts.lock().unwrap().is_empty(),
        "/help must not run a turn"
    );
    assert!(
        wire.reply_text(&session_id, "/version")
            .await
            .contains("Hermes Agent v")
    );
    for command in ["/status", "/context", "/usage", "/tools"] {
        assert!(
            !wire
                .reply_text(&session_id, command)
                .await
                .trim()
                .is_empty()
        );
    }
    assert!(
        wire.reply_text(&session_id, "/model")
            .await
            .contains("Current model: fake-model")
    );
    let switched = wire.reply_text(&session_id, "/model openai:gpt-5").await;
    assert!(switched.contains("Model switched to: gpt-5"), "{switched}");
    assert!(switched.contains("Provider: openai"), "{switched}");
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
    assert_eq!(loaded["models"]["currentModelId"], "openai:gpt-5");
    let _ = wire.available_commands_notice().await;

    // Normal turns record usage; /compress refuses without sending prompt text.
    let normal = wire.reply_text(&session_id, "remember me").await;
    assert_eq!(normal, "ok:remember me");
    assert_eq!(texts.lock().unwrap().as_slice(), ["remember me"]);
    let usage = wire.reply_text(&session_id, "/usage").await;
    assert!(usage.contains("Total tokens: 5"), "{usage}");
    let compress = wire.reply_text(&session_id, "/compress").await;
    assert!(compress.contains("not available"), "{compress}");
    assert_eq!(texts.lock().unwrap().len(), 1);

    // Title sets and reports the title and broadcasts session_info_update.
    let (frame, seen) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "/title My Chat"}]}),
        )
        .await;
    assert_eq!(frame["result"]["stopReason"], "end_turn");
    assert!(seen.iter().any(|frame| {
        frame
            .pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str)
            == Some("session_info_update")
            && frame
                .pointer("/params/update/title")
                .and_then(Value::as_str)
                == Some("My Chat")
    }));
    assert_eq!(wire.reply_text(&session_id, "/title").await, "My Chat");

    // /undo removes the last turn; /retry resubmits the last user message.
    let undone = wire.reply_text(&session_id, "/undo 1").await;
    assert!(undone.contains("Undid 1 turn(s)"), "{undone}");
    assert!(
        wire.reply_text(&session_id, "/context")
            .await
            .contains("Conversation is empty")
    );
    let retried = wire.reply_text(&session_id, "/retry").await;
    assert!(retried.contains("No user message to retry"), "{retried}");

    let (frame, _) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": [{"type": "text", "text": "remember me"}]}),
        )
        .await;
    assert_eq!(frame["result"]["stopReason"], "end_turn");
    let retried = wire.reply_text(&session_id, "/retry").await;
    assert_eq!(retried, "ok:remember me");
    let calls = texts.lock().unwrap().clone();
    assert_eq!(calls, vec!["remember me", "remember me", "remember me"]);

    // Unregistered slash words and paths are ordinary prompt text.
    let path_prompt = wire.reply_text(&session_id, "/etc/hosts is wrong").await;
    assert_eq!(path_prompt, "ok:/etc/hosts is wrong");
    let unknown = wire.reply_text(&session_id, "/unknown words").await;
    assert_eq!(unknown, "ok:/unknown words");

    // /steer and /queue with an idle session submit their argument as the next prompt.
    assert_eq!(
        wire.reply_text(&session_id, "/steer focus").await,
        "ok:focus"
    );
    assert_eq!(wire.reply_text(&session_id, "/queue next").await, "ok:next");

    // /reset clears the transcript.
    assert!(
        wire.reply_text(&session_id, "/reset")
            .await
            .contains("Conversation history cleared")
    );
    assert!(
        wire.reply_text(&session_id, "/context")
            .await
            .contains("Conversation is empty")
    );
    drop(wire);
}

#[tokio::test]
async fn model_inventory_service_tier_and_config_option_notifications() {
    let workspace = tempfile::tempdir().unwrap();
    let (server, _texts) = server_with("gpt-6.1-sol", "openai");
    let mut wire = Wire::connect(server).await;
    wire.initialize().await;
    let (session_id, created) = wire.new_session(workspace.path()).await;
    assert_eq!(created["models"]["currentModelId"], "openai:gpt-6.1-sol");
    let available = created["models"]["availableModels"].as_array().unwrap();
    assert_eq!(available[0]["modelId"], "openai:gpt-6.1-sol");
    assert!(available.len() > 1);
    let options = created["configOptions"].as_array().unwrap();
    let tier = options
        .iter()
        .find(|option| option["id"] == "service_tier")
        .expect("service_tier picker for fast-capable route");
    assert_eq!(tier["currentValue"], "normal");
    let values: Vec<&str> = tier["options"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|option| option["value"].as_str())
        .collect();
    assert_eq!(values, vec!["normal", "fast", "auto", "cold", "ultrafast"]);
    assert!(
        options
            .iter()
            .any(|option| option["id"] == "reasoning_effort")
    );

    let id = wire
        .send_request(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "service_tier", "value": "fast"}),
        )
        .await;
    let (frame, seen) = wire.until_response(id).await;
    assert!(frame.get("error").is_none(), "{frame}");
    let options = frame["result"]["configOptions"].as_array().unwrap();
    assert_eq!(
        options
            .iter()
            .find(|option| option["id"] == "service_tier")
            .unwrap()["currentValue"],
        "fast"
    );
    assert!(seen.iter().any(|frame| {
        frame
            .pointer("/params/update/sessionUpdate")
            .and_then(Value::as_str)
            == Some("config_option_update")
            && frame
                .pointer("/params/update/configOptions")
                .and_then(Value::as_array)
                .is_some_and(|options| {
                    options.iter().any(|option| {
                        option["id"] == "service_tier" && option["currentValue"] == "fast"
                    })
                })
    }));

    let invalid = wire
        .error(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "service_tier", "value": "warp"}),
        )
        .await;
    assert_eq!(invalid["code"], -32602);
    let invalid_effort = wire
        .error(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "reasoning_effort", "value": "extreme"}),
        )
        .await;
    assert_eq!(invalid_effort["code"], -32602);
    let effort = wire
        .result(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "reasoning_effort", "value": "high"}),
        )
        .await;
    assert_eq!(
        effort["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == "reasoning_effort")
            .unwrap()["currentValue"],
        "high"
    );
    let reset_effort = wire
        .result(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "reasoning_effort", "value": "default"}),
        )
        .await;
    assert_eq!(
        reset_effort["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == "reasoning_effort")
            .unwrap()["currentValue"],
        "default"
    );
    let mode = wire
        .result(
            "session/set_mode",
            json!({"sessionId": session_id, "modeId": "accept_edits"}),
        )
        .await;
    assert_eq!(mode, json!({}));
    let policy = wire
        .result(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "edit_approval_policy", "value": "ask"}),
        )
        .await;
    assert_eq!(
        policy["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == "edit_approval_policy")
            .unwrap()["currentValue"],
        "ask"
    );
    let model = wire
        .result(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "model", "value": "openai:gpt-4o"}),
        )
        .await;
    assert_eq!(
        model["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == "model")
            .unwrap()["currentValue"],
        "openai:gpt-4o"
    );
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
    let tier = loaded["configOptions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|option| option["id"] == "service_tier")
        .unwrap();
    assert_eq!(tier["currentValue"], "fast");
    assert_eq!(loaded["modes"]["currentModeId"], "default");
    drop(wire);

    // A route that does not support fast mode has no service-tier picker and refuses a direct pick.
    let (slow_server, _) = server_with("fake-model", "fake");
    let mut slow = Wire::connect(slow_server).await;
    slow.initialize().await;
    let (slow_session, created) = slow.new_session(workspace.path()).await;
    let options = created["configOptions"].as_array().unwrap();
    assert!(options.iter().all(|option| option["id"] != "service_tier"));
    let refused = slow
        .error(
            "session/set_config_option",
            json!({"sessionId": slow_session, "configId": "service_tier", "value": "ultrafast"}),
        )
        .await;
    assert_eq!(refused["code"], -32602);
}
