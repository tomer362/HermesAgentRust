use std::path::PathBuf;
use std::time::Duration;

use hermes_rpc::RpcServer;
use hermes_rpc::transport::serve_stdio;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};

struct Wire {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: u64,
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

#[tokio::test]
async fn complete_path_lists_workspace_context_and_absolute_items() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(workspace.join("src/nested")).unwrap();
    std::fs::write(workspace.join("src/file.txt"), "x").unwrap();
    std::fs::write(workspace.join("readme.md"), "readme").unwrap();
    let fixture = write_fixture(&dir);
    let server = RpcServer::with_fixture(root, fixture);
    let mut wire = Wire::connect(server).await;

    let created = wire
        .result(
            "session.create",
            json!({"title": "Complete", "cwd": workspace.to_string_lossy()}),
        )
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let relative = wire
        .result("complete.path", json!({"word": "src/", "session_id": sid}))
        .await;
    let items = relative["items"].as_array().unwrap();
    let texts: Vec<&str> = items
        .iter()
        .filter_map(|item| item["text"].as_str())
        .collect();
    assert!(texts.contains(&"src/file.txt"), "{relative}");
    assert!(texts.contains(&"src/nested/"), "{relative}");

    let prefix = wire
        .result(
            "complete.path",
            json!({"word": "re", "cwd": workspace.to_string_lossy()}),
        )
        .await;
    assert_eq!(prefix["items"][0]["text"], "readme.md");
    assert_eq!(prefix["items"][0]["meta"], "");

    let context = wire
        .result(
            "complete.path",
            json!({"word": "@folder:", "cwd": workspace.to_string_lossy()}),
        )
        .await;
    assert!(
        context["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| { item["text"] == "@folder:src/" && item["meta"] == "dir" })
    );

    let directives = wire.result("complete.path", json!({"word": "@"})).await;
    assert!(
        directives["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["text"] == "@file:")
    );

    let absolute_word = format!(
        "{}/file",
        workspace.join("src").to_string_lossy().replace('\\', "/")
    );
    let absolute = wire
        .result("complete.path", json!({"word": absolute_word}))
        .await;
    assert!(absolute["items"].as_array().unwrap().iter().any(|item| {
        item["text"]
            .as_str()
            .is_some_and(|text| text.ends_with("src/file.txt"))
    }));

    let missing = wire
        .result("complete.path", json!({"word": "does-not-exist/"}))
        .await;
    assert_eq!(missing["items"], json!([]));

    let extra = wire
        .error("complete.path", json!({"word": "x", "bogus": true}))
        .await;
    assert_eq!(extra["code"], 4000);
}

#[tokio::test]
async fn config_theme_auto_resume_and_most_recent_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let fixture = write_fixture(&dir);
    let server = RpcServer::with_fixture(root.clone(), fixture);
    let mut wire = Wire::connect(server).await;

    let theme = wire.result("config.get", json!({"key": "theme"})).await;
    assert_eq!(theme["value"], "auto");
    assert_eq!(theme["configured"], false);

    let set = wire
        .result("config.set", json!({"key": "theme", "value": "light"}))
        .await;
    assert_eq!(set["value"], "light");
    assert_eq!(set["scope"], "global");
    let theme = wire.result("config.get", json!({"key": "theme"})).await;
    assert_eq!(theme["value"], "light");
    assert_eq!(theme["configured"], true);

    let invalid = wire
        .error("config.set", json!({"key": "theme", "value": "neon"}))
        .await;
    assert_eq!(invalid["code"], 4002);

    let auto_resume = wire
        .result("config.get", json!({"key": "auto_resume_recent"}))
        .await;
    assert_eq!(auto_resume["value"], false);
    std::fs::write(
        root.join("config.yaml"),
        "display:\n  tui_auto_resume_recent: true\n",
    )
    .unwrap();
    let auto_resume = wire
        .result("config.get", json!({"key": "auto_resume_recent"}))
        .await;
    assert_eq!(auto_resume["value"], true);

    let created = wire
        .result("session.create", json!({"title": "Recent One"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let submitted = wire
        .result("prompt.submit", json!({"session_id": sid, "text": "hello"}))
        .await;
    assert_eq!(submitted["status"], "streaming");
    let completion = wire.wait_completion().await;
    assert_eq!(completion["text"], "Hello");
    let recent = wire.result("session.most_recent", json!({})).await;
    assert_eq!(recent["session_id"], sid);
    assert_eq!(recent["title"], "Recent One");
    let closed = wire
        .result("session.close", json!({"session_id": sid}))
        .await;
    assert_eq!(closed["closed"], true);
    let recent = wire.result("session.most_recent", json!({})).await;
    assert_eq!(recent["session_id"], sid);
    let resumed = wire
        .result("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(resumed["info"]["title"], "Recent One");
}

#[tokio::test]
async fn config_skin_personality_ready_skin_hidden_and_undo_prefill_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let fixture = write_fixture(&dir);
    let server = RpcServer::with_fixture(root.clone(), fixture);
    let mut wire = Wire::connect(server.clone()).await;

    let skin = wire.result("config.get", json!({"key": "skin"})).await;
    assert_eq!(skin["value"], "default");
    assert_eq!(
        server.ready_frame(false)["params"]["payload"]["skin"]["name"],
        "default"
    );
    let set = wire
        .result("config.set", json!({"key": "skin", "value": "ares"}))
        .await;
    assert_eq!(set["value"], "ares");
    assert_eq!(set["scope"], "global");
    let skin = wire.result("config.get", json!({"key": "skin"})).await;
    assert_eq!(skin["value"], "ares");
    assert_eq!(
        server.ready_frame(true)["params"]["payload"]["skin"]["name"],
        "ares"
    );
    let invalid_skin = wire
        .error("config.set", json!({"key": "skin", "value": " "}))
        .await;
    assert_eq!(invalid_skin["code"], 4002);

    let personality = wire
        .result("config.get", json!({"key": "personality"}))
        .await;
    assert_eq!(personality["value"], "none");
    let set = wire
        .result(
            "config.set",
            json!({"key": "personality", "value": "Mentor", "session_id": ""}),
        )
        .await;
    assert_eq!(set["value"], "mentor");
    assert_eq!(set["history_reset"], false);
    let personality = wire
        .result("config.get", json!({"key": "personality"}))
        .await;
    assert_eq!(personality["value"], "mentor");
    let set = wire
        .result("config.set", json!({"key": "personality", "value": "none"}))
        .await;
    assert_eq!(set["value"], "none");
    let personality = wire
        .result("config.get", json!({"key": "personality"}))
        .await;
    assert_eq!(personality["value"], "none");
    let invalid_personality = wire
        .error("config.set", json!({"key": "personality", "value": ""}))
        .await;
    assert_eq!(invalid_personality["code"], 4002);

    let created = wire
        .result("session.create", json!({"title": "Undo Prefill"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let submitted = wire
        .result(
            "prompt.submit",
            json!({"session_id": sid, "text": "hello undo"}),
        )
        .await;
    assert_eq!(submitted["status"], "streaming");
    let completion = wire.wait_completion().await;
    assert_eq!(completion["text"], "Hello");
    let hidden = wire
        .result(
            "session.set_hidden",
            json!({"session_id": sid, "hidden": true}),
        )
        .await;
    assert_eq!(hidden["hidden"], true);
    let default_list = wire.result("session.list", json!({})).await;
    assert!(
        !default_list["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == sid)
    );
    let hidden_list = wire
        .result("session.list", json!({"include_hidden": true}))
        .await;
    let row = hidden_list["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == sid)
        .expect("hidden row");
    assert_eq!(row["hidden"], true);
    let unhidden = wire
        .result(
            "session.set_hidden",
            json!({"session_id": sid, "hidden": false}),
        )
        .await;
    assert_eq!(unhidden["hidden"], false);
    let undo = wire
        .result("session.undo", json!({"session_id": sid}))
        .await;
    assert_eq!(undo["prefill"], "hello undo");
    assert_eq!(undo["turns_undone"], 1);
    assert!(undo["removed"].as_u64().unwrap_or(0) >= 1);
}

#[tokio::test]
async fn quick_and_skill_commands_catalog_resolve_and_dispatch_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let skill_dir = root.join("skills/demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo-skill\ndescription: Demo skill\n---\n# Demo Body\nFollow these steps.\n",
    )
    .unwrap();
    std::fs::write(
        root.join("config.yaml"),
        "quick_commands:\n  hi:\n    type: alias\n    target: status\n  qk:\n    type: exec\n    command: echo quick-ok\n    description: quick echo\n",
    )
    .unwrap();
    let fixture = write_fixture(&dir);
    let server = RpcServer::with_fixture(root.clone(), fixture);
    let mut wire = Wire::connect(server).await;

    let catalog = wire.result("commands.catalog", json!({})).await;
    let pairs = catalog["pairs"].as_array().unwrap();
    assert!(pairs.iter().any(|pair| pair[0] == "/hi"), "{catalog}");
    assert!(pairs.iter().any(|pair| pair[0] == "/qk"), "{catalog}");
    assert!(
        pairs.iter().any(|pair| pair[0] == "/demo-skill"),
        "{catalog}"
    );
    assert_eq!(catalog["canon"]["/hi"], "/hi");
    assert!(
        catalog["categories"]
            .as_array()
            .unwrap()
            .iter()
            .any(|category| category["name"] == "User commands")
    );
    let completions = wire.result("complete.slash", json!({"text": "/qk"})).await;
    assert!(
        completions["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["text"] == "/qk" && item["meta"] == "quick echo")
    );

    let resolved = wire.result("command.resolve", json!({"name": "hi"})).await;
    assert_eq!(resolved["canonical"], "hi");
    assert_eq!(resolved["category"], "User commands");
    let resolved_skill = wire
        .result("command.resolve", json!({"name": "demo-skill"}))
        .await;
    assert_eq!(resolved_skill["canonical"], "demo-skill");

    let alias = wire
        .result("command.dispatch", json!({"name": "hi", "arg": ""}))
        .await;
    assert_eq!(alias["type"], "alias");
    assert_eq!(alias["target"], "status");

    let quick = wire
        .result("command.dispatch", json!({"name": "qk", "arg": ""}))
        .await;
    assert_eq!(quick["type"], "exec");
    assert!(
        quick["output"].as_str().unwrap().contains("quick-ok"),
        "{quick}"
    );

    let created = wire
        .result("session.create", json!({"title": "Commands"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let skill = wire
        .result(
            "command.dispatch",
            json!({"name": "demo-skill", "arg": "focus area", "session_id": sid}),
        )
        .await;
    assert_eq!(skill["type"], "send");
    assert_eq!(skill["display"], "/demo-skill focus area");
    let message = skill["message"].as_str().unwrap();
    assert!(message.contains("Demo Body"), "{message}");
    assert!(
        message.contains("instruction alongside the skill invocation: focus area"),
        "{message}"
    );
    assert_eq!(skill["notice"], "Using skill demo-skill");

    // slash.exec surfaces the same quick/skill directives on a live session.
    let slash_alias = wire
        .result("slash.exec", json!({"session_id": sid, "command": "hi"}))
        .await;
    assert_eq!(slash_alias["type"], "alias");
    let slash_skill = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "demo-skill now"}),
        )
        .await;
    assert_eq!(slash_skill["type"], "send");
    assert!(
        slash_skill["message"]
            .as_str()
            .unwrap()
            .contains("instruction alongside the skill invocation: now")
    );
    assert_eq!(slash_skill["display"], "/demo-skill now");
    let unknown = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "does-not-exist"}),
        )
        .await;
    assert!(
        unknown["output"]
            .as_str()
            .unwrap()
            .contains("Unknown command /does-not-exist")
    );
}

#[tokio::test]
async fn config_indicator_and_battery_preferences_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let fixture = write_fixture(&dir);
    let server = RpcServer::with_fixture(root, fixture);
    let mut wire = Wire::connect(server).await;

    let indicator = wire.result("config.get", json!({"key": "indicator"})).await;
    assert_eq!(indicator["key"], "indicator");
    assert_eq!(indicator["value"], "kaomoji");
    let set_indicator = wire
        .result("config.set", json!({"key": "indicator", "value": "emoji"}))
        .await;
    assert_eq!(set_indicator["value"], "emoji");
    assert_eq!(set_indicator["scope"], "global");
    let indicator = wire.result("config.get", json!({"key": "indicator"})).await;
    assert_eq!(indicator["value"], "emoji");
    let invalid = wire
        .error("config.set", json!({"key": "indicator", "value": "bogus"}))
        .await;
    assert_eq!(invalid["code"], 4002);

    let battery = wire.result("config.get", json!({"key": "battery"})).await;
    assert_eq!(battery["key"], "battery");
    assert_eq!(battery["value"], "off");
    let set_battery = wire
        .result("config.set", json!({"key": "battery", "value": "on"}))
        .await;
    assert_eq!(set_battery["value"], "on");
    let battery = wire.result("config.get", json!({"key": "battery"})).await;
    assert_eq!(battery["value"], "on");
    let off = wire
        .result("config.set", json!({"key": "battery", "value": "off"}))
        .await;
    assert_eq!(off["value"], "off");
    let invalid = wire
        .error("config.set", json!({"key": "battery", "value": "maybe"}))
        .await;
    assert_eq!(invalid["code"], 4002);
}

#[tokio::test]
async fn marked_profile_quick_command_refuses_exec_but_keeps_aliases() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    std::fs::write(
        root.join("config.yaml"),
        "quick_commands:\n  hi:\n    type: alias\n    target: status\n  qk:\n    type: exec\n    command: echo quick-ran\n",
    )
    .unwrap();
    hermes_config::profiles_run_elsewhere::mark_profile_run_elsewhere(
        &root,
        "default",
        "sandbox-plugin",
    )
    .unwrap();
    let fixture = write_fixture(&dir);
    let server = RpcServer::with_fixture(root, fixture);
    let mut wire = Wire::connect(server).await;

    let alias = wire
        .result("command.dispatch", json!({"name": "hi", "arg": ""}))
        .await;
    assert_eq!(alias["type"], "alias");
    assert_eq!(alias["target"], "status");

    let refused = wire
        .error("command.dispatch", json!({"name": "qk", "arg": ""}))
        .await;
    let message = refused["message"].as_str().unwrap();
    assert!(message.contains("runs elsewhere"), "{message}");
    assert!(message.contains("sandbox-plugin"), "{message}");
}
