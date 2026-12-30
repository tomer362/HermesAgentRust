#![forbid(unsafe_code)]

//! End-to-end coverage for slice-4 local stores: learning graph/node mutations, Inbox,
//! pet local store/render, prompt-admission controls (including restart recovery), and the
//! a2a/kanban queue producers.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::{TokenUsage, TurnEvent};
use hermes_rpc::RpcServer;
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use hermes_rpc::transport::serve_stdio;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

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
            let _ = serve_stdio(server, server_read, server_write).await;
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
            if frame.get("method").and_then(Value::as_str) == Some("event") {
                self.events.push(frame);
                continue;
            }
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

    async fn wait_event(&mut self, event_type: &str) -> Value {
        if let Some(index) = self
            .events
            .iter()
            .position(|frame| frame["params"]["type"].as_str() == Some(event_type))
        {
            return self.events.remove(index);
        }
        loop {
            let frame = self.read_frame().await;
            if frame["params"]["type"].as_str() == Some(event_type) {
                return frame;
            }
        }
    }
}

fn profile_dir(dir: &tempfile::TempDir) -> PathBuf {
    let root = dir.path().join("home");
    std::fs::create_dir_all(&root).unwrap();
    root
}

struct ImmediateRunner;

#[async_trait]
impl TurnRunner for ImmediateRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
        }
    }

    async fn run(
        &self,
        _request: TurnRunRequest,
        _events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        Ok(TurnOutcome {
            response: "ok".to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

struct ControlledRunner {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl TurnRunner for ControlledRunner {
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
        if request.text.contains("slow") {
            let _ = events
                .send(TurnEvent::Text {
                    delta: "partial".to_owned(),
                })
                .await;
            self.started.notify_one();
            tokio::select! {
                _ = cancel.cancelled() => {
                    return Err(TurnFailure {
                        cancelled: true,
                        message: "turn cancelled".to_owned(),
                        transcript: None,
                    });
                }
                _ = self.release.notified() => {}
            }
        }
        Ok(TurnOutcome {
            response: "released".to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

fn controlled_server(root: PathBuf) -> (RpcServer, Arc<Notify>, Arc<Notify>) {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let runner = Arc::new(ControlledRunner {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    });
    (RpcServer::new(root, runner), started, release)
}

fn png_bytes(width: u32, height: u32) -> Vec<u8> {
    let image =
        hermes_tools::image_codec::RgbaImage::solid(width, height, [10, 20, 30, 255]).unwrap();
    hermes_tools::image_codec::encode_png(&image).unwrap()
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn write_pet(root: &Path, slug: &str, display_name: &str, sheet: &[u8]) {
    let directory = root.join("pets").join(slug);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("spritesheet.png"), sheet).unwrap();
    std::fs::write(
        directory.join("pet.json"),
        json!({
            "id": slug,
            "displayName": display_name,
            "description": "test pet",
            "spritesheetPath": "spritesheet.png",
        })
        .to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn learning_graph_frames_and_node_mutations() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    for (name, related) in [("learned", "other"), ("other", "")] {
        let skill_dir = root.join("skills").join(name);
        std::fs::create_dir_all(&skill_dir).unwrap();
        let related_line = if related.is_empty() {
            String::new()
        } else {
            format!("related_skills: [{related}]\n")
        };
        std::fs::write(
            skill_dir.join("SKILL.md"),
            format!(
                "---\nname: {name}\ncategory: demo\n{related_line}---\n# {name}\nUse this learned skill.\n"
            ),
        )
        .unwrap();
    }
    std::fs::write(
        root.join("skills/.usage.json"),
        json!({
            "learned": {"use_count": 2, "created_by": "agent", "state": "active", "pinned": false},
            "other": {"use_count": 1, "created_by": "learn"},
            "unused": {"use_count": 0}
        })
        .to_string(),
    )
    .unwrap();
    std::fs::create_dir_all(root.join("memories")).unwrap();
    std::fs::write(
        root.join("memories/MEMORY.md"),
        "Rust memory about learned\n§\nSecond memory",
    )
    .unwrap();
    std::fs::write(root.join("memories/USER.md"), "User profile fact").unwrap();

    let server = RpcServer::with_profile_backend(root.clone());
    let mut wire = Wire::connect(server).await;

    let frames = wire
        .result(
            "learning.frames",
            json!({"cols": 80, "rows": 24, "frames": 4}),
        )
        .await;
    assert_eq!(frames["frames"].as_array().unwrap().len(), 4);
    assert_eq!(frames["count"], 5);
    assert_eq!(frames["cols"], 80);
    assert_eq!(frames["axis"]["start"].as_str().is_some(), true);
    assert_eq!(frames["legend"].as_array().unwrap().len(), 2);
    assert!(
        frames["summary"][0]
            .as_str()
            .unwrap()
            .contains("2 learned skills")
    );
    assert!(frames["frames"][0]["grid"].is_array());
    let bad_frames = wire
        .result(
            "learning.frames",
            json!({"cols": "nope", "rows": 24, "frames": 3}),
        )
        .await;
    assert_eq!(bad_frames["frames"].as_array().unwrap().len(), 48);
    assert_eq!(bad_frames["cols"], 80);

    let detail = wire
        .result("learning.detail", json!({"id": "learned"}))
        .await;
    assert_eq!(detail["ok"], true);
    assert_eq!(detail["kind"], "skill");
    assert!(
        detail["content"]
            .as_str()
            .unwrap()
            .contains("Use this learned skill")
    );
    let missing = wire.result("learning.detail", json!({"id": "nope"})).await;
    assert_eq!(missing["ok"], false);
    assert!(missing["message"].as_str().unwrap().contains("not found"));

    let graph = hermes_tools::learning::build_graph(&root);
    let memory_id = graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["kind"] == "memory")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let detail_memory = wire
        .result("learning.detail", json!({"id": memory_id}))
        .await;
    assert_eq!(detail_memory["kind"], "memory");
    assert_eq!(detail_memory["content"], "Rust memory about learned");

    let edited = wire
        .result(
            "learning.edit",
            json!({"id": memory_id, "content": "Updated memory"}),
        )
        .await;
    assert_eq!(edited["ok"], true, "{edited}");
    let memory_text = std::fs::read_to_string(root.join("memories/MEMORY.md")).unwrap();
    assert!(memory_text.contains("Updated memory"));
    assert!(memory_text.contains("Second memory"));

    let edited_skill = wire
        .result(
            "learning.edit",
            json!({
                "id": "learned",
                "content": "---\nname: learned\ndescription: Learned skill edited.\n---\n# Learned\nEdited body.\n"
            }),
        )
        .await;
    assert_eq!(edited_skill["ok"], true, "{edited_skill}");
    assert!(
        std::fs::read_to_string(root.join("skills/learned/SKILL.md"))
            .unwrap()
            .contains("Edited body")
    );

    let deleted = wire.result("learning.delete", json!({"id": "other"})).await;
    assert_eq!(deleted["ok"], true, "{deleted}");
    assert!(!root.join("skills/other").exists());
    assert!(root.join("skills/.archive/other/SKILL.md").is_file());

    let graph2 = hermes_tools::learning::build_graph(&root);
    let updated_memory_id = graph2["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|node| node["kind"] == "memory")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let deleted_memory = wire
        .result("learning.delete", json!({"id": updated_memory_id}))
        .await;
    assert_eq!(deleted_memory["ok"], true, "{deleted_memory}");
    assert!(
        !std::fs::read_to_string(root.join("memories/MEMORY.md"))
            .unwrap()
            .contains("Rust memory about learned")
    );
}

#[tokio::test]
async fn inbox_list_and_read_over_cron_markers() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    for (id, content) in [("inbox-old", "old result"), ("inbox-new", "new result")] {
        let parsed = id.parse().unwrap();
        hermes_sqlite::seed_session(
            root.clone(),
            hermes_sqlite::SeedSession {
                id: parsed,
                source: "cron".to_owned(),
                cwd: None,
                title: None,
                model: None,
                provider: None,
                parent_session_id: None,
                system_prompt: None,
                messages: Vec::new(),
                origin_json: None,
                profile_name: None,
            },
        )
        .await
        .unwrap();
        assert!(
            hermes_sqlite::file_cron_inbox(
                &root,
                id,
                &format!("job-{id}"),
                &format!("Job {id}"),
                content,
                if id == "inbox-old" { 100.0 } else { 200.0 },
            )
            .unwrap()
        );
    }
    let server = RpcServer::with_profile_backend(root.clone());
    let mut wire = Wire::connect(server).await;

    let listed = wire.result("inbox.list", json!({"limit": 10})).await;
    assert_eq!(listed["unread_count"], 2);
    let items = listed["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["session_id"], "inbox-new");
    assert_eq!(items[0]["job_name"], "Job inbox-new");
    assert_eq!(items[0]["preview"], "new result");
    assert_eq!(items[0]["unread"], true);
    assert_eq!(items[0]["running"], true);

    let limited = wire.result("inbox.list", json!({"limit": 1})).await;
    assert_eq!(limited["items"].as_array().unwrap().len(), 1);
    assert_eq!(limited["unread_count"], 2);
    let bad_limit = wire.error("inbox.list", json!({"limit": 0})).await;
    assert_eq!(bad_limit["code"], 4001);
    assert_eq!(bad_limit["data"]["reason"], "invalid_params");

    let read = wire
        .result("inbox.read", json!({"session_id": "inbox-new"}))
        .await;
    assert_eq!(read, json!({"session_id": "inbox-new", "unread": false}));
    let listed = wire.result("inbox.list", json!({})).await;
    assert_eq!(listed["unread_count"], 1);
    assert_eq!(listed["items"][0]["unread"], false);
    let unread = wire
        .result(
            "inbox.read",
            json!({"session_id": "inbox-new", "read": false}),
        )
        .await;
    assert_eq!(unread["unread"], true);
    let missing = wire
        .error("inbox.read", json!({"session_id": "nope"}))
        .await;
    assert_eq!(missing["data"]["reason"], "not_found");
    let mismatched = wire.error("inbox.list", json!({"profile": "other"})).await;
    assert_eq!(mismatched["message"], "profile_mismatch");
}

#[tokio::test]
async fn pet_local_store_info_cells_gallery_rename_scale_remove_and_export() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let sheet = png_bytes(192, 208);
    write_pet(&root, "boba", "Boba", &sheet);
    let server = RpcServer::with_profile_backend(root.clone());
    let mut wire = Wire::connect(server).await;

    let off = wire.result("pet.info", json!({})).await;
    assert_eq!(off, json!({"enabled": false}));
    let local_gallery = wire.result("pet.gallery", json!({"localOnly": true})).await;
    assert_eq!(local_gallery["enabled"], false);
    assert_eq!(local_gallery["pets"][0]["slug"], "boba");
    assert_eq!(local_gallery["pets"][0]["installed"], true);

    let selected = wire.result("pet.select", json!({"slug": "boba"})).await;
    assert_eq!(
        selected,
        json!({"ok": true, "slug": "boba", "displayName": "Boba"})
    );
    let meta = wire.result("pet.info.meta", json!({})).await;
    assert_eq!(meta["enabled"], true);
    assert_eq!(meta["slug"], "boba");
    assert_eq!(meta["scale"], 0.33);
    let revision = meta["spritesheetRevision"].as_str().unwrap().to_owned();
    assert!(revision.contains(':'));

    let info = wire.result("pet.info", json!({})).await;
    assert_eq!(info["enabled"], true);
    assert_eq!(info["slug"], "boba");
    assert_eq!(info["mime"], "image/png");
    assert_eq!(info["frameW"], 192);
    assert_eq!(info["frameH"], 208);
    assert_eq!(info["spritesheetBase64"], b64(&sheet));
    assert_eq!(info["stateRows"][0], "idle");
    let known = wire
        .result("pet.info", json!({"knownRevision": revision}))
        .await;
    assert_eq!(known["spritesheetUnchanged"], true);
    assert!(known.get("spritesheetBase64").is_none());

    let cells = wire
        .result(
            "pet.cells",
            json!({"state": "idle", "cols": 16, "graphics": false}),
        )
        .await;
    assert_eq!(cells["enabled"], true);
    assert_eq!(cells["cols"], 16);
    let frames = cells["frames"].as_array().unwrap();
    assert_eq!(frames.len(), 1);
    let rows = frames[0].as_array().unwrap();
    assert!(!rows.is_empty());
    assert_eq!(rows[0].as_array().unwrap().len(), 16);
    assert_eq!(rows[0][0].as_array().unwrap().len(), 8);

    let thumb = wire.result("pet.thumb", json!({"slug": "boba"})).await;
    assert_eq!(thumb["ok"], true);
    assert!(
        thumb["dataUri"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,")
    );

    let exported = wire.result("pet.export", json!({"slug": "boba"})).await;
    assert_eq!(exported["ok"], true);
    assert_eq!(exported["filename"], "boba.zip");
    let zip = {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(exported["zipBase64"].as_str().unwrap())
            .unwrap()
    };
    assert!(zip.starts_with(b"PK\x03\x04"));

    let scaled = wire.result("pet.scale", json!({"scale": 5})).await;
    assert_eq!(scaled, json!({"ok": true, "scale": 3.0}));
    let bad_scale = wire.error("pet.scale", json!({"scale": "warm"})).await;
    assert_eq!(bad_scale["code"], 4004);
    assert!(
        bad_scale["message"]
            .as_str()
            .unwrap()
            .contains("not a number")
    );

    let renamed = wire
        .result("pet.rename", json!({"slug": "boba", "name": "Boba Two"}))
        .await;
    assert_eq!(
        renamed,
        json!({"ok": true, "slug": "boba-two", "displayName": "Boba Two"})
    );
    assert!(root.join("pets/boba-two/spritesheet.png").is_file());
    let meta = wire.result("pet.info.meta", json!({})).await;
    assert_eq!(meta["slug"], "boba-two");
    let missing_name = wire.error("pet.rename", json!({"slug": "boba-two"})).await;
    assert_eq!(missing_name["code"], 4004);
    assert_eq!(missing_name["message"], "missing name");

    let disabled = wire.result("pet.disable", json!({})).await;
    assert_eq!(disabled, json!({"ok": true}));
    let off = wire.result("pet.info", json!({})).await;
    assert_eq!(off, json!({"enabled": false}));

    let removed = wire.result("pet.remove", json!({"slug": "boba-two"})).await;
    assert_eq!(removed, json!({"ok": true, "slug": "boba-two"}));
    assert!(!root.join("pets/boba-two").exists());
    let missing = wire.result("pet.remove", json!({"slug": "boba-two"})).await;
    assert_eq!(missing, json!({"ok": false, "slug": "boba-two"}));
    let missing_slug = wire.error("pet.select", json!({})).await;
    assert_eq!(missing_slug["code"], 4004);
    assert_eq!(missing_slug["message"], "missing slug");
}

#[tokio::test]
async fn prompt_admission_controls_receipt_cancel_steer_replace_and_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let (server, started, _release) = controlled_server(root.clone());
    let mut wire = Wire::connect(server).await;
    let created = wire.result("session.create", json!({})).await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    // Started admission: receipt, foreign restart normalization, resolve_unknown, cancel.
    let submitted = wire
        .result(
            "prompt.submit",
            json!({
                "session_id": sid,
                "text": "slow task",
                "submission_id": "adm-1",
            }),
        )
        .await;
    assert_eq!(submitted["status"], "streaming");
    assert_eq!(submitted["admission_id"], "adm-1");
    started.notified().await;
    let receipt = wire
        .result(
            "prompt.receipt",
            json!({"session_id": sid, "admission_id": "adm-1"}),
        )
        .await;
    assert_eq!(receipt["admission_id"], "adm-1");
    assert_eq!(receipt["status"], "started");
    assert_eq!(receipt["ref"]["session_id"], sid);
    assert_eq!(receipt["execution_generation"], 1);
    let snapshot = wire
        .result("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(snapshot["inflight"]["admission_id"], "adm-1");

    // Steer-queued while the started turn runs.
    let queued = wire
        .result(
            "prompt.submit",
            json!({
                "session_id": sid,
                "text": "follow-up",
                "submission_id": "q-1",
                "queued": true,
            }),
        )
        .await;
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["admission_id"], "q-1");
    let snapshot = wire
        .result("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(snapshot["queued"]["admission_id"], "q-1");
    let queued_receipt = wire
        .result(
            "prompt.receipt",
            json!({"session_id": sid, "admission_id": "q-1"}),
        )
        .await;
    assert_eq!(queued_receipt["status"], "queued");

    let steered = wire
        .result(
            "prompt.steer_queued",
            json!({"session_id": sid, "admission_id": "q-1"}),
        )
        .await;
    assert_eq!(steered["status"], "started");
    assert_eq!(steered["outcome"], Value::Null);
    let replay = wire
        .result(
            "prompt.steer_queued",
            json!({"session_id": sid, "admission_id": "q-1"}),
        )
        .await;
    assert_eq!(replay, steered);

    // Replace a second queued admission at the FIFO tail.
    let replaced_old = wire
        .result(
            "prompt.submit",
            json!({
                "session_id": sid,
                "text": "first",
                "submission_id": "old-1",
                "queued": true,
            }),
        )
        .await;
    assert_eq!(replaced_old["status"], "queued");
    let replaced = wire
        .result(
            "prompt.replace_queued",
            json!({
                "session_id": sid,
                "admission_id": "old-1",
                "submission_id": "edit-1",
                "text": "first, edited",
            }),
        )
        .await;
    assert_eq!(replaced["status"], "queued");
    assert_eq!(replaced["admission_id"], "edit-1");
    let old = wire
        .result(
            "prompt.receipt",
            json!({"session_id": sid, "admission_id": "old-1"}),
        )
        .await;
    assert_eq!(old["status"], "terminal");
    assert_eq!(old["outcome"], "cancelled");
    let old_completion = wire.wait_event("message.complete").await;
    assert_eq!(old_completion["params"]["payload"]["admission_id"], "old-1");
    assert_eq!(old_completion["params"]["payload"]["outcome"], "cancelled");
    let retried = wire
        .result(
            "prompt.replace_queued",
            json!({
                "session_id": sid,
                "admission_id": "old-1",
                "submission_id": "edit-1",
                "text": "first, edited",
            }),
        )
        .await;
    assert_eq!(retried["admission_id"], "edit-1");
    let snapshot = wire
        .result("session.resume", json!({"session_id": sid}))
        .await;
    assert_eq!(snapshot["queued"]["user"], "first, edited");
    assert_eq!(snapshot["queued"]["admission_id"], "edit-1");
    let cancelled_edit = wire
        .result(
            "prompt.cancel",
            json!({"session_id": sid, "admission_id": "edit-1"}),
        )
        .await;
    assert_eq!(cancelled_edit["status"], "terminal");
    assert_eq!(cancelled_edit["outcome"], "cancelled");
    let edit_completion = wire.wait_event("message.complete").await;
    assert_eq!(
        edit_completion["params"]["payload"]["admission_id"],
        "edit-1"
    );

    let cancelled = wire
        .result(
            "prompt.cancel",
            json!({"session_id": sid, "admission_id": "adm-1"}),
        )
        .await;
    assert_eq!(cancelled["status"], "terminal");
    assert_eq!(cancelled["outcome"], "interrupted");
    let completion = wire.wait_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["status"], "interrupted");
    assert_eq!(completion["params"]["payload"]["admission_id"], "adm-1");
    let steered_receipt = wire
        .result(
            "prompt.receipt",
            json!({"session_id": sid, "admission_id": "q-1"}),
        )
        .await;
    assert_eq!(steered_receipt["status"], "terminal");
    assert_eq!(steered_receipt["outcome"], "interrupted");

    // A completed turn stores an exact receipt result when include_result is requested.
    let submitted = wire
        .result(
            "prompt.submit",
            json!({"session_id": sid, "text": "normal", "submission_id": "done-1"}),
        )
        .await;
    assert_eq!(submitted["status"], "streaming");
    let completion = wire.wait_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["status"], "complete");
    let done = wire
        .result(
            "prompt.receipt",
            json!({"session_id": sid, "admission_id": "done-1", "include_result": true}),
        )
        .await;
    assert_eq!(done["status"], "terminal");
    assert_eq!(done["outcome"], "completed");
    assert_eq!(done["result"]["text"], "released");
    assert!(done["usage"].is_object());

    // Unknown handling across an owner restart.
    let (server_a, started_a, release_a) = controlled_server(root.clone());
    let mut wire_a = Wire::connect(server_a).await;
    let created = wire_a.result("session.create", json!({})).await;
    let sid_a = created["session_id"].as_str().unwrap().to_owned();
    wire_a
        .result(
            "prompt.submit",
            json!({"session_id": sid_a, "text": "slow lost", "submission_id": "lost-1"}),
        )
        .await;
    started_a.notified().await;
    let server_b = RpcServer::new(root.clone(), Arc::new(ImmediateRunner));
    let mut wire_b = Wire::connect(server_b).await;
    let unknown = wire_b
        .result(
            "prompt.receipt",
            json!({"session_id": sid_a, "admission_id": "lost-1"}),
        )
        .await;
    assert_eq!(unknown["status"], "unknown");
    let generation = unknown["execution_generation"].as_i64().unwrap();
    let stale = wire_b
        .error(
            "prompt.resolve_unknown",
            json!({
                "session_id": sid_a,
                "admission_id": "lost-1",
                "execution_generation": generation + 9,
            }),
        )
        .await;
    assert_eq!(stale["data"]["reason"], "stale_generation");
    let resolved = wire_b
        .result(
            "prompt.resolve_unknown",
            json!({
                "session_id": sid_a,
                "admission_id": "lost-1",
                "execution_generation": generation,
            }),
        )
        .await;
    assert_eq!(resolved["status"], "terminal");
    assert_eq!(resolved["outcome"], "interrupted");
    let again = wire_b
        .result(
            "prompt.resolve_unknown",
            json!({
                "session_id": sid_a,
                "admission_id": "lost-1",
                "execution_generation": generation,
            }),
        )
        .await;
    assert_eq!(again["outcome"], "interrupted");
    release_a.notify_one();
    let cancelled_unknown = wire_b
        .result(
            "prompt.cancel",
            json!({"session_id": sid_a, "admission_id": "lost-1"}),
        )
        .await;
    assert_eq!(cancelled_unknown["outcome"], "interrupted");
    let missing = wire_b
        .error(
            "prompt.receipt",
            json!({"session_id": sid_a, "admission_id": "nope"}),
        )
        .await;
    assert_eq!(missing["data"]["reason"], "not_found");
}

#[tokio::test]
async fn a2a_forward_and_kanban_run_producers() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let server = RpcServer::new(root.clone(), Arc::new(ImmediateRunner));
    let mut wire = Wire::connect(server).await;

    let forward = wire
        .result(
            "a2a.forward",
            json!({
                "agent": "agent-1",
                "tenant": "tenant-1",
                "peer": "peer-1",
                "context_id": "ctx-1",
                "input_id": "input-1",
                "text": "hello",
            }),
        )
        .await;
    let sid = forward["session_id"].as_str().unwrap().to_owned();
    assert!(sid.starts_with("a2a_"));
    assert_eq!(forward["admission_id"], "input-1");
    assert_eq!(forward["status"], "started");
    assert_eq!(forward["result"], Value::Null);
    let completion = wire.wait_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["text"], "ok");
    let retried = wire
        .result(
            "a2a.forward",
            json!({
                "agent": "agent-1",
                "tenant": "tenant-1",
                "peer": "peer-1",
                "context_id": "ctx-1",
                "input_id": "input-1",
                "text": "hello",
            }),
        )
        .await;
    assert_eq!(retried["session_id"], sid);
    assert_eq!(retried["status"], "terminal");
    assert_eq!(retried["result"]["text"], "ok");
    let bad = wire.error("a2a.forward", json!({"agent": "agent-1"})).await;
    assert_eq!(bad["data"]["reason"], "invalid_params");

    // Kanban: create/claim a running task on the profile board, then admit its card.
    let store = hermes_sqlite::KanbanStore::open(&root).unwrap();
    let actor = hermes_sqlite::KanbanActor::operator("test");
    let created = store
        .create_task(
            "default",
            &actor,
            hermes_sqlite::NewTask {
                title: "Card one".to_owned(),
                assignee: "default".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
    let task_id = created.task.id.clone();
    let run = store
        .claim_task("default", &task_id, "default", "lock-1", None)
        .unwrap();
    let claimed = wire
        .result(
            "kanban.run",
            json!({
                "board": "default",
                "task_id": task_id,
                "run_id": run.id,
                "claim_lock": "lock-1",
            }),
        )
        .await;
    let kanban_sid = claimed["session_id"].as_str().unwrap().to_owned();
    assert!(kanban_sid.starts_with("kanban_"));
    assert_eq!(claimed["receipt"]["status"], "started");
    let completion = wire.wait_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["text"], "ok");
    let retried = wire
        .result(
            "kanban.run",
            json!({
                "board": "default",
                "task_id": task_id,
                "run_id": run.id,
                "claim_lock": "lock-1",
            }),
        )
        .await;
    assert_eq!(retried["session_id"], kanban_sid);
    assert_eq!(retried["receipt"]["status"], "terminal");
    assert_eq!(retried["receipt"]["outcome"], "completed");
    let stale = wire
        .error(
            "kanban.run",
            json!({
                "board": "default",
                "task_id": task_id,
                "run_id": run.id,
                "claim_lock": "wrong-lock",
            }),
        )
        .await;
    assert_eq!(stale["data"]["reason"], "stale_kanban_claim");
    let bad_claim = wire
        .error(
            "kanban.run",
            json!({
                "board": "../bad",
                "task_id": task_id,
                "run_id": run.id,
                "claim_lock": "lock-1",
            }),
        )
        .await;
    assert_eq!(bad_claim["data"]["reason"], "invalid_kanban_claim");
}
