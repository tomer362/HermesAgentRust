use std::path::PathBuf;
use std::time::Duration;

use hermes_rpc::RpcServer;
use hermes_rpc::transport::{accept_websocket, serve_stdio};
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader, DuplexStream, ReadHalf,
    WriteHalf,
};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message as WsMessage;

struct Wire {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: u64,
    epoch: String,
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
            epoch: String::new(),
        };
        let ready = wire.read_frame().await;
        assert_eq!(ready["params"]["type"], "gateway.ready");
        wire.epoch = ready["params"]["payload"]["replay_epoch"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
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

    async fn error(&mut self, method: &str, params: Value) -> Value {
        let frame = self.request(method, params).await;
        frame
            .get("error")
            .cloned()
            .unwrap_or_else(|| panic!("{method} unexpectedly succeeded: {frame}"))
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
        loop {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some("event")
                && frame["params"]["type"] == "message.complete"
            {
                return frame["params"]["payload"].clone();
            }
        }
    }
}

fn write_fixture(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("fixture.json");
    std::fs::write(
        &path,
        r#"[{"reply": {"type": "text", "chunks": ["Hello"]}}]"#,
    )
    .expect("write fixture");
    path
}

fn write_skill(root: &std::path::Path) {
    let dir = root.join("skills").join("demo");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("SKILL.md"),
        "---\nname: demo-skill\ndescription: Demo skill\n---\n# Demo\n",
    )
    .unwrap();
}

#[tokio::test]
async fn stdio_session_management_tools_commands_and_goal_methods() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    write_skill(&root);
    let fixture = write_fixture(&dir);
    let server = RpcServer::with_fixture(root.clone(), fixture);
    let mut wire = Wire::connect(server).await;

    let created = wire
        .result("session.create", json!({"title": "Coverage"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let submitted = wire
        .result("prompt.submit", json!({"session_id": sid, "text": "hello"}))
        .await;
    assert_eq!(submitted, json!({"status": "streaming"}));
    let completion = wire.wait_completion().await;
    assert_eq!(completion["status"], "complete");
    assert_eq!(completion["text"], "Hello");

    // session.title read/set/error/conflict
    let read = wire
        .result("session.title", json!({"session_id": sid}))
        .await;
    assert_eq!(read["title"], "Coverage");
    let set = wire
        .result(
            "session.title",
            json!({"session_id": sid, "title": "Renamed"}),
        )
        .await;
    assert_eq!(set["title"], "Renamed");
    assert_eq!(set["pending"], false);
    let empty = wire
        .error("session.title", json!({"session_id": sid, "title": "   "}))
        .await;
    assert_eq!(empty["code"], 4021);
    let extra = wire
        .error("session.title", json!({"session_id": sid, "extra": true}))
        .await;
    assert_eq!(extra["code"], 4000);
    let other = wire.result("session.create", json!({})).await;
    let other_id = other["session_id"].as_str().unwrap().to_owned();
    let conflict = wire
        .error(
            "session.title",
            json!({"session_id": other_id, "title": "Renamed"}),
        )
        .await;
    assert_eq!(conflict["code"], 4022);
    assert!(
        conflict["message"]
            .as_str()
            .unwrap()
            .contains("already in use")
    );
    let _ = wire
        .result(
            "session.title",
            json!({"session_id": other_id, "title": "Other"}),
        )
        .await;
    assert_eq!(
        wire.result("session.close", json!({"session_id": other_id}))
            .await["closed"],
        true
    );
    assert_eq!(
        wire.result("session.delete", json!({"session_id": other_id}))
            .await["deleted"],
        other_id
    );

    // history / usage / stats
    let history = wire
        .result("session.history", json!({"session_id": sid}))
        .await;
    assert_eq!(history["count"], 2);
    assert_eq!(history["messages"][0]["role"], "user");
    assert_eq!(history["messages"][0]["text"], "hello");
    assert_eq!(history["messages"][1]["role"], "assistant");
    let usage = wire
        .result("session.usage", json!({"session_id": sid}))
        .await;
    assert!(usage["input"].is_number());
    assert!(usage["output"].is_number());
    assert!(usage["total"].is_number());
    assert!(usage["calls"].is_number());
    assert_eq!(usage["model"], "(scripted fixture)");
    let stats = wire
        .result("session.stats", json!({"session_id": sid}))
        .await;
    for key in [
        "input_tokens",
        "output_tokens",
        "prompt_tokens",
        "completion_tokens",
        "total_tokens",
        "reasoning_tokens",
        "api_calls",
        "context_tokens",
        "compression_count",
        "last_turn_tokens",
        "active_subagents",
        "model",
        "provider",
    ] {
        assert!(
            stats.get(key).is_some(),
            "missing session.stats.{key}: {stats}"
        );
    }
    let _ = wire
        .error("session.stats", json!({"session_id": sid, "extra": 1}))
        .await;

    // tools / toolsets / config / profiles / model inventory / skills
    let toolsets = wire
        .result("toolsets.list", json!({"session_id": sid}))
        .await;
    let rows = toolsets["toolsets"].as_array().unwrap();
    let session_search = rows
        .iter()
        .find(|row| row["name"] == "session_search")
        .expect("session_search row");
    assert!(session_search["enabled"].is_boolean());
    assert!(session_search.get("tools").is_none());
    let memory = rows
        .iter()
        .find(|row| row["name"] == "memory")
        .expect("memory row");
    assert_eq!(memory["enabled"], true);
    let tools = wire.result("tools.list", json!({"session_id": sid})).await;
    let tools_rows = tools["toolsets"].as_array().unwrap();
    let skills_row = tools_rows
        .iter()
        .find(|row| row["name"] == "skills")
        .expect("skills row");
    assert!(
        skills_row["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "skill_manage")
    );
    let config = wire.result("config.show", json!({})).await;
    let sections = config["sections"].as_array().unwrap();
    assert!(sections.iter().any(|section| section["title"] == "Model"));
    assert!(sections.iter().any(|section| section["title"] == "Agent"));
    let profiles = wire.result("profiles.list", json!({})).await;
    assert_eq!(profiles["bot_mode_protocol"], true);
    assert!(
        profiles["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "default" && row["is_default"] == true)
    );
    let options = wire
        .result("model.options", json!({"include_unconfigured": true}))
        .await;
    assert!(options["providers"].is_array());
    assert_eq!(options["model"], "(scripted fixture)");
    let skills = wire
        .result("skills.manage", json!({"action": "list"}))
        .await;
    let skills_obj = skills["skills"].as_object().unwrap();
    assert!(
        skills_obj.values().any(|names| names
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "demo-skill")),
        "{skills}"
    );
    let inspected = wire
        .result(
            "skills.manage",
            json!({"action": "inspect", "query": "demo-skill"}),
        )
        .await;
    assert_eq!(inspected["info"]["name"], "demo-skill");
    let hub = wire
        .error("skills.manage", json!({"action": "search", "query": "x"}))
        .await;
    assert_eq!(hub["code"], 4017);
    let reload = wire.result("skills.reload", json!({})).await;
    assert!(
        reload["output"]
            .as_str()
            .unwrap()
            .contains("skill(s) available")
    );
    assert_eq!(reload["result"]["total"], 1);

    // command catalog / resolve / complete / dispatch / slash.exec
    let catalog = wire
        .result("commands.catalog", json!({"session_id": sid}))
        .await;
    assert!(
        catalog["pairs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|pair| pair[0] == "/status")
    );
    assert_eq!(catalog["commands"]["/status"]["slash_exec"], true);
    assert_eq!(catalog["canon"]["neu"], Value::Null);
    assert!(catalog["skills"].get("/demo-skill").is_some());
    assert_eq!(catalog["skill_count"], 1);
    let resolved = wire
        .result("command.resolve", json!({"name": "/reset"}))
        .await;
    assert_eq!(resolved["canonical"], "new");
    let unknown_cmd = wire
        .error("command.resolve", json!({"name": "bogus"}))
        .await;
    assert_eq!(unknown_cmd["code"], 4011);
    let completions = wire.result("complete.slash", json!({"text": "/de"})).await;
    assert_eq!(completions["replace_from"], 1);
    assert!(
        completions["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["text"] == "/demo-skill" && item["kind"] == "skill")
    );
    let plain = wire
        .result("complete.slash", json!({"text": "hello"}))
        .await;
    assert_eq!(plain["items"], json!([]));
    let dispatched = wire
        .result(
            "command.dispatch",
            json!({"name": "status", "session_id": sid}),
        )
        .await;
    assert_eq!(dispatched["type"], "exec");
    assert!(dispatched["output"].as_str().unwrap().contains("Session:"));
    let dispatch_unknown = wire
        .error("command.dispatch", json!({"name": "bogus"}))
        .await;
    assert_eq!(dispatch_unknown["code"], 4018);

    let usage_slash = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/usage"}),
        )
        .await;
    assert!(
        usage_slash["output"]
            .as_str()
            .unwrap()
            .contains("Session Token Usage")
    );
    let tools_slash = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/toolsets"}),
        )
        .await;
    assert!(
        tools_slash["output"]
            .as_str()
            .unwrap()
            .contains("Toolsets:")
    );
    let title_slash = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/title Slash Title"}),
        )
        .await;
    assert!(
        title_slash["output"]
            .as_str()
            .unwrap()
            .contains("Slash Title")
    );
    assert_eq!(
        wire.result("session.title", json!({"session_id": sid}))
            .await["title"],
        "Slash Title"
    );
    let memory_slash = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/memory pending"}),
        )
        .await;
    assert!(
        memory_slash["output"]
            .as_str()
            .unwrap()
            .contains("No pending memory writes.")
    );
    let skills_slash = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/skills"}),
        )
        .await;
    assert!(
        skills_slash["output"]
            .as_str()
            .unwrap()
            .contains("Available skills")
    );
    let empty_slash = wire
        .error("slash.exec", json!({"session_id": sid, "command": " / "}))
        .await;
    assert_eq!(empty_slash["code"], 4004);

    // Goal persistence + session.control read/actions.
    let goal = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/goal Build coverage"}),
        )
        .await;
    assert!(goal["output"].as_str().unwrap().contains("Goal set"));
    let goal_status = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/goal status"}),
        )
        .await;
    assert!(
        goal_status["output"]
            .as_str()
            .unwrap()
            .contains("Goal (active")
    );
    let contract = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/goal Build coverage\nverify: cargo test passes"}),
        )
        .await;
    let contract_output = contract["output"].as_str().unwrap();
    assert!(
        contract_output.contains("Completion contract:"),
        "{contract}"
    );
    assert!(contract_output.contains("- Verification: cargo test passes"));
    let goal_add = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/goal add criterion one"}),
        )
        .await;
    assert!(
        goal_add["output"]
            .as_str()
            .unwrap()
            .contains("Added subgoal 1")
    );
    let gate_add = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/goal gate add echo ok"}),
        )
        .await;
    assert!(
        gate_add["output"]
            .as_str()
            .unwrap()
            .contains("Gate added: $ echo ok"),
        "{gate_add}"
    );
    let gate_list = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/goal gate list"}),
        )
        .await;
    assert!(
        gate_list["output"]
            .as_str()
            .unwrap()
            .contains("- 1. $ echo ok"),
        "{gate_list}"
    );
    let waited = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": format!("/goal wait {} CI green", std::process::id())}),
        )
        .await;
    assert!(
        waited["output"]
            .as_str()
            .unwrap()
            .contains("Goal parked on pid"),
        "{waited}"
    );
    let parked_status = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/goal status"}),
        )
        .await;
    assert!(
        parked_status["output"]
            .as_str()
            .unwrap()
            .contains("Goal (parked"),
        "{parked_status}"
    );
    let unwait = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/goal unwait"}),
        )
        .await;
    assert!(
        unwait["output"]
            .as_str()
            .unwrap()
            .contains("Wait barrier cleared"),
        "{unwait}"
    );
    let read_control = wire
        .result("session.control.read", json!({"session_id": sid}))
        .await;
    assert_eq!(read_control["control"]["goal"]["title"], "Build coverage");
    assert_eq!(
        read_control["control"]["goal"]["subgoals"][0],
        "criterion one"
    );
    assert_eq!(read_control["control"]["loop"], Value::Null);
    assert!(read_control["control"]["revision"].as_str().unwrap().len() == 64);
    let gate_action = wire
        .result(
            "session.control",
            json!({"session_id": sid, "action": "gate.add", "args": {"command": "true"}}),
        )
        .await;
    assert!(
        gate_action["dispatch"]["output"]
            .as_str()
            .unwrap()
            .contains("Gate added: $ true"),
        "{gate_action}"
    );
    let gate_remove = wire
        .result(
            "session.control",
            json!({"session_id": sid, "action": "gate.remove", "args": {"index": 1}}),
        )
        .await;
    assert!(
        gate_remove["dispatch"]["output"]
            .as_str()
            .unwrap()
            .contains("Gate removed: $ echo ok"),
        "{gate_remove}"
    );
    let paused = wire
        .result(
            "session.control",
            json!({"session_id": sid, "action": "goal.pause"}),
        )
        .await;
    assert_eq!(paused["control"]["goal"]["status"], "paused");
    assert!(
        paused["dispatch"]["output"]
            .as_str()
            .unwrap()
            .contains("paused")
    );
    let resumed = wire
        .result(
            "session.control",
            json!({"session_id": sid, "action": "goal.resume"}),
        )
        .await;
    assert_eq!(resumed["control"]["goal"]["status"], "active");
    let removed = wire
        .result(
            "session.control",
            json!({"session_id": sid, "action": "subgoal.remove", "args": {"index": 1}}),
        )
        .await;
    assert!(
        removed["control"]["goal"]["subgoals"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let cleared = wire
        .result(
            "session.control",
            json!({"session_id": sid, "action": "goal.clear"}),
        )
        .await;
    assert_eq!(cleared["control"]["goal"], Value::Null);
    let loop_set = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/loop 5m check CI --later"}),
        )
        .await;
    assert!(
        loop_set["output"].as_str().unwrap().contains("Loop set"),
        "{loop_set}"
    );
    let loop_read = wire
        .result("session.control.read", json!({"session_id": sid}))
        .await;
    assert_eq!(loop_read["control"]["loop"]["status"], "active");
    assert_eq!(loop_read["control"]["loop"]["prompt"], "check CI");
    assert_eq!(loop_read["control"]["loop"]["deferred_by_goal"], false);
    let loop_paused = wire
        .result(
            "session.control",
            json!({"session_id": sid, "action": "loop.pause"}),
        )
        .await;
    assert_eq!(loop_paused["control"]["loop"]["status"], "paused");
    assert!(
        loop_paused["dispatch"]["output"]
            .as_str()
            .unwrap()
            .contains("paused")
    );
    let loop_resumed = wire
        .result(
            "session.control",
            json!({"session_id": sid, "action": "loop.resume"}),
        )
        .await;
    assert_eq!(loop_resumed["control"]["loop"]["status"], "active");
    let loop_stopped = wire
        .result(
            "session.control",
            json!({"session_id": sid, "action": "loop.stop"}),
        )
        .await;
    assert_eq!(loop_stopped["control"]["loop"], Value::Null);
    assert!(
        loop_stopped["dispatch"]["output"]
            .as_str()
            .unwrap()
            .contains("Loop stopped")
    );
    let heartbeat_set = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/heartbeat every 10m check CI"}),
        )
        .await;
    assert!(
        heartbeat_set["output"]
            .as_str()
            .unwrap()
            .contains("Heartbeat set"),
        "{heartbeat_set}"
    );
    let heartbeat_read = wire
        .result("session.control.read", json!({"session_id": sid}))
        .await;
    assert_eq!(heartbeat_read["control"]["heartbeat"]["status"], "active");
    assert_eq!(heartbeat_read["control"]["heartbeat"]["prompt"], "check CI");
    let heartbeat_paused = wire
        .result(
            "session.control",
            json!({"session_id": sid, "action": "heartbeat.pause"}),
        )
        .await;
    assert_eq!(heartbeat_paused["control"]["heartbeat"]["status"], "paused");
    let heartbeat_resumed = wire
        .result(
            "session.control",
            json!({"session_id": sid, "action": "heartbeat.resume"}),
        )
        .await;
    assert_eq!(
        heartbeat_resumed["control"]["heartbeat"]["status"],
        "active"
    );
    let heartbeat_cleared = wire
        .result(
            "session.control",
            json!({"session_id": sid, "action": "heartbeat.clear"}),
        )
        .await;
    assert_eq!(heartbeat_cleared["control"]["heartbeat"], Value::Null);
    let heartbeat_stop = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/heartbeat stop"}),
        )
        .await;
    assert!(
        heartbeat_stop["output"]
            .as_str()
            .unwrap()
            .contains("No active heartbeat")
    );

    // activate / cwd / workspace / hidden / archive / most_recent
    let activated = wire
        .result("session.activate", json!({"session_id": sid}))
        .await;
    assert_eq!(activated["session_id"], sid);
    assert_eq!(activated["message_count"], 2);
    let cwd = workspace
        .canonicalize()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let moved = wire
        .result("session.cwd.set", json!({"session_id": sid, "cwd": cwd}))
        .await;
    assert_eq!(moved["cwd"], cwd);
    let missing_cwd = wire
        .error("session.cwd.set", json!({"session_id": sid}))
        .await;
    assert_eq!(missing_cwd["code"], 4016);
    let bad_cwd = wire
        .error(
            "session.cwd.set",
            json!({"session_id": sid, "cwd": "/definitely/not/here"}),
        )
        .await;
    assert_eq!(bad_cwd["code"], 4017);
    let moved_workspace = wire
        .result(
            "session.workspace.move",
            json!({"session_key": sid, "cwd": cwd}),
        )
        .await;
    assert_eq!(moved_workspace["cwd"], cwd);
    let missing_hidden = wire
        .error("session.set_hidden", json!({"session_id": sid}))
        .await;
    assert_eq!(missing_hidden["code"], 4021);
    let hidden = wire
        .result(
            "session.set_hidden",
            json!({"session_id": sid, "hidden": true}),
        )
        .await;
    assert_eq!(hidden["hidden"], true);
    let listed = wire.result("session.list", json!({})).await;
    assert!(
        listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != sid)
    );
    let listed_hidden = wire
        .result("session.list", json!({"include_hidden": true}))
        .await;
    assert!(
        listed_hidden["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == sid)
    );
    let _ = wire
        .result(
            "session.set_hidden",
            json!({"session_id": sid, "hidden": false}),
        )
        .await;
    let archived = wire
        .result(
            "session.archive",
            json!({"session_id": sid, "archived": true}),
        )
        .await;
    assert_eq!(archived["archived"], true);
    let listed = wire.result("session.list", json!({})).await;
    assert!(
        listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != sid)
    );
    let _ = wire
        .result(
            "session.archive",
            json!({"session_id": sid, "archived": false}),
        )
        .await;
    let recent = wire.result("session.most_recent", json!({})).await;
    assert_eq!(recent["session_id"], sid);

    // undo + replay + delete cycle
    let undo = wire
        .result("session.undo", json!({"session_id": sid}))
        .await;
    assert_eq!(undo["removed"], 2);
    let history = wire
        .result("session.history", json!({"session_id": sid}))
        .await;
    assert_eq!(history["count"], 0);
    let replay = wire
        .result(
            "session.events.since",
            json!({"session_id": sid, "last_seen": 0}),
        )
        .await;
    assert_eq!(replay["epoch"], wire.epoch);
    assert_eq!(replay["truncated"], false);
    assert_eq!(replay["open_requests"], json!([]));
    assert!(
        replay["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["type"] == "session.info")
    );
    assert!(replay["latest_seq"].as_u64().unwrap() >= replay["count"].as_u64().unwrap());
    assert_eq!(
        wire.result("session.close", json!({"session_id": sid}))
            .await["closed"],
        true
    );
    assert_eq!(
        wire.result("session.delete", json!({"session_id": sid}))
            .await["deleted"],
        sid
    );
    let missing = wire
        .error("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(missing["code"], 4007);
}

async fn ws_request_loop<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut tokio_tungstenite::WebSocketStream<S>,
    id: u64,
    method: &str,
    params: Value,
) -> Value {
    let text = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    }))
    .unwrap();
    ws.send(WsMessage::Text(text.into())).await.unwrap();
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timeout")
            .expect("closed")
            .expect("ws error");
        let frame: Value = match message {
            WsMessage::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
            WsMessage::Binary(bytes) => serde_json::from_slice(&bytes).unwrap(),
            WsMessage::Close(_) => panic!("closed"),
            _ => continue,
        };
        if frame.get("id").and_then(Value::as_u64) == Some(id) {
            return frame;
        }
    }
}

use futures_util::{SinkExt, StreamExt};

#[tokio::test]
async fn websocket_new_methods_errors_and_event_replay() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = write_fixture(&dir);
    let server = RpcServer::with_fixture(dir.path().to_path_buf(), fixture);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        accept_websocket(server, stream).await.unwrap();
    });
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{address}"))
        .await
        .unwrap();
    let ready = ws.next().await.unwrap().unwrap();
    let ready: Value = serde_json::from_str(ready.to_text().unwrap()).unwrap();
    let epoch = ready["params"]["payload"]["replay_epoch"]
        .as_str()
        .unwrap()
        .to_owned();

    let created = ws_request_loop(&mut ws, 1, "session.create", json!({})).await;
    let sid = created["result"]["session_id"].as_str().unwrap().to_owned();
    let titled = ws_request_loop(
        &mut ws,
        2,
        "session.title",
        json!({"session_id": sid, "title": "WS Title"}),
    )
    .await;
    assert_eq!(titled["result"]["title"], "WS Title");
    let bad = ws_request_loop(
        &mut ws,
        3,
        "session.title",
        json!({"session_id": sid, "title": "  "}),
    )
    .await;
    assert_eq!(bad["error"]["code"], 4021);
    let extra = ws_request_loop(&mut ws, 4, "commands.catalog", json!({"extra": true})).await;
    assert_eq!(extra["error"]["code"], 4000);
    let catalog = ws_request_loop(&mut ws, 5, "commands.catalog", json!({"session_id": sid})).await;
    assert!(
        catalog["result"]["pairs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|pair| pair[0] == "/usage")
    );
    let toolsets = ws_request_loop(&mut ws, 6, "toolsets.list", json!({})).await;
    assert!(
        toolsets["result"]["toolsets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "memory")
    );
    let slash = ws_request_loop(
        &mut ws,
        7,
        "slash.exec",
        json!({"session_id": sid, "command": "/goal WebSocket goal"}),
    )
    .await;
    assert!(
        slash["result"]["output"]
            .as_str()
            .unwrap()
            .contains("Goal set")
    );
    let control = ws_request_loop(
        &mut ws,
        8,
        "session.control.read",
        json!({"session_id": sid}),
    )
    .await;
    assert_eq!(
        control["result"]["control"]["goal"]["title"],
        "WebSocket goal"
    );
    let replay = ws_request_loop(
        &mut ws,
        9,
        "session.events.since",
        json!({"session_id": sid, "last_seen": 0}),
    )
    .await;
    assert_eq!(replay["result"]["epoch"], epoch);
    assert_eq!(replay["result"]["truncated"], false);
    assert!(
        replay["result"]["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|event| event["type"] == "session.info")
    );
    let resumed_after = ws_request_loop(
        &mut ws,
        10,
        "session.events.since",
        json!({
            "session_id": sid,
            "last_seen": replay["result"]["latest_seq"].as_u64().unwrap()
        }),
    )
    .await;
    assert_eq!(resumed_after["result"]["count"], 0);

    let _ = tokio::time::timeout(Duration::from_secs(5), ws.close(None)).await;
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

#[tokio::test]
async fn slash_command_parity_catalog_branch_rewind_cron_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let fixture = dir.path().join("fixture.json");
    std::fs::write(
        &fixture,
        r#"[{"reply": {"type": "text", "chunks": ["Hello"]}}]"#,
    )
    .unwrap();
    let root = dir.path().to_path_buf();
    let server = RpcServer::with_fixture(root.clone(), fixture);
    let mut wire = Wire::connect(server).await;

    let catalog = wire.result("commands.catalog", json!({})).await;
    let pairs = catalog["pairs"].as_array().unwrap();
    for command in ["/compress", "/branch", "/rewind", "/cron", "/approvals"] {
        assert!(
            pairs.iter().any(|pair| pair[0] == command),
            "missing {command} in catalog: {catalog}"
        );
    }
    assert_eq!(catalog["canon"]["/compact"], "/compress");
    assert_eq!(catalog["canon"]["/fork"], "/branch");
    assert_eq!(catalog["commands"]["/compress"]["slash_exec"], true);
    let resolved = wire
        .result("command.resolve", json!({"name": "/compact"}))
        .await;
    assert_eq!(resolved["canonical"], "compress");
    let resolved = wire
        .result("command.resolve", json!({"name": "/fork"}))
        .await;
    assert_eq!(resolved["canonical"], "branch");
    let completions = wire.result("complete.slash", json!({"text": "/rew"})).await;
    assert!(
        completions["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["text"] == "/rewind"),
        "{completions}"
    );
    let completions = wire
        .result("complete.slash", json!({"text": "/comp"}))
        .await;
    assert!(
        completions["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["text"] == "/compress"),
        "{completions}"
    );

    let created = wire
        .result("session.create", json!({"title": "Parity"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    // `/compress` on an empty live session reports a bounded no-op instead of an
    // unknown/empty reply.
    let compressed = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/compress"}),
        )
        .await;
    assert!(
        compressed["output"]
            .as_str()
            .unwrap()
            .contains("No changes from compression"),
        "{compressed}"
    );
    let tools_edit = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/tools enable memory"}),
        )
        .await;
    assert!(
        tools_edit["output"]
            .as_str()
            .unwrap()
            .contains("not supported by this backend yet"),
        "{tools_edit}"
    );
    let skills_search = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/skills search foo"}),
        )
        .await;
    assert!(
        skills_search["output"]
            .as_str()
            .unwrap()
            .contains("Unknown /skills subcommand"),
        "{skills_search}"
    );
    let unknown = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/zzzzzz"}),
        )
        .await;
    assert!(
        unknown["output"]
            .as_str()
            .unwrap()
            .contains("Unknown command /zzzzzz"),
        "{unknown}"
    );

    // approvals read/set/validate through the persistent profile config.
    let approvals = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/approvals"}),
        )
        .await;
    assert!(
        approvals["output"]
            .as_str()
            .unwrap()
            .contains("Approval mode:"),
        "{approvals}"
    );
    let set_approvals = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/approvals off"}),
        )
        .await;
    assert!(
        set_approvals["output"]
            .as_str()
            .unwrap()
            .contains("Approval mode: off"),
        "{set_approvals}"
    );
    let bad_approvals = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/approvals bogus"}),
        )
        .await;
    assert!(
        bad_approvals["output"]
            .as_str()
            .unwrap()
            .contains("Usage: /approvals"),
        "{bad_approvals}"
    );

    // cron list reads the profile jobs file; mutations answer an explicit parity error.
    let cron_empty = wire
        .result("slash.exec", json!({"session_id": sid, "command": "/cron"}))
        .await;
    assert!(
        cron_empty["output"]
            .as_str()
            .unwrap()
            .contains("No scheduled jobs"),
        "{cron_empty}"
    );
    std::fs::create_dir_all(root.join("cron")).unwrap();
    std::fs::write(
        root.join("cron/jobs.json"),
        json!({"jobs": [{
            "id": "job-1234567890",
            "name": "Demo job",
            "enabled": true,
            "state": "scheduled",
            "schedule_display": "every 2h",
            "prompt": "check status"
        }]})
        .to_string(),
    )
    .unwrap();
    let cron_list = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/cron list"}),
        )
        .await;
    let text = cron_list["output"].as_str().unwrap();
    assert!(
        text.contains("Demo job") && text.contains("check status"),
        "{text}"
    );
    let cron_pause = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/cron pause job-1234567890"}),
        )
        .await;
    assert!(
        cron_pause["output"]
            .as_str()
            .unwrap()
            .contains("not supported by this backend yet"),
        "{cron_pause}"
    );

    // /branch creates a child live session, returns its id, and switches-capable output.
    let submitted = wire
        .result("prompt.submit", json!({"session_id": sid, "text": "hello"}))
        .await;
    assert_eq!(submitted, json!({"status": "streaming"}));
    let completion = wire.wait_completion().await;
    assert_eq!(completion["text"], "Hello");
    let branch = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/branch Copy"}),
        )
        .await;
    let branch_text = branch["output"].as_str().unwrap();
    assert!(branch_text.contains("Branched to Copy"), "{branch}");
    let child = branch["branched_session_id"].as_str().unwrap().to_owned();
    assert_ne!(child, sid);
    assert_eq!(branch["branched_from"], sid);
    let child_snapshot = wire
        .result("session.resume", json!({"session_id": child}))
        .await;
    assert_eq!(child_snapshot["message_count"], 2);
    assert_eq!(child_snapshot["messages"][0]["text"], "hello");
    assert_eq!(child_snapshot["info"]["title"], "Copy");

    // /rewind validates its range, then returns a prefill directive and cuts the turns.
    let bad_rewind = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/rewind 9"}),
        )
        .await;
    assert!(
        bad_rewind["output"]
            .as_str()
            .unwrap()
            .contains("No prompt 9"),
        "{bad_rewind}"
    );
    let rewind = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/rewind 1"}),
        )
        .await;
    assert_eq!(rewind["type"], "prefill");
    assert_eq!(rewind["message"], "hello");
    assert!(
        rewind["notice"]
            .as_str()
            .unwrap()
            .contains("Rewound to prompt 1"),
        "{rewind}"
    );
    let history = wire
        .result("session.history", json!({"session_id": sid}))
        .await;
    assert_eq!(history["count"], 0, "{history}");

    // /rewind fork N branches before the selected prompt and prefills it.
    let second = wire
        .result("session.create", json!({"title": "Fork"}))
        .await;
    let sid2 = second["session_id"].as_str().unwrap().to_owned();
    wire.result(
        "prompt.submit",
        json!({"session_id": sid2, "text": "first"}),
    )
    .await;
    let completion = wire.wait_completion().await;
    assert_eq!(completion["text"], "Hello");
    wire.result(
        "prompt.submit",
        json!({"session_id": sid2, "text": "second"}),
    )
    .await;
    let completion = wire.wait_completion().await;
    assert_eq!(completion["text"], "Hello");
    let fork = wire
        .result(
            "slash.exec",
            json!({"session_id": sid2, "command": "/rewind fork 2"}),
        )
        .await;
    assert_eq!(fork["type"], "prefill");
    assert_eq!(fork["message"], "second");
    assert!(
        fork["notice"]
            .as_str()
            .unwrap()
            .contains("Forked before prompt 2"),
        "{fork}"
    );
    let fork_child = fork["branched_session_id"].as_str().unwrap().to_owned();
    let fork_snapshot = wire
        .result("session.resume", json!({"session_id": fork_child}))
        .await;
    assert_eq!(fork_snapshot["message_count"], 2, "{fork_snapshot}");
    assert_eq!(fork_snapshot["messages"][0]["text"], "first");
    let parent_snapshot = wire
        .result("session.resume", json!({"session_id": sid2}))
        .await;
    assert_eq!(parent_snapshot["message_count"], 4, "{parent_snapshot}");

    // Branching an empty session is a domain error, not a crash or empty success.
    let empty = wire.result("session.create", json!({})).await;
    let empty_id = empty["session_id"].as_str().unwrap().to_owned();
    let error = wire
        .error(
            "slash.exec",
            json!({"session_id": empty_id, "command": "/branch Empty"}),
        )
        .await;
    assert_eq!(error["code"], 4008, "{error}");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("nothing to branch"),
        "{error}"
    );
}
