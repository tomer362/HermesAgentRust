#![forbid(unsafe_code)]

//! End-to-end coverage for slice-4 injectable seams: pet backend (gallery/install/generation/
//! hatch), managed-worker process proof and durable receipts, and preview.restart side agent.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_rpc::pets::{
    PetBackend, PetDraft, PetGenerateRequest, PetHatchOutcome, PetHatchRequest,
};
use hermes_rpc::side_agent::SideAgentRunner;
use hermes_rpc::transport::serve_stdio;
use hermes_rpc::{RpcServer, WorkerProbeRefusal, WorkerProcessProbe};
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

fn png_bytes(width: u32, height: u32, color: [u8; 4]) -> Vec<u8> {
    let image = hermes_tools::image_codec::RgbaImage::solid(width, height, color).unwrap();
    hermes_tools::image_codec::encode_png(&image).unwrap()
}

fn b64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn write_pet_dir(root: &Path, slug: &str, display_name: &str, generated: bool, sheet: &[u8]) {
    let directory = root.join("pets").join(slug);
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(directory.join("spritesheet.png"), sheet).unwrap();
    std::fs::write(
        directory.join("pet.json"),
        json!({
            "id": slug,
            "displayName": display_name,
            "description": "remote pet",
            "spritesheetPath": "spritesheet.png",
            "createdBy": if generated { "generator" } else { "" },
        })
        .to_string(),
    )
    .unwrap();
}

struct FakePetBackend;

#[async_trait]
impl PetBackend for FakePetBackend {
    fn manifest(&self, _profile_root: &Path, local_only: bool) -> Result<Vec<Value>, String> {
        if local_only {
            return Ok(Vec::new());
        }
        Ok(vec![json!({
            "slug": "remote-pet",
            "displayName": "Remote Pet",
            "spritesheetUrl": "https://petdex.dev/assets/curated/remote.webp",
        })])
    }

    fn install(&self, profile_root: &Path, slug: &str) -> Result<(), String> {
        if slug != "remote-pet" {
            return Err(format!("pet '{slug}' is not in the petdex manifest"));
        }
        let sheet = png_bytes(192, 208, [120, 80, 200, 255]);
        write_pet_dir(profile_root, slug, "Remote Pet", false, &sheet);
        Ok(())
    }

    fn thumbnail_source(&self, _profile_root: &Path, url: &str) -> Result<Vec<u8>, String> {
        if url.contains("petdex.dev") {
            Ok(png_bytes(192, 208, [70, 90, 120, 255]))
        } else {
            Err("unexpected url".to_owned())
        }
    }

    fn generation_status(&self, _profile_root: &Path) -> (bool, Vec<Value>) {
        (
            true,
            vec![json!({"name": "nous", "label": "Nous Portal", "default": true})],
        )
    }

    async fn generate_drafts(
        &self,
        _profile_root: &Path,
        request: &PetGenerateRequest,
    ) -> Result<Vec<PetDraft>, String> {
        let sheet = png_bytes(192, 208, [220, 120, 40, 255]);
        let data_uri = format!("data:image/png;base64,{}", b64(&sheet));
        Ok((0..request.count)
            .map(|index| PetDraft {
                index,
                data_uri: data_uri.clone(),
            })
            .collect())
    }

    async fn hatch(
        &self,
        _profile_root: &Path,
        request: &PetHatchRequest,
    ) -> Result<PetHatchOutcome, String> {
        Ok(PetHatchOutcome {
            slug: request.slug.clone(),
            display_name: request.display_name.clone(),
            spritesheet: png_bytes(192, 208, [30, 200, 90, 255]),
            warnings: vec![json!("preview warning")],
            progress: vec![json!({"event": "compose", "detail": ""})],
        })
    }
}

struct FakeProbe;

impl WorkerProcessProbe for FakeProbe {
    fn probe(&self, pid: u32, birth: f64) -> Result<(), WorkerProbeRefusal> {
        if pid == 4242 && (birth - 1.5).abs() < f64::EPSILON {
            Ok(())
        } else if pid == 4343 {
            Err(WorkerProbeRefusal::NotLive)
        } else {
            Err(WorkerProbeRefusal::PermissionDenied)
        }
    }
}

type SideCall = (String, String, Option<String>, String);

struct FakeSide {
    calls: Arc<Mutex<Vec<SideCall>>>,
    reply: String,
}

#[async_trait]
impl SideAgentRunner for FakeSide {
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
        Ok(self.reply.clone())
    }
}

#[tokio::test]
async fn pet_backend_gallery_generate_hatch_and_default_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let server =
        RpcServer::with_profile_backend(root.clone()).with_pet_backend(Arc::new(FakePetBackend));
    let mut wire = Wire::connect(server).await;

    let gallery = wire.result("pet.gallery", json!({})).await;
    assert_eq!(gallery["pets"][0]["slug"], "remote-pet");
    assert_eq!(gallery["pets"][0]["installed"], false);
    assert_eq!(gallery["pets"][0]["curated"], true);

    let selected = wire
        .result("pet.select", json!({"slug": "remote-pet"}))
        .await;
    assert_eq!(
        selected,
        json!({"ok": true, "slug": "remote-pet", "displayName": "Remote Pet"})
    );
    let info = wire.result("pet.info", json!({})).await;
    assert_eq!(info["enabled"], true);

    let status = wire.result("pet.generate.status", json!({})).await;
    assert_eq!(status["available"], true);
    assert_eq!(status["providers"][0]["name"], "nous");

    let generated = wire
        .result("pet.generate", json!({"prompt": "a cat", "count": 2}))
        .await;
    assert_eq!(generated["ok"], true);
    let token = generated["token"].as_str().unwrap().to_owned();
    assert_eq!(token.len(), 12);
    assert_eq!(generated["drafts"].as_array().unwrap().len(), 2);
    assert!(
        root.join(format!("cache/pet-gen/{token}/draft-0.png"))
            .is_file()
    );
    assert!(wire.events.iter().any(|frame| {
        frame["params"]["type"] == "pet.generate.progress"
            && frame["params"]["payload"]["token"] == token
    }));

    let hatch = wire
        .result(
            "pet.hatch",
            json!({"token": token, "name": "Mochi", "index": 0}),
        )
        .await;
    assert_eq!(hatch["ok"], true);
    assert_eq!(hatch["slug"], "mochi");
    assert_eq!(hatch["displayName"], "Mochi");
    assert_eq!(hatch["warnings"], json!(["preview warning"]));
    assert_eq!(hatch["pet"]["slug"], "mochi");
    assert!(hatch["pet"]["spritesheetRevision"].as_str().is_some());
    let progress = wire.wait_event("pet.hatch.progress").await;
    assert_eq!(progress["params"]["payload"]["event"], "compose");

    let local = wire.result("pet.gallery", json!({"localOnly": true})).await;
    let mochi = local["pets"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pet| pet["slug"] == "mochi")
        .unwrap();
    assert_eq!(mochi["installed"], true);
    assert_eq!(mochi["generated"], true);

    let cancelled = wire.result("pet.cancel", json!({"token": token})).await;
    assert_eq!(cancelled, json!({"ok": true}));
    let missing = wire
        .error("pet.hatch", json!({"token": "other", "name": "No"}))
        .await;
    assert_eq!(missing["code"], 4004);
    assert_eq!(missing["message"], "draft expired — generate again");
    let missing_prompt = wire.error("pet.generate", json!({})).await;
    assert_eq!(missing_prompt["code"], 4004);
    assert_eq!(missing_prompt["message"], "missing prompt");
    let thumb = wire
        .result(
            "pet.thumb",
            json!({"slug": "remote-pet", "url": "https://petdex.dev/a.webp"}),
        )
        .await;
    assert_eq!(thumb["ok"], true);

    let default_server = RpcServer::with_profile_backend(root.clone());
    let mut default_wire = Wire::connect(default_server).await;
    let status = default_wire.result("pet.generate.status", json!({})).await;
    assert_eq!(status, json!({"available": false, "providers": []}));
    let failed = default_wire
        .error("pet.generate", json!({"prompt": "a cat"}))
        .await;
    assert_eq!(failed["code"], 5031);
    assert!(
        failed["message"]
            .as_str()
            .unwrap()
            .contains("image backend")
    );
    let adopt_failed = default_wire
        .error("pet.select", json!({"slug": "not-installed"}))
        .await;
    assert_eq!(adopt_failed["code"], 5031);
    assert!(
        adopt_failed["message"]
            .as_str()
            .unwrap()
            .contains("could not adopt 'not-installed'")
    );
}

#[tokio::test]
async fn worker_register_adopt_persist_receipts_and_process_claims() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let server =
        RpcServer::with_profile_backend(root.clone()).with_worker_probe(Arc::new(FakeProbe));
    let mut wire = Wire::connect(server).await;
    let profile_id = root.to_string_lossy().into_owned();
    let secret = "0123456789abcdef0123456789abcdef";
    let scope = |execution_id: &str| {
        json!({
            "profile_id": profile_id,
            "session_id": "worker-session",
            "execution_id": execution_id,
            "generation": 0,
            "pid": 4242,
            "birth": 1.5,
            "secret": secret,
        })
    };

    let not_live = wire
        .error(
            "worker.register",
            json!({
                "profile_id": profile_id,
                "session_id": "worker-session",
                "execution_id": "not-live",
                "generation": 0,
                "pid": 4343,
                "birth": 1.5,
                "secret": secret,
                "kind": "compute",
            }),
        )
        .await;
    assert_eq!(not_live["data"]["reason"], "worker_not_live");
    let unsupported = wire
        .error(
            "worker.register",
            json!({
                "profile_id": profile_id,
                "session_id": "worker-session",
                "execution_id": "cron-exec",
                "generation": 0,
                "pid": 4242,
                "birth": 1.5,
                "secret": secret,
                "kind": "cron",
            }),
        )
        .await;
    assert_eq!(unsupported["data"]["reason"], "unsupported_producer");

    let mut register = scope("exec-1");
    register["kind"] = json!("compute");
    let registered = wire.result("worker.register", register).await;
    assert_eq!(registered["execution_id"], "exec-1");
    assert_eq!(registered["status"], "registered");
    assert_eq!(registered["owner_epoch"], 1);
    assert_eq!(registered["generation"], 0);
    assert_eq!(registered["last_sequence"], 0);
    assert!(registered.get("adoption_digest").is_none());

    let adopted = wire.result("worker.adopt", scope("exec-1")).await;
    assert_eq!(adopted["status"], "running");

    let persist = |sequence: i64, operation: &str, payload: Value| {
        let mut value = scope("exec-1");
        let object = value.as_object_mut().unwrap();
        object.insert("epoch".to_owned(), json!(1));
        object.insert("sequence".to_owned(), json!(sequence));
        object.insert("operation".to_owned(), json!(operation));
        object.insert("payload".to_owned(), payload);
        value
    };

    let appended = wire
        .result(
            "worker.persist",
            persist(
                1,
                "transcript.append",
                json!({"messages": [{"role": "user", "content": "hello"}]}),
            ),
        )
        .await;
    assert_eq!(appended["count"], 1);
    let retried = wire
        .result(
            "worker.persist",
            persist(
                1,
                "transcript.append",
                json!({"messages": [{"role": "user", "content": "hello"}]}),
            ),
        )
        .await;
    assert_eq!(retried["count"], 1);
    let conflict = wire
        .error(
            "worker.persist",
            persist(
                1,
                "transcript.append",
                json!({"messages": [{"role": "user", "content": "changed"}]}),
            ),
        )
        .await;
    assert_eq!(conflict["data"]["reason"], "admission_conflict");
    let out_of_order = wire
        .error(
            "worker.persist",
            persist(
                3,
                "session.title",
                json!({"title": "Skipped", "source": "user"}),
            ),
        )
        .await;
    assert_eq!(out_of_order["data"]["reason"], "invalid_params");
    let unsupported_op = wire
        .error(
            "worker.persist",
            persist(2, "turn.acquire", json!({"holder": "x", "ttl_seconds": 5})),
        )
        .await;
    assert_eq!(unsupported_op["data"]["reason"], "invalid_params");
    let titled = wire
        .result(
            "worker.persist",
            persist(
                2,
                "session.title",
                json!({"title": "Worker Title", "source": "user"}),
            ),
        )
        .await;
    assert_eq!(titled["value"], true);
    let activity = wire
        .result(
            "worker.persist",
            persist(
                3,
                "session.activity",
                json!({"ts": null, "description": "working", "provenance": "agent"}),
            ),
        )
        .await;
    assert_eq!(activity["value"], Value::Null);
    let usage = wire
        .result(
            "worker.persist",
            persist(
                4,
                "usage.main",
                json!({"input_tokens": 3, "output_tokens": 2, "api_call_count": 1}),
            ),
        )
        .await;
    assert_eq!(usage["value"], Value::Null);
    let finished = wire
        .result("worker.persist", persist(5, "execution.finish", json!({})))
        .await;
    assert_eq!(finished["status"], "terminal");
    let after_finish = wire
        .error("worker.persist", persist(5, "execution.finish", json!({})))
        .await;
    assert_eq!(after_finish["data"]["reason"], "stale_generation");
    let wrong_epoch = wire
        .error("worker.persist", persist(6, "session.lifecycle", json!({})))
        .await;
    assert_eq!(wrong_epoch["data"]["reason"], "stale_generation");

    let mut second_register = scope("exec-2");
    second_register["kind"] = json!("compute");
    let registered = wire.result("worker.register", second_register).await;
    assert_eq!(registered["status"], "registered");
    let mut wrong_scope = scope("exec-2");
    wrong_scope["secret"] = json!("ffffffffffffffffffffffffffffffff");
    let denied = wire.error("worker.adopt", wrong_scope).await;
    assert_eq!(denied["data"]["reason"], "permission_denied");
}

#[tokio::test]
async fn preview_restart_spawns_side_agent_and_emits_progress() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(FakeSide {
        calls: Arc::clone(&calls),
        reply: "restarted dev server".to_owned(),
    });
    let server = RpcServer::with_profile_backend(root.clone()).with_side_agent(runner);
    let mut wire = Wire::connect(server).await;
    let created = wire.result("session.create", json!({})).await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let missing = wire
        .error("preview.restart", json!({"session_id": sid}))
        .await;
    assert_eq!(missing["code"], 4012);
    assert_eq!(missing["message"], "url required");

    let started = wire
        .result(
            "preview.restart",
            json!({
                "session_id": sid,
                "url": " http://localhost:5173 ",
                "cwd": "/tmp/preview-project",
                "context": "boom",
            }),
        )
        .await;
    let task_id = started["task_id"].as_str().unwrap().to_owned();
    assert!(task_id.starts_with("preview_"));
    let progress = wire.wait_event("preview.restart.progress").await;
    assert_eq!(progress["params"]["payload"]["task_id"], task_id);
    assert!(
        progress["params"]["payload"]["text"]
            .as_str()
            .unwrap()
            .contains("Starting hidden restart agent")
    );
    let complete = wire.wait_event("preview.restart.complete").await;
    assert_eq!(complete["params"]["payload"]["task_id"], task_id);
    assert_eq!(
        complete["params"]["payload"]["text"],
        "restarted dev server"
    );
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "preview_restart");
        assert_eq!(calls[0].1, sid);
        assert!(calls[0].3.contains("Preview URL: http://localhost:5173"));
        assert!(
            calls[0]
                .3
                .contains("Current working directory: /tmp/preview-project")
        );
        assert!(calls[0].3.contains("Preview console:\nboom"));
        assert!(calls[0].3.contains("Restart exactly the app intended"));
    }

    let unresolved = wire
        .error(
            "preview.restart",
            json!({"session_id": "missing", "url": "http://x"}),
        )
        .await;
    assert_eq!(unresolved["code"], 4001);
}
