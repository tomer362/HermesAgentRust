#![forbid(unsafe_code)]

//! End-to-end coverage for slice-3 local-store/state RPCs: canonical session extras, export/save,
//! transcript, prune/detach/automation, profiles, tools configuration, reactions/insights,
//! delegation pause and durable handoff rows.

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
}

fn profile_dir(dir: &tempfile::TempDir) -> PathBuf {
    let root = dir.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn png_bytes() -> Vec<u8> {
    let image = hermes_tools::image_codec::RgbaImage::solid(2, 2, [0, 200, 90, 255]).unwrap();
    hermes_tools::image_codec::encode_png(&image).unwrap()
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn seeded_session_params() -> Value {
    json!({
        "source": "cli",
        "title": "Slice Three",
        "messages": [
            {"role": "user", "content": "Hello slice three sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"},
            {"role": "assistant", "content": "Hi there"}
        ]
    })
}

#[tokio::test]
async fn canonical_session_reads_export_detach_and_prune() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let server = RpcServer::with_profile_backend(root.clone());
    let mut wire = Wire::connect(server).await;

    let created = wire.result("session.create", seeded_session_params()).await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    let subscription = created["subscription_id"].as_str().unwrap().to_owned();
    assert!(subscription.starts_with(&format!("{sid}:")));

    let info = wire
        .result("session.info", json!({"session_id": sid}))
        .await;
    assert_eq!(info["source"], "cli");
    assert_eq!(info["desktop_protocol"], "hermes-gateway-v1");
    assert_eq!(info["profile_name"], "default");
    assert!(info["cwd"].as_str().is_some_and(|cwd| !cwd.is_empty()));
    assert_eq!(info["title"], "Slice Three");
    assert!(info["tools"].is_object());
    assert!(info["enabled_toolsets"].is_array());
    assert_eq!(
        wire.error("session.info", json!({})).await["data"]["reason"],
        "invalid_params"
    );

    let resized = wire
        .result("terminal.resize", json!({"session_id": sid, "cols": 100}))
        .await;
    assert_eq!(resized, json!({"cols": 100}));
    let resized_default = wire
        .result("terminal.resize", json!({"session_id": sid}))
        .await;
    assert_eq!(resized_default, json!({"cols": 80}));

    let first = wire
        .result("session.transcript", json!({"session_id": sid, "limit": 1}))
        .await;
    assert_eq!(first["rows"].as_array().unwrap().len(), 1);
    assert_eq!(first["rows"][0]["row_kind"], "message");
    assert_eq!(first["rows"][0]["role"], "user");
    assert!(
        first["rows"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Hello slice three")
    );
    assert!(first["rows"][0]["row_id"].is_i64());
    assert!(first["next_cursor"].is_string());
    let cursor = first["next_cursor"].as_str().unwrap().to_owned();
    let second = wire
        .result(
            "session.transcript",
            json!({"session_id": sid, "limit": 1, "cursor": cursor}),
        )
        .await;
    assert_eq!(second["rows"].as_array().unwrap().len(), 1);
    assert_eq!(second["rows"][0]["role"], "assistant");
    assert_eq!(second["rows"][0]["text"], "Hi there");
    let latest = wire
        .result(
            "session.transcript",
            json!({"session_id": sid, "limit": 1, "order": "latest"}),
        )
        .await;
    assert_eq!(latest["rows"][0]["role"], "assistant");
    assert!(latest["next_cursor"].is_string());
    let bad_cursor = wire
        .error(
            "session.transcript",
            json!({"session_id": sid, "cursor": cursor, "order": "latest"}),
        )
        .await;
    assert_eq!(bad_cursor["code"], 4001);
    assert_eq!(bad_cursor["data"]["reason"], "invalid_params");
    let foreign = wire
        .error(
            "session.transcript",
            json!({"session_id": sid, "profile": "foreign"}),
        )
        .await;
    assert_eq!(foreign["message"], "profile_mismatch");

    let exported = wire
        .result("session.export", json!({"session_id": sid}))
        .await;
    assert_eq!(exported["format"], "json");
    assert!(exported["filename"].as_str().unwrap().ends_with(".json"));
    let parsed: Value = serde_json::from_str(exported["content"].as_str().unwrap()).unwrap();
    assert_eq!(parsed["title"], "Slice Three");
    let redacted = wire
        .result(
            "session.export",
            json!({"session_id": sid, "format": "markdown", "redact": true}),
        )
        .await;
    assert_eq!(redacted["format"], "md");
    assert!(
        !redacted["content"]
            .as_str()
            .unwrap()
            .contains("sk-ant-api03")
    );
    let html = wire
        .result(
            "session.export",
            json!({"session_id": sid, "format": "html"}),
        )
        .await;
    assert!(
        html["content"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .starts_with("<!doctype html")
    );
    assert_eq!(
        wire.error(
            "session.export",
            json!({"session_id": sid, "format": "pdf"})
        )
        .await["data"]["reason"],
        "invalid_params"
    );
    assert_eq!(
        wire.error(
            "session.export",
            json!({"session_id": sid, "profile": "foreign"})
        )
        .await["message"],
        "profile_mismatch"
    );
    assert_eq!(
        wire.error("session.save", json!({"session_id": sid, "format": "md"}))
            .await["code"],
        4000
    );
    let saved = wire
        .result("session.save", json!({"session_id": sid}))
        .await;
    let saved_path = PathBuf::from(saved["file"].as_str().unwrap());
    assert!(saved_path.starts_with(root.join("sessions").join("saved")));
    assert!(saved_path.is_file());
    let saved_json: Value =
        serde_json::from_str(&std::fs::read_to_string(&saved_path).unwrap()).unwrap();
    assert_eq!(saved_json["title"], "Slice Three");

    let breakdown = wire
        .result("session.context_breakdown", json!({"session_id": sid}))
        .await;
    assert!(breakdown["categories"].is_array());
    assert!(breakdown["context_max"].as_u64().unwrap() > 0);
    let account_usage = wire
        .result("session.account_usage", json!({"session_id": sid}))
        .await;
    assert!(account_usage["lines"].is_array());
    assert_eq!(account_usage["nous_route"], false);

    let diff = wire
        .result("rollback.session_diff", json!({"session_id": sid}))
        .await;
    assert_eq!(diff["enabled"], false);
    assert_eq!(diff["success"], false);

    let detached = wire
        .result(
            "session.detach",
            json!({"session_id": sid, "subscription_id": subscription, "end_reason": "cli_close"}),
        )
        .await;
    assert_eq!(detached["detached"], true);
    let stale = wire
        .result(
            "session.detach",
            json!({"session_id": sid, "subscription_id": subscription}),
        )
        .await;
    assert_eq!(stale["detached"], false);
    let resumed = wire
        .result("session.resume", json!({"session_id": sid}))
        .await;
    let new_subscription = resumed["subscription_id"].as_str().unwrap().to_owned();
    assert_ne!(new_subscription, subscription);
    let stale_after = wire
        .result(
            "session.detach",
            json!({"session_id": sid, "subscription_id": subscription}),
        )
        .await;
    assert_eq!(stale_after["detached"], false);
    let malformed = wire
        .error(
            "session.detach",
            json!({"session_id": sid, "subscription_id": new_subscription, "end_reason": "BAD"}),
        )
        .await;
    assert_eq!(malformed["data"]["reason"], "invalid_params");

    assert_eq!(
        wire.error("session.prune", json!({})).await["data"]["reason"],
        "invalid_params"
    );
    assert_eq!(
        wire.error("session.prune", json!({"filters": {"bogus": 1}}))
            .await["data"]["reason"],
        "invalid_params"
    );
    let pruned = wire.result("session.prune", json!({"filters": {}})).await;
    assert!(pruned["deleted"].is_number());
}

#[tokio::test]
async fn automation_goal_loop_heartbeat_and_command_observe() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let server = RpcServer::with_profile_backend_without_idle_poller(root.clone());
    let mut wire = Wire::connect(server).await;
    let sid = wire
        .result("session.create", json!({"source": "tui"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let goal = wire
        .result(
            "session.automation",
            json!({
                "session_id": sid,
                "kind": "goal",
                "call": "set",
                "args": ["ship it"],
                "kwargs": {"max_turns": 5}
            }),
        )
        .await;
    let goal_state: Value = serde_json::from_str(goal["state"].as_str().unwrap()).unwrap();
    assert_eq!(goal_state["goal"], "ship it");
    assert_eq!(goal_state["status"], "active");
    assert_eq!(goal_state["max_turns"], 5);
    assert!(goal["value"]["__state__"].is_string());

    let added = wire
        .result(
            "session.automation",
            json!({"session_id": sid, "kind": "goal", "call": "add_subgoal", "args": ["test it"]}),
        )
        .await;
    assert_eq!(added["value"], "test it");
    let removed = wire
        .result(
            "session.automation",
            json!({"session_id": sid, "kind": "goal", "call": "remove_subgoal", "args": [9]}),
        )
        .await;
    assert_eq!(removed["error"]["type"], "IndexError");
    assert!(
        removed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("index out of range")
    );
    let paused = wire
        .result(
            "session.automation",
            json!({"session_id": sid, "kind": "goal", "call": "pause", "kwargs": {"reason": "user-paused"}}),
        )
        .await;
    let paused_state: Value = serde_json::from_str(paused["state"].as_str().unwrap()).unwrap();
    assert_eq!(paused_state["status"], "paused");
    let cleared = wire
        .result(
            "session.automation",
            json!({"session_id": sid, "kind": "goal", "call": "clear"}),
        )
        .await;
    assert!(cleared["state"].is_null());

    let loop_set = wire
        .result(
            "session.automation",
            json!({
                "session_id": sid,
                "kind": "loop",
                "call": "set",
                "args": ["check queue"],
                "kwargs": {"interval_seconds": 60, "times": 1}
            }),
        )
        .await;
    assert!(loop_set["value"]["__state__"].is_string());
    let fired = wire
        .result(
            "session.automation",
            json!({"session_id": sid, "kind": "loop", "call": "fire_tick"}),
        )
        .await;
    assert!(
        fired["value"]
            .as_str()
            .unwrap()
            .starts_with("[/loop wakeup #1")
    );
    let completed = wire
        .result(
            "session.automation",
            json!({"session_id": sid, "kind": "loop", "call": "complete_tick", "args": ["nothing new"]}),
        )
        .await;
    assert_eq!(completed["value"]["status"], "done");
    assert_eq!(completed["value"]["stopped"], true);

    let heartbeat = wire
        .result(
            "session.automation",
            json!({"session_id": sid, "kind": "heartbeat", "call": "set", "args": ["pulse", 60]}),
        )
        .await;
    let heartbeat_state: Value =
        serde_json::from_str(heartbeat["state"].as_str().unwrap()).unwrap();
    assert_eq!(heartbeat_state["interval_seconds"], 60);
    let cleared_heartbeat = wire
        .result(
            "session.automation",
            json!({"session_id": sid, "kind": "heartbeat", "call": "clear"}),
        )
        .await;
    assert_eq!(cleared_heartbeat["value"], true);
    let unknown = wire
        .error(
            "session.automation",
            json!({"session_id": sid, "kind": "goal", "call": "_save"}),
        )
        .await;
    assert_eq!(unknown["message"], "invalid_params");

    let observed = wire
        .result(
            "command.observe",
            json!({"session_id": sid, "name": "history", "arg": ""}),
        )
        .await;
    assert_eq!(observed, json!({"queued": true}));
    let version = wire
        .result(
            "command.observe",
            json!({"session_id": sid, "name": "version", "arg": ""}),
        )
        .await;
    assert_eq!(version, json!({"queued": true}));
    let refused = wire
        .error(
            "command.observe",
            json!({"session_id": sid, "name": "fortune", "arg": ""}),
        )
        .await;
    assert_eq!(refused["data"]["reason"], "unsupported_command");
}

#[tokio::test]
async fn profiles_assets_tools_config_and_reload_controls() {
    use hermes_config::document::{get_path, parse_document};
    use hermes_config::profile_config::read_config;

    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  provider: openai\nmcp_servers:\n  demo:\n    command: demo-mcp\n  tracker:\n    command: tracker\n    env:\n      TOKEN: ${TRACKER_TOKEN}\n",
    )
    .unwrap();
    let server = RpcServer::with_profile_backend(root.clone());
    let mut wire = Wire::connect(server).await;
    let sid = wire
        .result("session.create", json!({"source": "cli"}))
        .await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_eq!(wire.error("profiles.create", json!({})).await["code"], 4061);
    let created = wire
        .result(
            "profiles.create",
            json!({"name": "scout", "description": "A scout profile", "soul": "Be helpful", "no_skills": true}),
        )
        .await;
    assert_eq!(created["ok"], true);
    assert_eq!(created["name"], "scout");
    assert_eq!(created["soul_written"], true);
    let scout_dir = root.join("profiles").join("scout");
    assert!(scout_dir.is_dir());
    assert!(scout_dir.join("SOUL.md").is_file());
    let duplicate = wire
        .error("profiles.create", json!({"name": "scout"}))
        .await;
    assert_eq!(duplicate["code"], 4062);

    let described = wire
        .result("profiles.describe", json!({"name": "scout"}))
        .await;
    assert_eq!(described["name"], "scout");
    assert_eq!(described["description"], "A scout profile");
    assert_eq!(described["soul"], "Be helpful");
    assert!(described["model"].is_object());
    assert!(described["skills"].is_array());
    assert!(described["toolsets"].is_array());
    assert!(described["mcp_servers"].is_array());
    assert_eq!(described["toolsets_pinned"], false);
    assert_eq!(
        wire.error("profiles.describe", json!({"name": "missing"}))
            .await["code"],
        4064
    );

    let configured = wire
        .result(
            "profiles.configure",
            json!({
                "name": "scout",
                "soul": "New soul",
                "description": "Updated",
                "ui_meta": {"shared-room": {"messages": ["one"]}},
                "ui_meta_expected_revisions": {"shared-room": 0},
                "enabled_toolsets": ["terminal"],
                "disabled_skills": ["old-skill"],
                "enabled_mcp_servers": ["tracker"]
            }),
        )
        .await;
    assert_eq!(configured["ok"], true);
    assert_eq!(configured["applied"]["ui_meta"], true);
    assert_eq!(configured["applied"]["ui_meta_revisions"]["shared-room"], 1);
    assert_eq!(configured["applied"]["soul"], true);
    assert_eq!(configured["applied"]["description"], true);
    assert_eq!(configured["applied"]["toolsets"], true);
    assert_eq!(configured["applied"]["skills"], true);
    assert_eq!(configured["applied"]["mcp_servers"], true);
    assert_eq!(
        std::fs::read_to_string(scout_dir.join("SOUL.md")).unwrap(),
        "New soul"
    );
    let scout_config = read_config(&scout_dir).unwrap();
    let scout_doc = parse_document(&scout_config).unwrap();
    assert_eq!(
        get_path(&scout_doc, "platform_toolsets.cli").unwrap(),
        Some(&json!(["terminal"]))
    );
    assert_eq!(
        get_path(&scout_doc, "mcp_servers.tracker.enabled").unwrap(),
        Some(&json!(true))
    );
    assert!(scout_config.contains("${TRACKER_TOKEN}"));
    assert!(!scout_config.contains("demo-mcp"));

    let stale = wire
        .result(
            "profiles.configure",
            json!({
                "name": "scout",
                "ui_meta": {"shared-room": {"messages": ["stale"]}},
                "ui_meta_expected_revisions": {"shared-room": 0}
            }),
        )
        .await;
    assert_eq!(stale["ok"], false);
    assert_eq!(stale["applied"]["ui_meta"], false);
    assert_eq!(
        stale["applied"]["ui_meta_conflicts"]["shared-room"]["actual"],
        1
    );

    let asset_data = format!("data:image/png;base64,{}", b64(&png_bytes()));
    let asset = wire
        .result(
            "profiles.set_asset",
            json!({"name": "scout", "asset": "avatar", "data": asset_data}),
        )
        .await;
    assert_eq!(asset["ok"], true);
    assert!(asset["size"].as_u64().unwrap() > 0);
    let fetched = wire
        .result("profiles.get_asset", json!({"name": "scout"}))
        .await;
    assert_eq!(fetched["found"], true);
    assert_eq!(fetched["mime"], "image/png");
    let cleared = wire
        .result(
            "profiles.set_asset",
            json!({"name": "scout", "clear": true}),
        )
        .await;
    assert_eq!(cleared["removed"], 1);
    assert_eq!(
        wire.result("profiles.get_asset", json!({"name": "scout"}))
            .await["found"],
        false
    );
    assert_eq!(
        wire.error(
            "profiles.set_asset",
            json!({"name": "scout", "data": "not-base64!!"})
        )
        .await["code"],
        4068
    );
    assert_eq!(
        wire.error(
            "profiles.set_asset",
            json!({"name": "scout", "asset": "banner", "data": asset_data})
        )
        .await["code"],
        4066
    );

    let listed = wire
        .result("profiles.list", json!({"include_sessions": false}))
        .await;
    let scout_row = listed["profiles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "scout")
        .unwrap();
    assert_eq!(scout_row["ui_meta_revisions"]["shared-room"], 1);
    assert_eq!(scout_row["has_avatar"], false);

    // tools.show reads the launch config (pinned via profiles.configure default).
    let pinned = wire
        .result(
            "profiles.configure",
            json!({"name": "default", "enabled_toolsets": ["terminal"]}),
        )
        .await;
    assert_eq!(pinned["ok"], true);
    let shown = wire.result("tools.show", json!({"session_id": sid})).await;
    let sections: Vec<String> = shown["sections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|section| section["name"].as_str().unwrap().to_owned())
        .collect();
    assert!(
        sections.iter().any(|name| name == "terminal"),
        "{sections:?}"
    );
    assert!(!sections.iter().any(|name| name == "file"), "{sections:?}");
    assert!(shown["total"].as_u64().unwrap() >= 1);

    let configured_tools = wire
        .result(
            "tools.configure",
            json!({"action": "enable", "names": ["terminal", "demo:run", "bogus"]}),
        )
        .await;
    assert_eq!(configured_tools["changed"], json!(["terminal", "demo:run"]));
    assert_eq!(configured_tools["unknown"], json!(["bogus"]));
    assert!(
        configured_tools["enabled_toolsets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "terminal")
    );
    let missing = wire
        .result(
            "tools.configure",
            json!({"action": "disable", "names": ["missing:tool"]}),
        )
        .await;
    assert_eq!(missing["missing_servers"], json!(["missing"]));
    assert_eq!(missing["changed"], json!([]));
    let disabled = wire
        .result(
            "tools.configure",
            json!({"action": "disable", "names": ["terminal"], "session_id": sid}),
        )
        .await;
    assert_eq!(disabled["reset"], true);
    assert!(
        !disabled["enabled_toolsets"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "terminal")
    );
    assert_eq!(
        wire.error(
            "tools.configure",
            json!({"action": "toggle", "names": ["terminal"]})
        )
        .await["code"],
        4017
    );
    assert_eq!(
        wire.error("tools.configure", json!({"action": "enable", "names": []}))
            .await["code"],
        4018
    );

    std::fs::write(root.join(".env"), "TUI_RELOAD_PROBE=one\n").unwrap();
    let first_reload = wire.result("reload.env", json!({"session_id": sid})).await;
    assert!(first_reload["updated"].as_u64().unwrap() >= 1);
    assert_eq!(
        wire.result("reload.env", json!({"session_id": sid})).await,
        json!({"updated": 0})
    );
    std::fs::write(root.join(".env"), "TUI_RELOAD_PROBE=two\n").unwrap();
    assert_eq!(
        wire.result("reload.env", json!({"session_id": sid})).await,
        json!({"updated": 1})
    );
    assert_eq!(
        wire.error("reload.env", json!({})).await["data"]["reason"],
        "invalid_params"
    );

    let confirm = wire.result("reload.mcp", json!({"session_id": sid})).await;
    assert_eq!(confirm["status"], "confirm_required");
    assert!(
        confirm["message"]
            .as_str()
            .unwrap()
            .contains("/reload mcp now")
    );
    let reloaded = wire
        .result("reload.mcp", json!({"session_id": sid, "confirm": true}))
        .await;
    assert_eq!(reloaded["status"], "reloaded");
    assert!(reloaded["loaded_rev"].is_string());
    assert_eq!(reloaded["session"], "applied");
    assert!(
        reloaded["session_servers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|name| name == "demo")
    );
    let always = wire
        .result(
            "reload.mcp",
            json!({"session_id": sid, "confirm": true, "always": true}),
        )
        .await;
    assert_eq!(always["status"], "reloaded");
    let raw = read_config(&root).unwrap();
    let doc = parse_document(&raw).unwrap();
    assert_eq!(
        get_path(&doc, "approvals.mcp_reload_confirm").unwrap(),
        Some(&json!(false))
    );
    let no_confirm_needed = wire.result("reload.mcp", json!({"session_id": sid})).await;
    assert_eq!(no_confirm_needed["status"], "reloaded");

    let agents = wire.result("agents.list", json!({})).await;
    assert!(agents["processes"].is_array());
}

#[tokio::test]
async fn reactions_insights_delegation_and_handoff_flow() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  provider: openai\nplatforms:\n  telegram:\n    enabled: true\n    home_channel:\n      chat_id: \"42\"\n      name: Home\n  slack:\n    enabled: true\n",
    )
    .unwrap();
    let server = RpcServer::with_profile_backend(root.clone());
    let mut wire = Wire::connect(server).await;
    let sid = wire.result("session.create", seeded_session_params()).await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();

    let reacted = wire
        .result(
            "message.react",
            json!({"session_id": sid, "newest_role": "user", "emoji": "👍"}),
        )
        .await;
    assert!(reacted["row_id"].is_i64());
    assert_eq!(reacted["reactions"][0]["emoji"], "👍");
    assert_eq!(reacted["reactions"][0]["author"], "user");
    let cleared = wire
        .result(
            "message.react",
            json!({"session_id": sid, "row_id": reacted["row_id"], "emoji": null}),
        )
        .await;
    assert_eq!(cleared["reactions"], json!([]));
    assert_eq!(
        wire.error("message.react", json!({"session_id": sid, "emoji": "👍"}))
            .await["code"],
        4023
    );
    assert_eq!(
        wire.error(
            "message.react",
            json!({"session_id": sid, "newest_role": "user", "emoji": " "})
        )
        .await["code"],
        4024
    );
    assert_eq!(
        wire.error(
            "message.react",
            json!({"session_id": sid, "newest_role": "user", "emoji": "👍", "author": "bot"})
        )
        .await["code"],
        4025
    );
    assert_eq!(
        wire.error(
            "message.react",
            json!({"session_id": sid, "row_id": 999999, "emoji": "👍"})
        )
        .await["code"],
        4040
    );

    let insights = wire.result("insights.get", json!({"days": 30})).await;
    assert_eq!(insights["days"], 30);
    assert!(insights["sessions"].is_number());
    assert!(insights["messages"].is_number());

    let status = wire.result("delegation.status", json!({})).await;
    assert_eq!(status["paused"], false);
    assert!(status["active"].is_array());
    assert!(status["max_spawn_depth"].is_number());
    assert!(status["max_concurrent_children"].is_number());
    assert_eq!(
        wire.result("delegation.pause", json!({"paused": true}))
            .await,
        json!({"paused": true})
    );
    assert_eq!(
        wire.result("delegation.status", json!({})).await["paused"],
        true
    );
    assert_eq!(
        wire.result("delegation.pause", json!({"paused": false}))
            .await,
        json!({"paused": false})
    );
    assert_eq!(
        wire.error("delegation.pause", json!({"paused": "yes"}))
            .await["data"]["reason"],
        "invalid_params"
    );

    let queued = wire
        .result(
            "handoff.request",
            json!({"session_id": sid, "platform": "telegram"}),
        )
        .await;
    assert_eq!(
        queued,
        json!({
            "queued": true,
            "session_key": sid,
            "platform": "telegram",
            "home_name": "Home"
        })
    );
    assert_eq!(
        wire.result("handoff.state", json!({"session_id": sid}))
            .await,
        json!({"state": "pending", "platform": "telegram", "error": ""})
    );
    let again = wire
        .error(
            "handoff.request",
            json!({"session_id": sid, "platform": "telegram"}),
        )
        .await;
    assert_eq!(again["data"]["reason"], "session_busy");
    assert!(
        again["message"]
            .as_str()
            .unwrap()
            .contains("already in flight")
    );
    let failed = wire
        .result(
            "handoff.fail",
            json!({"session_id": sid, "error": "timeout"}),
        )
        .await;
    assert_eq!(failed, json!({"failed": true, "state": "failed"}));
    let state = wire
        .result("handoff.state", json!({"session_id": sid}))
        .await;
    assert_eq!(state["state"], "failed");
    assert_eq!(state["error"], "timeout");
    assert_eq!(
        wire.result("handoff.fail", json!({"session_id": sid}))
            .await,
        json!({"failed": false, "state": "failed"})
    );

    let unknown_platform = wire
        .error(
            "handoff.request",
            json!({"session_id": sid, "platform": "notreal"}),
        )
        .await;
    assert_eq!(unknown_platform["data"]["reason"], "invalid_params");
    assert_eq!(unknown_platform["data"]["field"], "platform");
    assert!(
        unknown_platform["message"]
            .as_str()
            .unwrap()
            .contains("unknown platform")
    );
    let disabled = wire
        .error(
            "handoff.request",
            json!({"session_id": sid, "platform": "discord"}),
        )
        .await;
    assert!(
        disabled["message"]
            .as_str()
            .unwrap()
            .contains("not configured/enabled")
    );
    let no_home = wire
        .error(
            "handoff.request",
            json!({"session_id": sid, "platform": "slack"}),
        )
        .await;
    assert!(
        no_home["message"]
            .as_str()
            .unwrap()
            .contains("no home channel")
    );
}
