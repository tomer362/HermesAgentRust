#![forbid(unsafe_code)]

//! End-to-end coverage for slice-3 injectable seams and runtime methods: clarify.respond,
//! llm.oneshot, cli.exec, system.battery, diagnostics.share_nous, image.generate/render,
//! free_tier.*, shared_metrics.* and agents.list.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_contracts::TurnEvent;
use hermes_rpc::backend::{TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use hermes_rpc::side_agent::SideAgentRunner;
use hermes_rpc::transport::serve_stdio;
use hermes_rpc::{
    BatteryBackend, BatteryReading, CliExecError, CliExecutor, CliOutput, DiagnosticsBackend,
    FreeTierBackend, FreeTierFailure, GeneratedImage, ImageBackend, RpcServer,
    SharedMetricsBackend,
};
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

    async fn write_frame(&mut self, frame: &Value) {
        self.writer
            .write_all(format!("{}\n", serde_json::to_string(frame).unwrap()).as_bytes())
            .await
            .unwrap();
        self.writer.flush().await.unwrap();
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
        self.write_frame(&frame).await;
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

    async fn capabilities(&mut self) -> Value {
        self.request("client.capabilities", json!({"server_requests": true}))
            .await
    }

    async fn wait_for_request(&mut self, method: &str) -> Value {
        loop {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some(method) {
                return frame;
            }
        }
    }

    async fn wait_for_event(&mut self, event_type: &str) -> Value {
        loop {
            let frame = self.read_frame().await;
            if frame.get("method").and_then(Value::as_str) == Some("event")
                && frame["params"]["type"].as_str() == Some(event_type)
            {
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

#[tokio::test]
async fn clarify_respond_resolves_open_request_and_reports_stale() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let fixture = dir.path().join("fixture.json");
    std::fs::write(
        &fixture,
        r#"[
            {"reply": {"type": "tool_calls", "calls": [
                {"id": "call-1", "name": "clarify", "arguments": {"questions": [
                    {"question": "Pick a color", "choices": ["red", "blue"]}
                ]}}
            ]}},
            {"reply": {"type": "text", "chunks": ["Done"]}}
        ]"#,
    )
    .unwrap();
    let server = RpcServer::with_fixture(root, fixture);
    let mut wire = Wire::connect(server).await;
    wire.capabilities().await;
    let sid = wire.result("session.create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        wire.result("prompt.submit", json!({"session_id": sid, "text": "ask"}))
            .await,
        json!({"status": "streaming"})
    );
    let request = wire.wait_for_request("clarify").await;
    let request_id = request["id"].as_str().unwrap().to_owned();
    let resolved = wire
        .result(
            "clarify.respond",
            json!({
                "session_id": sid,
                "execution_generation": 0,
                "prompt_id": request_id,
                "answer": "red"
            }),
        )
        .await;
    assert_eq!(
        resolved,
        json!({"status": "resolved", "prompt_id": request_id})
    );
    let completion = wire.wait_for_event("message.complete").await;
    assert_eq!(completion["params"]["payload"]["text"], "Done");
    let already = wire
        .result(
            "clarify.respond",
            json!({
                "session_id": sid,
                "execution_generation": 0,
                "prompt_id": request_id,
                "answer": "red"
            }),
        )
        .await;
    assert_eq!(
        already,
        json!({"status": "already_resolved", "prompt_id": request_id})
    );
    let invalid = wire
        .error(
            "clarify.respond",
            json!({"session_id": sid, "prompt_id": request_id, "answer": "red"}),
        )
        .await;
    assert_eq!(invalid["data"]["reason"], "invalid_params");
    let not_found = wire
        .error(
            "clarify.respond",
            json!({
                "session_id": "missing",
                "execution_generation": 0,
                "prompt_id": request_id,
                "answer": "red"
            }),
        )
        .await;
    assert_eq!(not_found["data"]["reason"], "not_found");
}

struct FakeSide {
    reply: String,
}

#[async_trait]
impl SideAgentRunner for FakeSide {
    async fn run(
        &self,
        _task: &str,
        _session_id: &str,
        _system_prompt: Option<&str>,
        _user_prompt: &str,
    ) -> Result<String, String> {
        Ok(self.reply.clone())
    }
}

struct FakeCli {
    seen: Mutex<Vec<Vec<String>>>,
}

impl CliExecutor for FakeCli {
    fn run(
        &self,
        argv: &[String],
        _timeout: Duration,
        _profile_root: &Path,
    ) -> Result<CliOutput, CliExecError> {
        self.seen.lock().unwrap().push(argv.to_vec());
        match argv.first().map(String::as_str) {
            Some("timeout") => Err(CliExecError::Timeout),
            Some("fail") => Err(CliExecError::Failed("boom".to_owned())),
            _ => Ok(CliOutput {
                code: 7,
                output: "  hello  \n".to_owned(),
            }),
        }
    }
}

struct FakeBattery;

impl BatteryBackend for FakeBattery {
    fn read(&self) -> BatteryReading {
        BatteryReading {
            available: true,
            percent: Some(42),
            plugged: Some(false),
        }
    }
}

struct FakeDiagnostics {
    bundle: Mutex<Option<BTreeMap<String, String>>>,
    response: Result<Value, String>,
}

impl DiagnosticsBackend for FakeDiagnostics {
    fn upload(&self, bundle: &BTreeMap<String, String>) -> Result<Value, String> {
        *self.bundle.lock().unwrap() = Some(bundle.clone());
        self.response.clone()
    }
}

#[tokio::test]
async fn llm_cli_battery_and_diagnostics_seams() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let cli = Arc::new(FakeCli {
        seen: Mutex::new(Vec::new()),
    });
    let diagnostics = Arc::new(FakeDiagnostics {
        bundle: Mutex::new(None),
        response: Ok(json!({
            "viewUrl": "https://nas.example/view/abc",
            "id": "abc",
            "expiresAt": "2026-09-05T00:00:00Z"
        })),
    });
    let server = RpcServer::with_profile_backend(root.clone())
        .with_side_agent(Arc::new(FakeSide {
            reply: "```\nfeat: add slice three\n```".to_owned(),
        }))
        .with_cli_executor(cli.clone())
        .with_battery_backend(Arc::new(FakeBattery))
        .with_diagnostics_backend(diagnostics.clone());
    let mut wire = Wire::connect(server).await;

    let oneshot = wire
        .result(
            "llm.oneshot",
            json!({
                "template": "commit_message",
                "variables": {"diff": "+hello", "recent_commits": "feat: prior"}
            }),
        )
        .await;
    assert_eq!(oneshot["text"], "feat: add slice three");
    assert_eq!(wire.error("llm.oneshot", json!({})).await["code"], 4030);
    assert_eq!(
        wire.error("llm.oneshot", json!({"template": "missing"}))
            .await["code"],
        4031
    );

    let cli_result = wire
        .result("cli.exec", json!({"argv": ["--version"]}))
        .await;
    assert_eq!(cli_result["blocked"], false);
    assert_eq!(cli_result["code"], 7);
    assert_eq!(cli_result["output"], "hello");
    assert_eq!(cli.seen.lock().unwrap()[0], vec!["--version".to_owned()]);
    let blocked = wire.result("cli.exec", json!({"argv": []})).await;
    assert_eq!(blocked["blocked"], true);
    assert_eq!(blocked["code"], -1);
    assert!(blocked["hint"].as_str().unwrap().contains("bare `hermes`"));
    let blocked_setup = wire.result("cli.exec", json!({"argv": ["setup"]})).await;
    assert!(
        blocked_setup["hint"]
            .as_str()
            .unwrap()
            .contains("full terminal")
    );
    assert_eq!(
        wire.error("cli.exec", json!({"argv": ["x", 1]})).await["code"],
        4003
    );
    assert_eq!(
        wire.error("cli.exec", json!({"argv": ["timeout"]})).await["code"],
        5016
    );
    assert_eq!(
        wire.error("cli.exec", json!({"argv": ["fail"]})).await["code"],
        5017
    );

    let battery = wire.result("system.battery", json!({})).await;
    assert_eq!(
        battery,
        json!({"available": true, "percent": 42, "plugged": false, "category": "warn"})
    );

    let secret = "sk-ant-api03-bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    let shared = wire
        .result(
            "diagnostics.share_nous",
            json!({
                "error_context": format!("layer: provider\nkey was {secret}\nuser alice@example.com"),
                "extra_files": {
                    "desktop.log": format!("boot ok\nbob@example.com token={secret}"),
                    "../../etc/passwd": "nope"
                }
            }),
        )
        .await;
    assert_eq!(shared["ok"], true);
    assert_eq!(shared["view_url"], "https://nas.example/view/abc");
    assert_eq!(shared["upload_id"], "abc");
    let bundle = diagnostics.bundle.lock().unwrap().clone().unwrap();
    assert!(bundle.contains_key("summary.txt"));
    let context = &bundle["error-context.txt"];
    assert!(context.contains("layer: provider"));
    assert!(!context.contains(secret));
    assert!(!context.contains("alice@example.com"));
    assert!(context.contains("[REDACTED_EMAIL]"));
    let client_log = &bundle["client/desktop.log"];
    assert!(!client_log.contains(secret));
    assert!(!client_log.contains("bob@example.com"));
    assert!(
        !bundle
            .keys()
            .any(|key| key.contains("passwd") || key.contains(".."))
    );

    let failing = Arc::new(FakeDiagnostics {
        bundle: Mutex::new(None),
        response: Err(format!("NAS unavailable {secret}")),
    });
    let fail_server = RpcServer::with_profile_backend(root).with_diagnostics_backend(failing);
    let mut fail_wire = Wire::connect(fail_server).await;
    let failed = fail_wire.result("diagnostics.share_nous", json!({})).await;
    assert_eq!(failed["ok"], false);
    assert!(!failed["error"].as_str().unwrap().contains(secret));
}

struct FakeImage {
    available: bool,
    result: Result<GeneratedImage, String>,
}

#[async_trait]
impl ImageBackend for FakeImage {
    fn available(&self, _profile_root: &Path) -> bool {
        self.available
    }

    async fn generate(
        &self,
        _profile_root: &Path,
        _prompt: &str,
        _aspect_ratio: &str,
    ) -> Result<GeneratedImage, String> {
        self.result.clone()
    }
}

#[tokio::test]
async fn image_generate_and_render_modes() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let png = png_bytes(32, 16, [0, 200, 90, 255]);
    let image_path = dir.path().join("photo.png");
    std::fs::write(&image_path, &png).unwrap();
    let data_url = format!("data:image/png;base64,{}", b64(&png));
    let server =
        RpcServer::with_profile_backend(root.clone()).with_image_backend(Arc::new(FakeImage {
            available: true,
            result: Ok(GeneratedImage {
                image: data_url.clone(),
            }),
        }));
    let mut wire = Wire::connect(server).await;
    assert_eq!(
        wire.result("image.generate", json!({"probe": true})).await,
        json!({"available": true})
    );
    let generated = wire
        .result(
            "image.generate",
            json!({"prompt": "a cat", "aspect_ratio": "landscape"}),
        )
        .await;
    assert_eq!(generated["available"], true);
    assert_eq!(generated["success"], true);
    assert_eq!(generated["image"], data_url.clone());
    assert_eq!(generated["image_data"], data_url);
    let capped = wire
        .result("image.generate", json!({"prompt": "a cat", "max_bytes": 4}))
        .await;
    assert_eq!(capped["success"], true);
    assert!(capped.get("image_data").is_none());
    assert_eq!(wire.error("image.generate", json!({})).await["code"], 4071);

    let render = wire
        .result(
            "image.render",
            json!({"path": image_path.to_string_lossy(), "cols": 20, "rows": 8}),
        )
        .await;
    assert_eq!(render["mode"], "unicode");
    assert_eq!(
        render["cells"][0][0],
        json!([0, 200, 90, 255, 0, 200, 90, 255])
    );
    let kitty = wire
        .result(
            "image.render",
            json!({
                "path": image_path.to_string_lossy(),
                "cols": 20,
                "rows": 8,
                "graphics": true,
                "terminal": "kitty"
            }),
        )
        .await;
    assert_eq!(kitty["mode"], "kitty");
    assert!(kitty["transmit"].as_str().unwrap().starts_with("\x1b_G"));
    assert_eq!(
        kitty["placeholder"].as_array().unwrap().len(),
        kitty["rows"].as_u64().unwrap() as usize
    );
    let invalid = wire
        .error(
            "image.render",
            json!({"path": image_path.to_string_lossy(), "cols": "abc", "rows": 8}),
        )
        .await;
    assert_eq!(invalid["code"], 4072);
    std::fs::write(root.join("config.yaml"), "display:\n  inline_images: off\n").unwrap();
    assert_eq!(
        wire.result(
            "image.render",
            json!({"path": image_path.to_string_lossy(), "cols": 20, "rows": 8})
        )
        .await,
        json!({"mode": "off"})
    );
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, "secret").unwrap();
    assert_eq!(
        wire.result(
            "image.render",
            json!({"path": notes.to_string_lossy(), "cols": 20, "rows": 8})
        )
        .await,
        json!({"mode": "off"})
    );

    let unavailable =
        RpcServer::with_profile_backend(root.clone()).with_image_backend(Arc::new(FakeImage {
            available: false,
            result: Err("unused".to_owned()),
        }));
    let mut unavailable_wire = Wire::connect(unavailable).await;
    assert_eq!(
        unavailable_wire
            .result("image.generate", json!({"probe": true}))
            .await,
        json!({"available": false})
    );
    let no_backend = unavailable_wire
        .result("image.generate", json!({"prompt": "a cat"}))
        .await;
    assert_eq!(no_backend["available"], false);
    assert_eq!(no_backend["success"], false);
    assert!(
        no_backend["error"]
            .as_str()
            .unwrap()
            .contains("No image generation backend configured")
    );

    let failing = RpcServer::with_profile_backend(root).with_image_backend(Arc::new(FakeImage {
        available: true,
        result: Err("provider exploded".to_owned()),
    }));
    let mut fail_wire = Wire::connect(failing).await;
    let failed = fail_wire
        .error("image.generate", json!({"prompt": "a cat"}))
        .await;
    assert_eq!(failed["code"], 5071);
}

struct FakeFreeTier {
    provision_calls: Mutex<usize>,
    provision_result: Mutex<Option<Result<Value, FreeTierFailure>>>,
    challenge: Mutex<Option<Value>>,
}

impl FreeTierBackend for FakeFreeTier {
    fn provision(&self, _profile_root: &Path) -> Result<Value, FreeTierFailure> {
        *self.provision_calls.lock().unwrap() += 1;
        self.provision_result
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| {
                Ok(json!({
                    "auth_method": "anonymous",
                    "welcome_claim": true,
                    "agent_key": "anon-test"
                }))
            })
    }

    fn pending_challenge(&self, _profile_root: &Path) -> Option<Value> {
        self.challenge.lock().unwrap().clone()
    }
}

#[derive(Default)]
struct RecordingMetrics {
    events: Mutex<Vec<(String, Value)>>,
}

impl SharedMetricsBackend for RecordingMetrics {
    fn record(&self, _profile_root: &Path, event: &str, payload: &Value) {
        self.events
            .lock()
            .unwrap()
            .push((event.to_owned(), payload.clone()));
    }
}

impl RecordingMetrics {
    fn clear(&self) {
        self.events.lock().unwrap().clear();
    }

    fn events_named(&self, name: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|(event, _)| event == name)
            .map(|(_, payload)| payload.clone())
            .collect()
    }
}

fn today() -> String {
    chrono::Utc::now().format("%Y-%m-%d").to_string()
}

#[tokio::test]
async fn free_tier_and_shared_metrics_state() {
    use hermes_config::document::{get_path, parse_document};
    use hermes_config::profile_config::read_config;

    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    std::fs::write(root.join("config.yaml"), "model:\n  provider: openai\n").unwrap();
    let backend = Arc::new(FakeFreeTier {
        provision_calls: Mutex::new(0),
        provision_result: Mutex::new(None),
        challenge: Mutex::new(None),
    });
    let metrics = Arc::new(RecordingMetrics::default());
    let server = RpcServer::with_profile_backend(root.clone())
        .with_free_tier_backend(backend.clone())
        .with_shared_metrics_backend(metrics.clone());
    let mut wire = Wire::connect(server).await;

    let fresh = wire.result("free_tier.status", json!({})).await;
    assert_eq!(fresh["has_guest"], false);
    assert_eq!(fresh["enabled"], true);
    assert_eq!(fresh["available"], false);
    assert_eq!(fresh["notice_pending"], false);
    assert_eq!(fresh["model"], "nous/welcome");
    assert_eq!(fresh["label"], "Nous · free tier");
    assert_eq!(*backend.provision_calls.lock().unwrap(), 0);

    let provisioned = wire.result("free_tier.provision", json!({})).await;
    assert_eq!(provisioned, json!({"has_guest": true, "enabled": true}));
    assert_eq!(*backend.provision_calls.lock().unwrap(), 1);
    let provisioned_again = wire.result("free_tier.provision", json!({})).await;
    assert_eq!(
        provisioned_again,
        json!({"has_guest": true, "enabled": true})
    );
    assert_eq!(*backend.provision_calls.lock().unwrap(), 1);
    let status = wire.result("free_tier.status", json!({})).await;
    assert_eq!(status["has_guest"], true);
    assert_eq!(status["enabled"], true);
    assert_eq!(status["available"], true);
    assert_eq!(status["notice_pending"], true);
    assert_eq!(
        wire.result("free_tier.ack_notice", json!({})).await,
        json!({"acked": true})
    );
    assert_eq!(
        wire.result("free_tier.status", json!({})).await["notice_pending"],
        false
    );
    let billing = wire.result("billing.state", json!({})).await;
    assert_eq!(billing["ok"], true);
    assert_eq!(billing["logged_in"], false);
    assert_eq!(billing["free_tier_account"], true);
    assert_eq!(billing["free_tier_model"], "nous/welcome");

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64();
    std::fs::create_dir_all(root.join("free_tier")).unwrap();
    std::fs::write(
        root.join("free_tier").join("sign_in_offer.json"),
        json!({"first_task_at": now - 500.0}).to_string(),
    )
    .unwrap();
    let offer_status = wire.result("free_tier.status", json!({})).await;
    assert_eq!(offer_status["nudge_due_in"], 0);
    assert_eq!(
        wire.result("free_tier.claim_nudge", json!({})).await,
        json!({"claimed": true})
    );
    assert_eq!(
        wire.result("free_tier.claim_nudge", json!({})).await,
        json!({"claimed": false})
    );
    let after_offer = wire.result("free_tier.status", json!({})).await;
    assert!(after_offer.get("nudge_due_in").is_none());

    *backend.challenge.lock().unwrap() = Some(json!({
        "type": "browser",
        "url": "https://portal.example.test/challenge?code=t",
        "required": true,
        "expires_in": 600,
        "message": "A quick check first.",
        "attempt": 0
    }));
    let challenged = wire.result("free_tier.status", json!({})).await;
    assert_eq!(
        challenged["challenge"]["url"],
        "https://portal.example.test/challenge?code=t"
    );
    assert_eq!(
        wire.result(
            "free_tier.challenge_result",
            json!({"url": "https://portal.example.test/challenge?code=t", "outcome": "error"})
        )
        .await,
        json!({"accepted": true})
    );
    assert_eq!(
        wire.result(
            "free_tier.challenge_result",
            json!({"url": "https://other.example.test/", "outcome": "done"})
        )
        .await,
        json!({"accepted": false})
    );
    assert_eq!(
        wire.result("free_tier.status", json!({})).await["challenge"]["url"],
        "https://portal.example.test/challenge?code=t"
    );

    let initial = wire.result("shared_metrics.status", json!({})).await;
    assert_eq!(
        initial,
        json!({"enabled": false, "send": false, "decided": false, "reask": false})
    );
    let enabled = wire
        .result(
            "shared_metrics.set",
            json!({"enabled": true, "send": true, "first_run": true}),
        )
        .await;
    assert_eq!(
        enabled,
        json!({"enabled": true, "send": true, "decided": true, "reask": false})
    );
    let raw = read_config(&root).unwrap();
    let doc = parse_document(&raw).unwrap();
    assert_eq!(
        get_path(&doc, "telemetry.shared_metrics.enabled").unwrap(),
        Some(&json!(true))
    );
    assert_eq!(
        get_path(&doc, "telemetry.shared_metrics.send").unwrap(),
        Some(&json!(true))
    );
    assert_eq!(
        get_path(&doc, "telemetry.shared_metrics.offer_version").unwrap(),
        Some(&json!(2))
    );
    assert_eq!(metrics.events_named("setup_completed").len(), 1);
    let pending_dir = root
        .join("telemetry")
        .join("shared_metrics")
        .join("pending_installs");
    std::fs::create_dir_all(&pending_dir).unwrap();
    let off = wire
        .result(
            "shared_metrics.set",
            json!({"enabled": false, "send": true}),
        )
        .await;
    assert_eq!(
        off,
        json!({"enabled": false, "send": false, "decided": true, "reask": false})
    );
    assert!(!pending_dir.exists());
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  provider: openai\ntelemetry:\n  shared_metrics:\n    enabled: false\n",
    )
    .unwrap();
    let reask = wire.result("shared_metrics.status", json!({})).await;
    assert_eq!(
        reask,
        json!({"enabled": false, "send": false, "decided": false, "reask": true})
    );
    let settled = wire
        .result(
            "shared_metrics.set",
            json!({"enabled": false, "send": false}),
        )
        .await;
    assert_eq!(
        settled,
        json!({"enabled": false, "send": false, "decided": true, "reask": false})
    );

    wire.result("shared_metrics.set", json!({"enabled": true, "send": true}))
        .await;
    metrics.clear();
    assert_eq!(
        wire.result("shared_metrics.slash_command", json!({"command": "help"}))
            .await,
        json!({"ok": true})
    );
    assert_eq!(metrics.events_named("slash_command").len(), 1);
    wire.result(
        "shared_metrics.startup_latency",
        json!({"elapsed_ms": 12.5, "surface": "tui", "launch_id": "l1"}),
    )
    .await;
    wire.result(
        "shared_metrics.startup_latency",
        json!({"elapsed_ms": 12.5, "surface": "tui", "launch_id": "l1"}),
    )
    .await;
    assert_eq!(metrics.events_named("startup_latency").len(), 1);
    wire.result(
        "shared_metrics.desktop_feature_use",
        json!({"area": "terminal_pane"}),
    )
    .await;
    wire.result(
        "shared_metrics.desktop_feature_use",
        json!({"area": "terminal_pane"}),
    )
    .await;
    assert_eq!(metrics.events_named("desktop_feature_use").len(), 1);
    assert_eq!(
        wire.result(
            "shared_metrics.desktop_friction",
            json!({"kind": "limit_card_shown", "detail": "free_plan_limit"})
        )
        .await,
        json!({"ok": true})
    );
    assert_eq!(metrics.events_named("desktop_friction").len(), 1);
    wire.result(
        "shared_metrics.desktop_onboarding",
        json!({"step": "welcome", "event": "reached"}),
    )
    .await;
    wire.result(
        "shared_metrics.desktop_onboarding",
        json!({"step": "welcome", "event": "reached"}),
    )
    .await;
    assert_eq!(metrics.events_named("desktop_onboarding").len(), 1);
    wire.result(
        "shared_metrics.desktop_dislike",
        json!({"signal": "quick_close", "target": "modal"}),
    )
    .await;
    assert_eq!(metrics.events_named("desktop_dislike").len(), 1);
    let day = today();
    assert_eq!(
        wire.result(
            "shared_metrics.desktop_daily",
            json!({
                "day": day,
                "bot_count": 1,
                "modes": [{"mode": "sessions", "active_ms": 100.0, "messages_sent": 2}],
                "actions": [{"action": "new_chat", "via": "click", "count": 1}]
            })
        )
        .await,
        json!({"recorded": true})
    );
    assert_eq!(
        wire.result(
            "shared_metrics.desktop_daily",
            json!({"day": day, "bot_count": 2})
        )
        .await,
        json!({"recorded": true})
    );
    assert_eq!(metrics.events_named("desktop_daily").len(), 1);
    assert_eq!(
        wire.result(
            "shared_metrics.desktop_long_frames",
            json!({
                "day": day,
                "frames": [{"bucket": "50ms_to_100ms", "count": 2}],
                "visible_ms": 1000.0
            })
        )
        .await,
        json!({"recorded": true})
    );
    assert_eq!(metrics.events_named("desktop_long_frames").len(), 1);
    wire.result(
        "shared_metrics.set",
        json!({"enabled": false, "send": false}),
    )
    .await;
    metrics.clear();
    assert_eq!(
        wire.result(
            "shared_metrics.desktop_daily",
            json!({"day": day, "bot_count": 1})
        )
        .await,
        json!({"recorded": false})
    );
    assert_eq!(
        wire.result("shared_metrics.slash_command", json!({"command": "help"}))
            .await,
        json!({"ok": true})
    );
    assert!(metrics.events.lock().unwrap().is_empty());

    std::fs::write(
        root.join("config.yaml"),
        "model:\n  provider: openai\nnous:\n  guest: false\n",
    )
    .unwrap();
    let switched_off = wire.result("free_tier.status", json!({})).await;
    assert_eq!(switched_off["has_guest"], true);
    assert_eq!(switched_off["enabled"], false);
    assert_eq!(switched_off["available"], false);
    assert_eq!(switched_off["notice_pending"], false);
    let billing_off = wire.result("billing.state", json!({})).await;
    assert_ne!(billing_off.get("free_tier_account"), Some(&json!(true)));
}

struct ProcessRunner {
    rows: Vec<Value>,
}

#[async_trait]
impl TurnRunner for ProcessRunner {
    async fn run(
        &self,
        _request: TurnRunRequest,
        _events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        Ok(TurnOutcome::default())
    }

    fn process_summary(&self) -> Option<Vec<Value>> {
        Some(self.rows.clone())
    }
}

#[tokio::test]
async fn agents_list_reads_registry_wide_process_summary() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let server = RpcServer::new(
        root,
        Arc::new(ProcessRunner {
            rows: vec![json!({
                "session_id": "proc_1",
                "command": "sleep 30",
                "status": "running",
                "uptime": 4
            })],
        }),
    );
    let mut wire = Wire::connect(server).await;
    let listed = wire.result("agents.list", json!({})).await;
    assert_eq!(
        listed,
        json!({
            "processes": [{
                "session_id": "proc_1",
                "command": "sleep 30",
                "status": "running",
                "uptime": 4
            }]
        })
    );
}
