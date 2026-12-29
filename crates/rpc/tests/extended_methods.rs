#![forbid(unsafe_code)]

//! End-to-end coverage for the extended RPC methods: foreign history browser,
//! spawn trees, workspace/verification facts, host/setup probes, paste collapse,
//! seeded/branched sessions, manual compression, side agents, skill execution,
//! plugin finalize messages on close, inflight/queued resume snapshots, richer
//! status rendering and resolved skin payloads.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{Message, TokenUsage, TurnEvent};
use hermes_rpc::RpcServer;
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use hermes_rpc::side_agent::SideAgentRunner;
use hermes_rpc::transport::serve_stdio;
use hermes_runtime::{Session as _, compaction::Compaction};
use hermes_sqlite::SqliteSession;
use hermes_sqlite::foreign_sessions::ForeignRoots;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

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

    async fn wait_event(&mut self, mut matches: impl FnMut(&Value) -> bool) -> Value {
        loop {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some("event")
                && matches(&frame["params"])
            {
                return frame["params"].clone();
            }
        }
    }

    async fn wait_completions(&mut self, count: usize) -> Vec<Value> {
        let mut out = Vec::new();
        while out.len() < count {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some("event")
                && frame["params"]["type"] == "message.complete"
            {
                out.push(frame["params"]["payload"].clone());
            }
        }
        out
    }
}

fn write_fixture(dir: &tempfile::TempDir, steps: &str) -> PathBuf {
    let path = dir.path().join("fixture.json");
    std::fs::write(&path, steps).expect("write fixture");
    path
}

#[tokio::test]
async fn foreign_sessions_list_preview_import_and_idempotency() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    let claude_root = dir.path().join("claude");
    let project = claude_root.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let cwd = serde_json::to_string(workspace.to_str().unwrap()).unwrap();
    let log = project.join("session.jsonl");
    std::fs::write(
        &log,
        format!(
            concat!(
                r#"{{"type":"summary","summary":"Claude Summary"}}"#,
                "\n",
                r#"{{"type":"user","cwd":{cwd},"sessionId":"claude-9","message":{{"role":"user","content":"Hello browser"}}}}"#,
                "\n",
                r#"{{"type":"assistant","message":{{"role":"assistant","content":"Hi from Claude"}}}}"#,
                "\n",
            ),
            cwd = cwd
        ),
    )
    .unwrap();
    let roots = ForeignRoots {
        claude: Some(claude_root),
        codex: Some(dir.path().join("codex")),
    };
    let server = RpcServer::with_profile_backend(root.clone()).with_foreign_roots(roots);
    let mut wire = Wire::connect(server).await;

    let page = wire
        .result("session.foreign.list", json!({"source": "claude"}))
        .await;
    let rows = page["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{page}");
    assert_eq!(rows[0]["source"], "claude");
    assert_eq!(rows[0]["label"], "Claude Code");
    assert_eq!(rows[0]["title"], "Claude Summary");
    assert_eq!(rows[0]["turn_count"], 2);
    assert_eq!(rows[0]["excerpt"], "Hello browser");
    assert_eq!(page["next_offset"], Value::Null);
    assert!(page["host"].is_string());
    assert_eq!(page["unreadable"], 0);
    assert!(rows[0].get("path").is_none(), "never expose server paths");
    let handle = rows[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(handle.len(), 64);

    let bad_source = wire
        .error("session.foreign.list", json!({"source": "other"}))
        .await;
    assert_eq!(bad_source["code"], -32602);
    let bad_page = wire
        .error("session.foreign.list", json!({"limit": 0}))
        .await;
    assert_eq!(bad_page["code"], -32602);

    let preview = wire
        .result("session.foreign.preview", json!({"id": handle}))
        .await;
    assert_eq!(preview["total"], 2);
    assert_eq!(preview["truncated"], false);
    assert_eq!(preview["already_imported"], Value::Null);
    assert_eq!(preview["messages"][0]["role"], "user");
    assert_eq!(preview["messages"][0]["content"], "Hello browser");
    assert_eq!(preview["messages"][1]["content"], "Hi from Claude");
    assert_eq!(preview["cwd"], workspace.to_str().unwrap());

    let short = wire
        .error("session.foreign.preview", json!({"id": "short"}))
        .await;
    assert_eq!(short["code"], -32602);

    let imported = wire
        .result("session.foreign.import", json!({"id": handle}))
        .await;
    assert_eq!(imported["already_imported"], false);
    let session_id = imported["session_id"].as_str().unwrap().to_owned();

    let preview_after = wire
        .result("session.foreign.preview", json!({"id": handle}))
        .await;
    assert_eq!(preview_after["already_imported"], session_id);
    let imported_again = wire
        .result("session.foreign.import", json!({"id": handle}))
        .await;
    assert_eq!(imported_again["session_id"], session_id);
    assert_eq!(imported_again["already_imported"], true);

    let resumed = wire
        .result("session.resume", json!({"session_id": session_id}))
        .await;
    assert_eq!(resumed["message_count"], 2);
    assert_eq!(resumed["messages"][0]["text"], "Hello browser");
    assert_eq!(resumed["messages"][1]["text"], "Hi from Claude");
    assert_eq!(resumed["info"]["title"], "Claude Summary");
    assert_eq!(resumed["info"]["cwd"], workspace.to_str().unwrap());
    assert_eq!(resumed["info"]["stored_session_id"], session_id);
}

#[tokio::test]
async fn spawn_tree_save_list_load_and_root_confinement() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    let server = RpcServer::with_profile_backend(root.clone());
    let mut wire = Wire::connect(server).await;

    let missing = wire
        .error("spawn_tree.save", json!({"subagents": []}))
        .await;
    assert_eq!(missing["code"], 4000);
    assert_eq!(missing["message"], "subagents list required");

    let saved = wire
        .result(
            "spawn_tree.save",
            json!({
                "session_id": "sess/one",
                "subagents": [
                    {"subagent_id": "a", "status": "completed"},
                    {"subagent_id": "b", "status": "failed"}
                ],
                "started_at": 1700000000.0,
                "finished_at": 1700000001.0,
                "label": "nightly"
            }),
        )
        .await;
    let path = saved["path"].as_str().unwrap().to_owned();
    assert!(Path::new(&path).is_file(), "{saved}");
    assert!(path.contains("spawn-trees"));
    assert!(path.ends_with("20231114T221321.json"), "{path}");
    assert_eq!(saved["session_id"], "sess/one");

    let listed = wire
        .result("spawn_tree.list", json!({"session_id": "sess/one"}))
        .await;
    let entries = listed["entries"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{listed}");
    assert_eq!(entries[0]["path"], path);
    assert_eq!(entries[0]["count"], 2);
    assert_eq!(entries[0]["label"], "nightly");
    assert_eq!(entries[0]["finished_at"], 1700000001.0);

    let loaded = wire.result("spawn_tree.load", json!({"path": path})).await;
    assert_eq!(loaded["session_id"], "sess/one");
    assert_eq!(loaded["label"], "nightly");
    assert_eq!(loaded["subagents"].as_array().unwrap().len(), 2);

    let missing_path = wire.error("spawn_tree.load", json!({})).await;
    assert_eq!(missing_path["code"], 4000);

    let outside = dir.path().join("outside.json");
    std::fs::write(&outside, "{\"session_id\":\"x\"}").unwrap();
    let refused = wire
        .error(
            "spawn_tree.load",
            json!({"path": outside.to_str().unwrap()}),
        )
        .await;
    assert_eq!(refused["code"], 4030, "{refused}");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("outside spawn-trees root")
    );

    let not_object = root.join("spawn-trees/sess/one/bad.json");
    std::fs::create_dir_all(not_object.parent().unwrap()).unwrap();
    std::fs::write(&not_object, "[1,2]").unwrap();
    let bad = wire
        .error(
            "spawn_tree.load",
            json!({"path": not_object.to_str().unwrap()}),
        )
        .await;
    assert_eq!(bad["code"], 5000);
    assert_eq!(
        bad["message"],
        "spawn_tree.load failed: snapshot is not a JSON object"
    );

    let legacy = root.join("spawn-trees/legacy/run.json");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(
        &legacy,
        json!({"session_id":"legacy","subagents":[{"subagent_id":"x"}],"finished_at":1700000005.0})
            .to_string(),
    )
    .unwrap();
    let legacy_list = wire
        .result("spawn_tree.list", json!({"session_id": "legacy"}))
        .await;
    assert_eq!(legacy_list["entries"][0]["count"], 1);
    assert_eq!(legacy_list["entries"][0]["finished_at"], 1700000005.0);
}

#[tokio::test]
async fn workspace_facts_verification_machine_facts_and_paste_collapse() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("config.yaml"), "agent:\n  verify_on_stop: true\n").unwrap();
    let project = dir.path().join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("Cargo.toml"), "[package]\nname=\"demo\"\n").unwrap();
    std::fs::write(
        project.join("package.json"),
        "{\"scripts\":{\"test\":\"vitest\",\"lint\":\"eslint .\"}}",
    )
    .unwrap();
    std::fs::write(project.join("pnpm-lock.yaml"), "lockfileVersion: 9\n").unwrap();
    std::fs::write(
        project.join("pyproject.toml"),
        "[tool.pytest.ini_options]\n",
    )
    .unwrap();
    std::fs::write(project.join("AGENTS.md"), "# Agent\n").unwrap();
    let server = RpcServer::with_profile_backend(root.clone());
    let mut wire = Wire::connect(server).await;

    let facts = wire
        .result("project.facts", json!({"cwd": project.to_str().unwrap()}))
        .await;
    let facts = &facts["facts"];
    assert!(facts.is_object(), "{facts}");
    assert!(facts["root"].as_str().unwrap().ends_with("project"));
    let manifests: Vec<&str> = facts["manifests"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(manifests.contains(&"Cargo.toml"), "{manifests:?}");
    assert!(manifests.contains(&"package.json"), "{manifests:?}");
    assert!(!manifests.contains(&"AGENTS.md"), "{manifests:?}");
    let managers: Vec<&str> = facts["packageManagers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(managers, ["pnpm"]);
    let verify: Vec<&str> = facts["verifyCommands"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(verify.contains(&"pnpm run test"), "{verify:?}");
    assert!(verify.contains(&"pnpm run lint"), "{verify:?}");
    assert!(verify.contains(&"pytest"), "{verify:?}");
    assert_eq!(facts["contextFiles"], json!(["AGENTS.md"]));

    let empty = dir.path().join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let none = wire
        .result("project.facts", json!({"cwd": empty.to_str().unwrap()}))
        .await;
    assert_eq!(none["facts"], Value::Null);

    let unverified = wire
        .result(
            "verification.status",
            json!({"session_id": "s1", "cwd": project.to_str().unwrap()}),
        )
        .await;
    assert_eq!(unverified["verification"]["status"], "unverified");
    assert_eq!(unverified["verification"]["session_id"], "s1");

    let recorded = hermes_sqlite::verification_evidence::record_terminal_result(
        &root,
        "pytest -q",
        &project,
        "s1",
        0,
        "1 passed",
        None,
    );
    assert!(recorded.is_some());
    let passed = wire
        .result(
            "verification.status",
            json!({"session_key": "s1", "cwd": project.to_str().unwrap()}),
        )
        .await;
    assert_eq!(passed["verification"]["status"], "passed", "{passed}");
    assert_eq!(
        passed["verification"]["evidence"]["canonical_command"],
        "pytest"
    );

    let machine = wire.result("machine.facts", json!({})).await;
    let info = machine["machine"].as_object().unwrap();
    assert!(info["os_family"].is_string());
    assert!(info["native_arch"].is_string());
    assert!(info["wsl"].is_boolean());
    assert!(info["container"].is_boolean());
    assert!(matches!(
        machine["machine_kind"].as_str(),
        Some("Mac" | "PC" | "computer")
    ));
    assert_eq!(machine["has_nvidia_gpu"], false);
    assert!(machine.get("full_name").is_none());
    let extra = wire.error("machine.facts", json!({"extra": true})).await;
    assert_eq!(extra["code"], 4000);

    let empty_paste = wire.error("paste.collapse", json!({"text": ""})).await;
    assert_eq!(empty_paste["code"], 4004);
    let first = wire
        .result("paste.collapse", json!({"text": "one\ntwo\nthree"}))
        .await;
    let first_path = first["path"].as_str().unwrap().to_owned();
    assert_eq!(first["lines"], 3);
    assert!(
        first["placeholder"]
            .as_str()
            .unwrap()
            .starts_with("[Pasted text #1: 3 lines \u{2192} "),
        "{first}"
    );
    assert_eq!(
        std::fs::read_to_string(&first_path).unwrap(),
        "one\ntwo\nthree"
    );
    assert!(Path::new(&first_path).starts_with(root.join("pastes")));
    let second = wire.result("paste.collapse", json!({"text": "four"})).await;
    assert_eq!(second["lines"], 1);
    assert!(second["placeholder"].as_str().unwrap().contains("#2:"));
    assert_ne!(second["path"], first["path"]);
}

#[tokio::test]
async fn setup_status_and_runtime_check_use_profile_provider_config() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("config.yaml"),
        concat!(
            "model:\n",
            "  default: local-model\n",
            "  provider: local-test\n",
            "providers:\n",
            "  local-test:\n",
            "    name: Local Test\n",
            "    api: http://127.0.0.1:9999/v1\n",
            "    api_key: test-key\n",
            "    model: local-model\n",
            "  missing-test:\n",
            "    name: Missing Test\n",
            "    api: https://example.invalid/v1\n",
            "    key_env: HERMES_RPC_TEST_UNSET_KEY_ENV\n",
            "    model: missing-model\n",
        ),
    )
    .unwrap();
    let server = RpcServer::with_profile_backend(root.clone());
    let mut wire = Wire::connect(server).await;

    let status = wire.result("setup.status", json!({})).await;
    assert_eq!(status["provider_configured"], true, "{status}");
    let ghost = wire
        .result("setup.status", json!({"profile": "ghost"}))
        .await;
    assert_eq!(ghost["ok"], false);
    assert!(ghost["error"].as_str().unwrap().contains("does not exist"));

    let ready = wire.result("setup.runtime_check", json!({})).await;
    assert_eq!(ready["ok"], true, "{ready}");
    assert_eq!(ready["provider"], "local-test");
    assert_eq!(ready["model"], "local-model");
    assert_eq!(ready["free_tier_route"], false);

    let explicit = wire
        .result("setup.runtime_check", json!({"provider": "local-test"}))
        .await;
    assert_eq!(explicit["ok"], true, "{explicit}");
    let missing = wire
        .result("setup.runtime_check", json!({"provider": "missing-test"}))
        .await;
    assert_eq!(missing["ok"], false, "{missing}");
    assert!(
        missing["error"]
            .as_str()
            .unwrap()
            .contains("No usable credentials found for")
    );
    let unknown = wire
        .result(
            "setup.runtime_check",
            json!({"provider": "totally-unknown"}),
        )
        .await;
    assert_eq!(unknown["ok"], false, "{unknown}");
    let ghost_profile = wire
        .result("setup.runtime_check", json!({"profile": "ghost"}))
        .await;
    assert_eq!(ghost_profile["ok"], false);
    assert_eq!(ghost_profile["profile"], "ghost");
}

#[tokio::test]
async fn session_create_seeds_parent_branch_and_manual_compress() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    let fixture = dir.path().join("compress-fixture.json");
    std::fs::write(
        &fixture,
        json!([{"summary": "## Goal\nCompressed summary"}]).to_string(),
    )
    .unwrap();
    let server = RpcServer::with_fixture(root.clone(), fixture);
    let mut wire = Wire::connect(server).await;

    let parent = wire
        .result(
            "session.create",
            json!({
                "title": "Parent",
                "messages": [
                    {"role": "user", "text": "hello seed"},
                    {"role": "assistant", "content": "hi seed"},
                    {"role": "system", "content": "ignored system"}
                ]
            }),
        )
        .await;
    assert_eq!(parent["message_count"], 2, "{parent}");
    assert_eq!(parent["messages"][0]["role"], "user");
    assert_eq!(parent["messages"][0]["text"], "hello seed");
    assert_eq!(parent["messages"][1]["text"], "hi seed");
    let parent_id = parent["session_id"].as_str().unwrap().to_owned();

    let child = wire
        .result(
            "session.create",
            json!({
                "parent_session_id": parent_id,
                "messages": [
                    {"role": "user", "content": "child seed"},
                    {"role": "assistant", "content": "child reply"}
                ]
            }),
        )
        .await;
    let child_id = child["session_id"].as_str().unwrap().to_owned();
    assert_eq!(child["info"]["title"], "Parent (branch)");
    assert_eq!(child["message_count"], 2);
    let resumed_child = wire
        .result("session.resume", json!({"session_id": child_id}))
        .await;
    assert_eq!(resumed_child["messages"][0]["text"], "child seed");

    let long_user = format!("user question {}", "a".repeat(6000));
    let long_assistant = format!("assistant reply {}", "b".repeat(6000));
    let compressible = wire
        .result(
            "session.create",
            json!({
                "title": "Compressible",
                "messages": [
                    {"role": "user", "content": format!("{long_user} 1")},
                    {"role": "assistant", "content": format!("{long_assistant} 1")},
                    {"role": "user", "content": format!("{long_user} 2")},
                    {"role": "assistant", "content": format!("{long_assistant} 2")}
                ]
            }),
        )
        .await;
    let compress_id = compressible["session_id"].as_str().unwrap().to_owned();

    let preview = wire
        .result(
            "slash.exec",
            json!({"session_id": compress_id, "command": "/compress --preview"}),
        )
        .await;
    assert!(
        preview["output"]
            .as_str()
            .unwrap()
            .contains("Preview \u{2014} no changes made."),
        "{preview}"
    );
    let history_before = wire
        .result("session.history", json!({"session_id": compress_id}))
        .await;
    assert_eq!(history_before["count"], 4);

    let compressed = wire
        .result(
            "session.compress",
            json!({"session_id": compress_id, "focus_topic": "topic"}),
        )
        .await;
    assert_eq!(compressed["status"], "compressed", "{compressed}");
    assert_eq!(compressed["compressed"], true, "{compressed}");
    assert!(
        compressed["summary"]["headline"]
            .as_str()
            .unwrap()
            .starts_with("Compressed:"),
        "{compressed}"
    );
    assert!(compressed["after_messages"].as_u64().unwrap() < 4);
    assert!(
        compressed["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["text"]
                .as_str()
                .is_some_and(|text| text.contains("Compressed summary")))
    );
    let resumed = wire
        .result("session.resume", json!({"session_id": compress_id}))
        .await;
    assert!(resumed["messages"].as_array().unwrap().iter().any(|row| {
        row["text"]
            .as_str()
            .is_some_and(|text| text.contains("Compressed summary"))
    }));

    let parsed: hermes_contracts::SessionId = compress_id.parse().unwrap();
    let session = SqliteSession::open(root.clone(), parsed, true)
        .await
        .unwrap();
    let stored: Option<Compaction> = session.compaction().await.unwrap();
    let stored = stored.expect("persisted compaction");
    assert_eq!(stored.covered, 4);
    assert!(stored.messages.iter().any(|message| {
        match message {
            Message::Assistant { content, .. } => content.contains("Compressed summary"),
            Message::AssistantToolCalls { content, .. } => content
                .as_deref()
                .is_some_and(|text| text.contains("Compressed summary")),
            Message::User { content } | Message::Tool { content, .. } => {
                content.contains("Compressed summary")
            }
        }
    }));

    let busy_runner = RpcServer::with_fixture(
        dir.path().join("other-profile"),
        write_fixture(&dir, r#"[{"summary":"x"}]"#),
    );
    let mut other_wire = Wire::connect(busy_runner).await;
    let seeded = other_wire
        .result(
            "session.create",
            json!({
                "messages": [
                    {"role": "user", "content": "a"},
                    {"role": "assistant", "content": "b"},
                    {"role": "user", "content": "c"},
                    {"role": "assistant", "content": "d"}
                ]
            }),
        )
        .await;
    let sid = seeded["session_id"].as_str().unwrap().to_owned();
    let slash_preview = other_wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/compress --preview"}),
        )
        .await;
    assert!(
        slash_preview["output"]
            .as_str()
            .unwrap()
            .contains("Preview \u{2014} no changes made.")
    );
}

type SideCall = (String, String, Option<String>, String);

struct RecordingSideAgent {
    calls: Arc<Mutex<Vec<SideCall>>>,
}

#[async_trait]
impl SideAgentRunner for RecordingSideAgent {
    async fn run(
        &self,
        task: &str,
        session_id: &str,
        system_prompt: Option<&str>,
        user_prompt: &str,
    ) -> Result<String, String> {
        self.calls.lock().unwrap().push((
            task.to_owned(),
            session_id.to_owned(),
            system_prompt.map(str::to_owned),
            user_prompt.to_owned(),
        ));
        if user_prompt.contains("fail-side") {
            Err("boom".to_owned())
        } else {
            Ok("side answer".to_owned())
        }
    }
}

#[tokio::test]
async fn prompt_btw_background_skill_execution_and_slash_compress() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    let skill_dir = root.join("skills/demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo-skill\ndescription: Demo skill\n---\n# Demo\nFollow the demo steps.\n",
    )
    .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(RecordingSideAgent {
        calls: Arc::clone(&calls),
    });
    let server = RpcServer::with_profile_backend(root.clone()).with_side_agent(runner);
    let mut wire = Wire::connect(server).await;

    let created = wire
        .result(
            "session.create",
            json!({
                "title": "Side",
                "messages": [
                    {"role": "user", "content": "Earlier question"},
                    {"role": "assistant", "content": "Earlier answer"}
                ]
            }),
        )
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let btw = wire
        .result(
            "prompt.btw",
            json!({"session_id": sid, "text": "What did we discuss?"}),
        )
        .await;
    let btw_task = btw["task_id"].as_str().unwrap().to_owned();
    assert!(btw_task.starts_with("btw_"), "{btw}");
    let btw_event = wire
        .wait_event(|params| params["type"] == "btw.complete")
        .await;
    assert_eq!(btw_event["payload"]["task_id"], btw_task);
    assert_eq!(btw_event["payload"]["text"], "side answer");
    assert_eq!(btw_event["payload"]["question"], "What did we discuss?");
    {
        let calls = calls.lock().unwrap();
        let (task, session_id, system, user) = &calls[0];
        assert_eq!(task, "side_question");
        assert_eq!(session_id, &sid);
        assert!(system.as_deref().unwrap().contains("quick SIDE question"));
        assert!(user.contains("USER: Earlier question"), "{user}");
        assert!(user.contains("ASSISTANT: Earlier answer"), "{user}");
        assert!(
            user.contains("Side question: What did we discuss?"),
            "{user}"
        );
    }

    let background = wire
        .result(
            "prompt.background",
            json!({"session_id": sid, "text": "do background work"}),
        )
        .await;
    let bg_task = background["task_id"].as_str().unwrap().to_owned();
    assert!(bg_task.starts_with("background_"), "{background}");
    let bg_event = wire
        .wait_event(|params| params["type"] == "background.complete")
        .await;
    assert_eq!(bg_event["payload"]["task_id"], bg_task);
    assert_eq!(bg_event["payload"]["text"], "side answer");
    {
        let calls = calls.lock().unwrap();
        let (task, _, system, user) = &calls[1];
        assert_eq!(task, "background");
        assert!(system.is_none());
        assert_eq!(user, "do background work");
    }

    let failing = wire
        .result(
            "prompt.background",
            json!({"session_id": sid, "text": "fail-side please"}),
        )
        .await;
    assert!(
        failing["task_id"]
            .as_str()
            .unwrap()
            .starts_with("background_")
    );
    let fail_event = wire
        .wait_event(|params| {
            params["type"] == "background.complete" && params["payload"]["text"] == "error: boom"
        })
        .await;
    assert_eq!(fail_event["payload"]["text"], "error: boom");

    let missing_text = wire
        .error("prompt.btw", json!({"session_id": sid, "text": "  "}))
        .await;
    assert_eq!(missing_text["code"], 4012);

    let slash = wire
        .result(
            "slash.exec",
            json!({"session_id": sid, "command": "/demo-skill do the thing"}),
        )
        .await;
    assert_eq!(slash["type"], "send", "{slash}");
    let message = slash["message"].as_str().unwrap();
    assert!(
        message.contains("[IMPORTANT: The user has invoked the \"demo-skill\" skill"),
        "{message}"
    );
    assert!(message.contains("Follow the demo steps."), "{message}");
    assert!(
        message.contains("The user has provided the following instruction alongside the skill invocation: do the thing"),
        "{message}"
    );
    assert_eq!(slash["notice"], "Using skill demo-skill");

    let dispatched = wire
        .result(
            "command.dispatch",
            json!({"name": "demo-skill", "arg": "again", "session_id": sid}),
        )
        .await;
    assert_eq!(dispatched["type"], "send", "{dispatched}");
    assert!(
        dispatched["message"]
            .as_str()
            .unwrap()
            .contains("instruction alongside the skill invocation: again")
    );
    let unknown = wire
        .error(
            "command.dispatch",
            json!({"name": "not-a-skill", "session_id": sid}),
        )
        .await;
    assert_eq!(unknown["code"], 4018);
    assert!(
        unknown["message"]
            .as_str()
            .unwrap()
            .contains("not a quick/plugin/bundle/skill command")
    );
}

struct BlockingRunner {
    finalized: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl TurnRunner for BlockingRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
        }
    }

    async fn run(
        &self,
        request: TurnRunRequest,
        events: mpsc::Sender<TurnEvent>,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        if request.text == "queued task" {
            return Ok(TurnOutcome {
                response: "queued done".to_owned(),
                usage: TokenUsage::default(),
                model: "fake-model".to_owned(),
                provider: "fake".to_owned(),
                transcript: Some(vec![
                    Message::User {
                        content: "queued task".to_owned(),
                    },
                    Message::Assistant {
                        content: "queued done".to_owned(),
                        reasoning: Vec::new(),
                    },
                ]),
            });
        }
        let _ = events
            .send(TurnEvent::Text {
                delta: "partial ".to_owned(),
            })
            .await;
        cancel.cancelled().await;
        Err(TurnFailure {
            cancelled: true,
            message: "turn cancelled".to_owned(),
            transcript: Some(vec![Message::User {
                content: request.text,
            }]),
        })
    }

    async fn invoke_hook(&self, name: &str, payload: Value) -> Vec<Value> {
        if name == "on_session_finalize" {
            if let Some(session_id) = payload.get("session_id").and_then(Value::as_str) {
                self.finalized.lock().unwrap().push(session_id.to_owned());
            }
            return vec![Value::String("finalize note".to_owned())];
        }
        Vec::new()
    }
}

#[tokio::test]
async fn resume_inflight_queued_close_finalize_status_and_skin_events() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("config.yaml"), "display:\n  skin: default\n").unwrap();
    let finalized = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(BlockingRunner {
        finalized: Arc::clone(&finalized),
    });
    let server = RpcServer::new(root.clone(), runner);
    let mut wire = Wire::connect(server.clone()).await;

    let created = wire
        .result("session.create", json!({"title": "Inflight"}))
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();
    assert_eq!(created["info"]["title"], "Inflight");

    let submitted = wire
        .result("prompt.submit", json!({"session_id": sid, "text": "work"}))
        .await;
    assert_eq!(submitted["status"], "streaming");
    let delta = wire
        .wait_event(|params| {
            params["type"] == "message.delta" && params["payload"]["text"] == "partial "
        })
        .await;
    assert_eq!(delta["payload"]["text"], "partial ");

    let running = wire
        .result("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(running["status"], "working", "{running}");
    assert_eq!(running["running"], true);
    assert_eq!(running["inflight"]["user"], "work");
    assert_eq!(running["inflight"]["assistant"], "partial ");
    assert_eq!(running["inflight"]["streaming"], true);
    assert_eq!(running["queued"], Value::Null);
    assert_eq!(running["auto_continue"], Value::Null);

    let queued = wire
        .result(
            "prompt.submit",
            json!({"session_id": sid, "text": "queued task", "queued": true}),
        )
        .await;
    assert_eq!(queued["status"], "queued");
    let with_queue = wire
        .result("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(with_queue["queued"]["user"], "queued task");
    let busy_compress = wire
        .error("session.compress", json!({"session_id": sid}))
        .await;
    assert_eq!(busy_compress["code"], 4009, "{busy_compress}");

    let interrupted = wire
        .result("session.interrupt", json!({"session_id": sid}))
        .await;
    assert_eq!(interrupted["status"], "interrupted");
    let completions = wire.wait_completions(1).await;
    assert_eq!(completions[0]["status"], "interrupted", "{completions:?}");
    let after_interrupt = wire
        .result("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(after_interrupt["inflight"], Value::Null);
    assert_eq!(after_interrupt["queued"], Value::Null);

    let status = wire
        .result("session.status", json!({"session_id": sid}))
        .await;
    let output = status["output"].as_str().unwrap();
    for marker in [
        &format!("Session: {sid}"),
        "Title: Inflight",
        "Model: fake-model (fake)",
        "CWD:",
        "Messages:",
        "Status: idle",
        "Tokens:",
        "API calls:",
        "Total tokens:",
        "Context:",
        "Compressions:",
        "Created:",
        "Last activity:",
    ] {
        assert!(output.contains(marker), "missing {marker} in {output}");
    }

    let closed = wire
        .result("session.close", json!({"session_id": sid}))
        .await;
    assert_eq!(closed["closed"], true);
    assert_eq!(closed["messages"], json!(["finalize note"]));
    assert_eq!(finalized.lock().unwrap().as_slice(), [sid.as_str()]);

    // Skin config + gateway.ready payload + global skin.changed broadcast.
    let skin_dir = root.join("skins");
    std::fs::create_dir_all(&skin_dir).unwrap();
    std::fs::write(
        skin_dir.join("ocean.yaml"),
        "description: Ocean\ncolors:\n  accent: \"#00aaff\"\nbranding:\n  help_header: Ocean Help\n",
    )
    .unwrap();
    let set_skin = wire
        .result("config.set", json!({"key": "skin", "value": "ocean"}))
        .await;
    assert_eq!(set_skin["key"], "skin");
    assert_eq!(set_skin["value"], "ocean");
    let get_skin = wire.result("config.get", json!({"key": "skin"})).await;
    assert_eq!(get_skin["value"], "ocean");

    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    tokio::spawn(async move {
        let _ = serve_stdio(server, server_read, server_write).await;
    });
    let (client_read, client_write) = tokio::io::split(client_io);
    let mut second = Wire {
        reader: BufReader::new(client_read),
        writer: client_write,
        next_id: 1,
    };
    let ready = second.read_frame().await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    assert_eq!(ready["params"]["payload"]["change_events"], true);
    let skin = &ready["params"]["payload"]["skin"];
    assert_eq!(skin["name"], "ocean");
    assert_eq!(skin["description"], "Ocean");
    assert_eq!(skin["colors"]["accent"], "#00aaff");
    assert_eq!(skin["help_header"], "Ocean Help");
    assert!(skin["branding"].is_object());

    wire.result("config.set", json!({"key": "skin", "value": "forest"}))
        .await;
    let changed = second
        .wait_event(|params| params["type"] == "skin.changed")
        .await;
    assert_eq!(changed["payload"]["name"], "forest");
}
