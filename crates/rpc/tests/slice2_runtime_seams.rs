#![forbid(unsafe_code)]

//! End-to-end coverage for slice-2 runtime/seam RPCs: attachments + clipboard, shell/process/
//! runtime.describe, voice/wake, display lease/observe, connectors and billing envelopes.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_rpc::backend::{TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use hermes_rpc::transport::serve_stdio;
use hermes_rpc::{
    BillingBackend, ClipboardImageSource, ClipboardRead, ConnectorRegistry, DisplayBackend,
    PdfRenderer, RpcServer, ShellExecutor, ShellOutput, VoiceBackend, VoiceRequirements,
    WakeRequirements,
};
use serde_json::{Map, Value, json};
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
}

fn profile_dir(dir: &tempfile::TempDir) -> PathBuf {
    let root = dir.path().join("profile");
    std::fs::create_dir_all(&root).unwrap();
    root
}

fn png_bytes() -> Vec<u8> {
    let mut bytes = vec![0_u8; 33];
    bytes[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
    bytes[12..16].copy_from_slice(b"IHDR");
    bytes[16..20].copy_from_slice(&1_u32.to_be_bytes());
    bytes[20..24].copy_from_slice(&1_u32.to_be_bytes());
    bytes
}

fn base64(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

struct QueueClipboard {
    items: Mutex<VecDeque<ClipboardRead>>,
}

impl ClipboardImageSource for QueueClipboard {
    fn read_png(&self) -> ClipboardRead {
        self.items
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(ClipboardRead::NoImage)
    }
}

struct FakePdfRenderer;

impl PdfRenderer for FakePdfRenderer {
    fn render(
        &self,
        _pdf_bytes: &[u8],
        _filename: &str,
        first_page: i64,
        last_page: i64,
    ) -> Result<Vec<(u32, Vec<u8>)>, String> {
        let mut pages = Vec::new();
        for page in first_page..=last_page.min(first_page + 1) {
            pages.push((page as u32, png_bytes()));
        }
        Ok(pages)
    }
}

#[derive(Default)]
struct FakeRunner {
    processes: Mutex<Vec<Value>>,
    killed: AtomicUsize,
}

#[async_trait]
impl TurnRunner for FakeRunner {
    async fn run(
        &self,
        _request: TurnRunRequest,
        _events: mpsc::Sender<hermes_contracts::TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        Ok(TurnOutcome::default())
    }

    fn process_list(&self, _session_id: &str) -> Option<Value> {
        Some(json!({"processes": self.processes.lock().unwrap().clone()}))
    }

    async fn process_kill(&self, _session_id: &str, process_id: &str) -> Option<Value> {
        if process_id == "missing" {
            return Some(json!({"status": "not_found", "session_id": process_id}));
        }
        self.killed.fetch_add(1, Ordering::SeqCst);
        Some(json!({
            "status": "killed",
            "session_id": process_id,
            "command": "sleep 30",
            "exit_code": null,
            "output": "",
        }))
    }

    fn process_stop(&self, _session_id: &str) -> Option<usize> {
        Some(3)
    }
}

struct CaptureExecutor {
    seen: Arc<Mutex<Vec<(String, PathBuf)>>>,
    output: ShellOutput,
}

impl ShellExecutor for CaptureExecutor {
    fn run(&self, command: &str, cwd: &Path) -> Result<ShellOutput, String> {
        self.seen
            .lock()
            .unwrap()
            .push((command.to_owned(), cwd.to_path_buf()));
        Ok(self.output.clone())
    }
}

#[tokio::test]
async fn clipboard_image_and_file_attachments() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(workspace.join("data")).unwrap();
    std::fs::write(workspace.join("data").join("exam.csv"), "a,b\n1,2\n").unwrap();
    let screenshot = workspace.join("Screenshot 2026.png");
    std::fs::write(&screenshot, png_bytes()).unwrap();
    let notes = workspace.join("notes.txt");
    std::fs::write(&notes, "host notes").unwrap();
    let outside = dir.path().join("outside notes.txt");
    std::fs::write(&outside, "outside workspace").unwrap();
    let clipboard = Arc::new(QueueClipboard {
        items: Mutex::new(VecDeque::from([
            ClipboardRead::Image(png_bytes()),
            ClipboardRead::Failed { has_image: true },
            ClipboardRead::NoImage,
        ])),
    });
    let server = RpcServer::with_profile_backend(root.clone())
        .with_clipboard_image_source(clipboard)
        .with_pdf_renderer(Arc::new(FakePdfRenderer));
    let mut wire = Wire::connect(server).await;

    let created = wire
        .result(
            "session.create",
            json!({"cwd": workspace.to_string_lossy()}),
        )
        .await;
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let pasted = wire
        .result("clipboard.paste", json!({"session_id": sid}))
        .await;
    assert_eq!(pasted["attached"], true);
    let pasted_path = PathBuf::from(pasted["path"].as_str().unwrap());
    assert_eq!(pasted_path.parent(), Some(root.join("images").as_path()));
    assert_eq!(std::fs::read(&pasted_path).unwrap(), png_bytes());
    assert_eq!(pasted["count"], 1);
    assert_eq!(pasted["width"], 1);
    assert_eq!(pasted["height"], 1);
    let failed = wire
        .result("clipboard.paste", json!({"session_id": sid}))
        .await;
    assert_eq!(failed["attached"], false);
    assert_eq!(
        failed["message"],
        "Clipboard has image but extraction failed"
    );
    let none = wire
        .result("clipboard.paste", json!({"session_id": sid}))
        .await;
    assert_eq!(none["attached"], false);
    assert_eq!(none["message"], "No image found in clipboard");

    let uploaded = wire
        .result(
            "image.attach_bytes",
            json!({
                "session_id": sid,
                "content_base64": format!("data:image/png;base64,{}", base64(&png_bytes())),
                "filename": "shot.png",
            }),
        )
        .await;
    assert_eq!(uploaded["attached"], true);
    assert_eq!(uploaded["count"], 2);
    assert_eq!(uploaded["bytes"], png_bytes().len() as u64);
    assert!(PathBuf::from(uploaded["path"].as_str().unwrap()).exists());
    assert_eq!(
        wire.error(
            "image.attach_bytes",
            json!({"session_id": sid, "content_base64": "!!!not base64!!!"}),
        )
        .await["code"],
        4017
    );
    assert_eq!(
        wire.error(
            "image.attach_bytes",
            json!({
                "session_id": sid,
                "content_base64": base64(&png_bytes()),
                "filename": "evil.exe",
            }),
        )
        .await["code"],
        4016
    );

    let attached = wire
        .result(
            "image.attach",
            json!({"session_id": sid, "path": format!("{} describe this", screenshot.display())}),
        )
        .await;
    assert_eq!(attached["attached"], true);
    assert_eq!(attached["name"], "Screenshot 2026.png");
    assert_eq!(attached["remainder"], "describe this");
    assert_eq!(attached["text"], "describe this");
    assert_eq!(attached["count"], 3);

    let detach_path = attached["path"].as_str().unwrap();
    let detached = wire
        .result(
            "image.detach",
            json!({"session_id": sid, "path": detach_path}),
        )
        .await;
    assert_eq!(detached["detached"], true);
    assert_eq!(detached["count"], 2);
    assert_eq!(
        wire.result(
            "image.detach",
            json!({"session_id": sid, "path": detach_path}),
        )
        .await["detached"],
        false
    );

    let dropped = wire
        .result(
            "input.detect_drop",
            json!({"session_id": sid, "text": format!("{} explain", screenshot.display())}),
        )
        .await;
    assert_eq!(dropped["matched"], true);
    assert_eq!(dropped["is_image"], true);
    assert_eq!(dropped["text"], "explain");
    assert_eq!(dropped["count"], 3);
    let dropped_file = wire
        .result(
            "input.detect_drop",
            json!({"session_id": sid, "text": notes.to_string_lossy()}),
        )
        .await;
    assert_eq!(dropped_file["matched"], true);
    assert_eq!(dropped_file["is_image"], false);
    assert!(
        dropped_file["text"]
            .as_str()
            .unwrap()
            .starts_with("[User attached file:")
    );

    let staged = wire
        .result(
            "file.attach",
            json!({
                "session_id": sid,
                "name": "notes.txt",
                "data_url": format!("data:text/plain;base64,{}", base64(b"hello world")),
            }),
        )
        .await;
    assert_eq!(staged["attached"], true);
    assert_eq!(staged["uploaded"], true);
    assert_eq!(
        staged["path"],
        root.canonicalize()
            .unwrap()
            .join("attachments")
            .join("notes.txt")
            .to_string_lossy()
            .as_ref()
    );
    assert_eq!(
        staged["ref_text"],
        format!("@file:{}", staged["path"].as_str().unwrap())
    );
    assert_eq!(
        std::fs::read_to_string(staged["path"].as_str().unwrap()).unwrap(),
        "hello world"
    );
    let staged_again = wire
        .result(
            "file.attach",
            json!({
                "session_id": sid,
                "name": "notes.txt",
                "data_url": format!("data:text/plain;base64,{}", base64(b"second")),
            }),
        )
        .await;
    assert_ne!(staged_again["path"], staged["path"]);
    assert!(
        staged_again["path"]
            .as_str()
            .unwrap()
            .ends_with("notes-2.txt")
    );

    let in_workspace = wire
        .result(
            "file.attach",
            json!({"session_id": sid, "path": workspace.join("data").join("exam.csv").to_string_lossy()}),
        )
        .await;
    assert_eq!(in_workspace["uploaded"], false);
    assert_eq!(in_workspace["ref_path"], "data/exam.csv");
    assert_eq!(in_workspace["ref_text"], "@file:data/exam.csv");
    let copied_outside = wire
        .result(
            "file.attach",
            json!({"session_id": sid, "path": outside.to_string_lossy()}),
        )
        .await;
    assert_eq!(copied_outside["uploaded"], true);
    assert_eq!(
        std::fs::read_to_string(copied_outside["path"].as_str().unwrap()).unwrap(),
        "outside workspace"
    );
    assert!(
        copied_outside["ref_text"]
            .as_str()
            .unwrap()
            .starts_with("@file:`")
    );
    assert_eq!(
        wire.error(
            "file.attach",
            json!({"session_id": sid, "path": "/definitely/missing.txt"}),
        )
        .await["code"],
        5028
    );
    assert_eq!(
        wire.error(
            "image.attach_bytes",
            json!({"session_id": "nope", "content_base64": "eA=="})
        )
        .await["code"],
        4001
    );

    assert_eq!(
        wire.error(
            "pdf.attach",
            json!({"session_id": sid, "content_base64": base64(b"not a pdf")}),
        )
        .await["code"],
        4017
    );
    assert_eq!(
        wire.error("pdf.attach", json!({"session_id": sid})).await["code"],
        4015
    );
    let pdf = wire
        .result(
            "pdf.attach",
            json!({
                "session_id": sid,
                "content_base64": base64(b"%PDF-1.4\nfixture"),
                "filename": "doc.pdf",
                "first_page": 1,
                "last_page": 2,
            }),
        )
        .await;
    assert_eq!(pdf["attached"], true);
    assert_eq!(pdf["filename"], "doc.pdf");
    assert_eq!(pdf["pages_attached"], 2);
    assert_eq!(pdf["pages"][0]["page"], 1);
    assert_eq!(pdf["pages"][1]["page"], 2);
    assert_eq!(
        wire.error(
            "pdf.attach",
            json!({
                "session_id": sid,
                "content_base64": base64(b"%PDF-1.4\nfixture"),
                "first_page": 1,
                "last_page": 30,
            }),
        )
        .await["code"],
        4019
    );
}

#[tokio::test]
async fn shell_process_and_runtime_describe() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let executor = Arc::new(CaptureExecutor {
        seen: Arc::clone(&seen),
        output: ShellOutput {
            stdout: "visible token sk-super-secret-1234567890\n".to_owned(),
            stderr: "diagnostic\n".to_owned(),
            code: 0,
        },
    });
    let runner = Arc::new(FakeRunner::default());
    runner.processes.lock().unwrap().push(json!({
        "session_id": "proc_1",
        "command": "sleep 30",
        "status": "running",
    }));
    let server = RpcServer::new(root.clone(), runner).with_shell_executor(executor);
    let mut wire = Wire::connect(server).await;

    let shell = wire
        .result("shell.exec", json!({"command": "echo safe"}))
        .await;
    assert_eq!(shell["code"], 0);
    assert_eq!(shell["stderr"], "diagnostic\n");
    assert!(shell["stdout"].as_str().unwrap().contains("visible"));
    assert!(
        !shell["stdout"]
            .as_str()
            .unwrap()
            .contains("sk-super-secret-1234567890")
    );
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "echo safe");
        assert_eq!(seen[0].1, root);
    }
    assert_eq!(
        wire.error("shell.exec", json!({"command": ""})).await["code"],
        4004
    );
    let hardline = wire
        .error("shell.exec", json!({"command": "rm -rf /"}))
        .await;
    assert_eq!(hardline["code"], 4005);
    assert!(hardline["message"].as_str().unwrap().contains("hardline"));

    let real_server = RpcServer::with_profile_backend(root.clone());
    let mut real = Wire::connect(real_server).await;
    let real_shell = real
        .result("shell.exec", json!({"command": "echo hello-slice2"}))
        .await;
    assert!(
        real_shell["stdout"]
            .as_str()
            .unwrap()
            .contains("hello-slice2"),
        "{real_shell}"
    );

    let listed = wire
        .result("process.list", json!({"session_id": "s1"}))
        .await;
    assert_eq!(listed["processes"][0]["session_id"], "proc_1");
    let killed = wire
        .result(
            "process.kill",
            json!({"session_id": "s1", "process_id": "proc_1"}),
        )
        .await;
    assert_eq!(killed["status"], "killed");
    assert_eq!(
        wire.error(
            "process.kill",
            json!({"session_id": "s1", "process_id": "missing"}),
        )
        .await["code"],
        4044
    );
    assert_eq!(
        wire.error("process.kill", json!({"session_id": "s1"}))
            .await["code"],
        4012
    );
    assert_eq!(
        wire.result("process.stop", json!({"session_id": "s1"}))
            .await,
        json!({"killed": 3, "delegations": 0})
    );
    assert_eq!(wire.error("process.list", json!({})).await["code"], 4012);

    let described = wire.result("runtime.describe", json!({})).await;
    assert!(!described["instance_id"].as_str().unwrap().is_empty());
    assert_eq!(described["authority_epoch"], 1);
    let capabilities = described["capabilities"].as_array().unwrap();
    assert!(capabilities.contains(&json!("clarify-batch-v1")));
    assert!(capabilities.contains(&json!("plugin-rpc-v1")));
    assert_eq!(described["session_create"]["sources"][0], "acp");
    let parameters = described["session_create"]["parameters"]
        .as_array()
        .unwrap();
    assert!(parameters.contains(&json!("client")));
    assert_eq!(described["skin"]["name"], "default");
}

struct FakeVoice;

impl VoiceBackend for FakeVoice {
    fn requirements(&self, _profile_root: &Path) -> VoiceRequirements {
        VoiceRequirements {
            available: true,
            audio_available: true,
            stt_available: true,
            details: "fake".to_owned(),
        }
    }

    fn wake_requirements(&self, _profile_root: &Path) -> WakeRequirements {
        WakeRequirements {
            available: true,
            provider: "test".to_owned(),
            phrase: "hey hermes".to_owned(),
            hint: String::new(),
            local_input_available: true,
        }
    }

    fn start_recording(&self, _session_id: &str, _config: &Value) -> Result<bool, String> {
        Ok(true)
    }

    fn speak(&self, _text: &str) -> Result<(), String> {
        Ok(())
    }

    fn feed_pcm(&self, pcm: &[u8]) -> bool {
        !pcm.is_empty()
    }
}

#[tokio::test]
async fn voice_and_wake_seams_and_ownership() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    std::fs::write(
        root.join("config.yaml"),
        "voice:\n  record_key: ctrl+o\n  stop_phrases:\n    - stop\nwake_word:\n  enabled: true\n  surface: auto\n  phrase: hey hermes\n",
    )
    .unwrap();
    let server =
        RpcServer::with_profile_backend(root.clone()).with_voice_backend(Arc::new(FakeVoice));
    let mut wire = Wire::connect(server.clone()).await;
    let mut other = Wire::connect(server).await;

    let status = wire
        .result("voice.toggle", json!({"action": "status"}))
        .await;
    assert_eq!(status["enabled"], false);
    assert_eq!(status["tts"], false);
    assert_eq!(status["record_key"], "ctrl+o");
    assert_eq!(status["available"], true);
    let on = wire.result("voice.toggle", json!({"action": "on"})).await;
    assert_eq!(on["enabled"], true);
    assert_eq!(on["stop_hint"], "Say \"stop\" to end the voice chat.");
    let tts = wire.result("voice.toggle", json!({"action": "tts"})).await;
    assert_eq!(tts["tts"], true);
    assert_eq!(
        wire.error("voice.toggle", json!({"action": "bogus"})).await["code"],
        4013
    );
    let recording = wire
        .result(
            "voice.record",
            json!({"action": "start", "session_id": "a"}),
        )
        .await;
    assert_eq!(recording["status"], "recording");
    let busy = wire
        .error(
            "voice.record",
            json!({"action": "start", "session_id": "b"}),
        )
        .await;
    assert_eq!(busy["code"], 4016);
    assert_eq!(
        wire.result("voice.record", json!({"action": "stop"})).await["status"],
        "stopped"
    );
    assert_eq!(
        wire.error("voice.record", json!({"action": "bogus"})).await["code"],
        4019
    );
    assert_eq!(
        wire.result("voice.tts", json!({"text": "hello"})).await,
        json!({"status": "speaking"})
    );
    assert_eq!(
        wire.error("voice.tts", json!({"text": ""})).await["code"],
        4020
    );

    let started = wire
        .result("wake.start", json!({"surface": "gui", "session_id": "s"}))
        .await;
    assert_eq!(started["started"], true);
    assert_eq!(started["provider"], "test");
    assert_eq!(started["owner_surface"], "gui");
    assert_eq!(started["sample_rate"], 16000);
    assert_eq!(started["frame_length"], 1280);
    let owned = other.result("wake.start", json!({"surface": "tui"})).await;
    assert_eq!(
        owned,
        json!({"started": false, "reason": "owned", "owner_surface": "gui"})
    );
    let wake_busy = other
        .result(
            "voice.record",
            json!({"action": "start", "session_id": "x"}),
        )
        .await;
    assert_eq!(wake_busy, json!({"status": "busy", "reason": "wake_owned"}));
    let denied_stop = other.result("wake.stop", json!({})).await;
    assert_eq!(
        denied_stop,
        json!({"stopped": false, "reason": "not_owner", "disabled_persisted": false})
    );
    let status = wire.result("wake.status", json!({})).await;
    assert_eq!(status["listening"], true);
    assert_eq!(status["owned_by_caller"], true);
    assert_eq!(status["owner_surface"], "gui");
    assert_eq!(status["phrase"], "hey hermes");
    assert_eq!(status["available"], true);
    assert_eq!(status["enabled"], true);
    assert_eq!(status["local_input_available"], true);
    let paused = wire.result("wake.pause", json!({})).await;
    assert_eq!(paused, json!({"paused": true, "reason": null}));
    let paused_again = other.result("wake.pause", json!({})).await;
    assert_eq!(
        paused_again,
        json!({"paused": false, "reason": "not_owner"})
    );
    assert_eq!(
        wire.error("wake.feed", json!({"pcm": "!!!"})).await["code"],
        4001
    );
    assert_eq!(
        wire.error(
            "wake.feed",
            json!({"pcm": base64(b"abcd"), "sample_rate": 8000})
        )
        .await["code"],
        4001
    );
    let fed = wire
        .result(
            "wake.feed",
            json!({"pcm": base64(b"\x00\x01\x02\x03"), "sample_rate": 16000}),
        )
        .await;
    assert_eq!(fed["fed"], true);
    let other_feed = other
        .result("wake.feed", json!({"pcm": base64(b"\x00\x01")}))
        .await;
    assert_eq!(other_feed, json!({"fed": false, "reason": "not_owner"}));
    assert_eq!(
        wire.result("wake.resume", json!({})).await,
        json!({"resumed": true, "reason": null})
    );
    let stopped = wire.result("wake.stop", json!({})).await;
    assert_eq!(
        stopped,
        json!({"stopped": true, "reason": null, "disabled_persisted": false})
    );
    let status = wire.result("wake.status", json!({})).await;
    assert_eq!(status["listening"], false);

    // Default backend fails closed.
    let default_root = profile_dir(&tempfile::tempdir().unwrap());
    let mut default_wire = Wire::connect(RpcServer::with_profile_backend(default_root)).await;
    let default_status = default_wire
        .result("voice.toggle", json!({"action": "status"}))
        .await;
    assert_eq!(default_status["available"], false);
    default_wire
        .result("voice.toggle", json!({"action": "on"}))
        .await;
    assert_eq!(
        default_wire
            .error(
                "voice.record",
                json!({"action": "start", "session_id": "s"}),
            )
            .await["code"],
        5025
    );
    assert_eq!(
        default_wire.error("voice.tts", json!({"text": "hi"})).await["code"],
        5026
    );
    let default_wake = default_wire
        .result("wake.start", json!({"surface": "tui"}))
        .await;
    assert_eq!(default_wake["started"], false);
    assert_eq!(default_wake["reason"], "unavailable");
    let default_wake_status = default_wire.result("wake.status", json!({})).await;
    assert_eq!(default_wake_status["available"], false);
    assert_eq!(default_wake_status["owned_by_caller"], false);
}

struct FakeDisplay {
    running: AtomicBool,
    stops: AtomicUsize,
    start_calls: AtomicUsize,
}

impl FakeDisplay {
    fn new(running: bool) -> Self {
        Self {
            running: AtomicBool::new(running),
            stops: AtomicUsize::new(0),
            start_calls: AtomicUsize::new(0),
        }
    }

    fn status_value(&self) -> Value {
        let running = self.running.load(Ordering::SeqCst);
        json!({
            "supported": true,
            "installed": true,
            "running": running,
            "geometry": "1280x800",
            "pid": if running { json!(4242) } else { Value::Null },
            "display": if running { json!(":1") } else { Value::Null },
            "missing": [],
        })
    }
}

impl DisplayBackend for FakeDisplay {
    fn status(&self, _profile_root: &Path) -> Result<Value, String> {
        Ok(self.status_value())
    }

    fn start(&self, _profile_root: &Path) -> Result<Value, String> {
        self.start_calls.fetch_add(1, Ordering::SeqCst);
        self.running.store(true, Ordering::SeqCst);
        Ok(self.status_value())
    }

    fn stop(&self, _profile_root: &Path) -> Result<bool, String> {
        self.stops.fetch_add(1, Ordering::SeqCst);
        let was_running = self.running.swap(false, Ordering::SeqCst);
        Ok(was_running)
    }

    fn thumbnail(&self, _profile_root: &Path) -> Result<Option<String>, String> {
        if self.running.load(Ordering::SeqCst) {
            Ok(Some("data:image/jpeg;base64,SECRET".to_owned()))
        } else {
            Ok(None)
        }
    }

    fn observe_ready(&self, _profile_root: &Path) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    fn install(&self, _profile_root: &Path) -> Result<Option<String>, String> {
        Ok(Some("sudo apt-get install -y x".to_owned()))
    }

    fn switch_sandbox_image(&self, _profile_root: &Path, approve: bool) -> Result<String, String> {
        Ok(if approve {
            "img:new".to_owned()
        } else {
            "img:old".to_owned()
        })
    }
}

#[tokio::test]
async fn display_lease_viewer_and_operations() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let default_server = RpcServer::with_profile_backend(root.clone());
    let mut default_wire = Wire::connect(default_server).await;
    let default_status = default_wire.result("display.status", json!({})).await;
    assert_eq!(default_status["supported"], false);
    assert_eq!(default_status["running"], false);
    assert_eq!(default_status["lease"]["holder"], "agent");
    assert!(default_status["profile_key"].is_string());
    assert_eq!(
        default_wire.error("display.start", json!({})).await["code"],
        5300
    );
    assert_eq!(
        default_wire.error("display.observe", json!({})).await["code"],
        5300
    );
    assert_eq!(
        default_wire.result("display.thumbnail", json!({})).await["data_url"],
        Value::Null
    );
    assert_eq!(
        default_wire.error("display.install", json!({})).await["code"],
        5300
    );
    assert_eq!(
        default_wire
            .error("display.switchSandboxImage", json!({"approve": true}))
            .await["code"],
        5300
    );

    let fake = Arc::new(FakeDisplay::new(false));
    let server = RpcServer::with_profile_backend(root.clone()).with_display_backend(fake.clone());
    let mut owner = Wire::connect(server.clone()).await;
    let mut stranger = Wire::connect(server).await;

    let started = owner.result("display.start", json!({})).await;
    assert_eq!(started["running"], true);
    assert_eq!(started["lease"]["holder"], "agent");
    assert_eq!(fake.start_calls.load(Ordering::SeqCst), 1);

    let observed = owner
        .result("display.observe", json!({"viewer_id": "victim"}))
        .await;
    let viewer_id = observed["viewer_id"].as_str().unwrap().to_owned();
    assert_ne!(viewer_id, "victim");
    assert!(viewer_id.len() >= 16);
    assert_eq!(observed["path"], "/api/display/ws");
    assert!(observed["ticket"].as_str().unwrap().starts_with("display_"));
    let status = owner.result("display.status", json!({})).await;
    let status_text = serde_json::to_string(&status).unwrap();
    assert!(!status_text.contains(&viewer_id));

    let forged = owner
        .error("display.lease.acquire", json!({"viewer_id": "made-up"}))
        .await;
    assert_eq!(forged["code"], 5300);
    assert_eq!(forged["data"]["code"], "viewer_mismatch");
    let acquired = owner
        .result(
            "display.lease.acquire",
            json!({"viewer_id": viewer_id, "reason": "help"}),
        )
        .await;
    assert_eq!(acquired["lease"]["holder"], "human");
    assert!(acquired["lease"]["viewer_hash"].is_string());
    assert_eq!(acquired["lease"]["viewer_id"], Value::Null);
    assert_eq!(acquired["lease"]["reason"], "help");

    let suppressed = owner.result("display.thumbnail", json!({})).await;
    assert_eq!(suppressed["data_url"], Value::Null);
    assert_eq!(suppressed["suppressed"], "human_has_control");
    let release_without = owner.error("display.lease.release", json!({})).await;
    assert_eq!(release_without["code"], 5300);
    assert_eq!(release_without["data"]["code"], "viewer_mismatch");
    let stolen = stranger
        .error("display.lease.release", json!({"viewer_id": viewer_id}))
        .await;
    assert_eq!(stolen["data"]["code"], "viewer_mismatch");
    let stop_refused = owner.error("display.stop", json!({})).await;
    assert_eq!(stop_refused["data"]["code"], "viewer_mismatch");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 0);

    let released = owner
        .result("display.lease.release", json!({"viewer_id": viewer_id}))
        .await;
    assert_eq!(released["lease"]["holder"], "agent");
    let thumb = owner.result("display.thumbnail", json!({})).await;
    assert!(thumb["data_url"].as_str().unwrap().ends_with("SECRET"));
    let again = owner
        .result("display.observe", json!({"viewer_id": viewer_id}))
        .await;
    assert_eq!(again["viewer_id"], viewer_id);
    let stranger_obs = stranger
        .result("display.observe", json!({"viewer_id": viewer_id}))
        .await;
    assert_ne!(stranger_obs["viewer_id"], viewer_id);

    owner
        .result("display.lease.acquire", json!({"viewer_id": viewer_id}))
        .await;
    let forced = owner.result("display.stop", json!({"force": true})).await;
    assert_eq!(forced["stopped"], true);
    assert_eq!(forced["lease"]["holder"], "agent");
    assert_eq!(fake.stops.load(Ordering::SeqCst), 1);

    let installed = owner.result("display.install", json!({})).await;
    assert_eq!(installed["started"], true);
    assert_eq!(installed["command"], "sudo apt-get install -y x");
    let switched = owner
        .result("display.switchSandboxImage", json!({"approve": true}))
        .await;
    assert_eq!(switched["docker_image"], "img:new");
}

struct FakeConnectors {
    calls: Mutex<Vec<String>>,
}

impl ConnectorRegistry for FakeConnectors {
    fn available(&self, _profile_root: &Path) -> bool {
        true
    }

    fn list(
        &self,
        _profile_root: &Path,
        _owner: &Value,
        _params: &Map<String, Value>,
    ) -> Result<Value, hermes_rpc::RpcError> {
        self.calls.lock().unwrap().push("list".to_owned());
        Ok(json!({"available": true, "connectors": [{
            "connector": "notion",
            "enabled": true,
            "connected": true,
            "connection_status": "active",
            "status_reason": null,
            "gateway_disabled_tools": [],
        }]}))
    }

    fn catalog(&self, _profile_root: &Path) -> Result<Value, hermes_rpc::RpcError> {
        self.calls.lock().unwrap().push("catalog".to_owned());
        Ok(
            json!({"connectors": [{"slug": "notion", "name": "Notion", "description": "Docs", "category": "Productivity", "logo_url": null}]}),
        )
    }

    fn accounts(
        &self,
        _profile_root: &Path,
        connector: Option<&str>,
    ) -> Result<Value, hermes_rpc::RpcError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("accounts:{connector:?}"));
        Ok(json!({"accounts": []}))
    }

    fn connect(
        &self,
        _profile_root: &Path,
        _owner: &Value,
        params: &Map<String, Value>,
    ) -> Result<Value, hermes_rpc::RpcError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("connect:{}", params["connectors"]));
        Ok(json!({
            "op_id": "op-1",
            "seq": 1,
            "deadline_at": 123.0,
            "settled": false,
            "settled_at": null,
            "settled_by": null,
            "targets": [{
                "name": "notion",
                "kind": "connector",
                "action": "connect",
                "state": "pending",
            }],
        }))
    }

    fn operation_status(
        &self,
        _profile_root: &Path,
        _owner: Option<&Value>,
        op_id: &str,
    ) -> Result<Value, hermes_rpc::RpcError> {
        self.calls.lock().unwrap().push(format!("status:{op_id}"));
        Ok(json!({"op_id": op_id, "seq": 1, "deadline_at": 123.0, "settled": false, "targets": []}))
    }

    fn operation_wake(
        &self,
        _profile_root: &Path,
        _owner: Option<&Value>,
        op_id: &str,
    ) -> Result<Value, hermes_rpc::RpcError> {
        self.calls.lock().unwrap().push(format!("wake:{op_id}"));
        Ok(json!({"status": "ok"}))
    }

    fn connection_respond(
        &self,
        _profile_root: &Path,
        _owner: Option<&Value>,
        op_id: &str,
        _result: &Value,
    ) -> Result<Value, hermes_rpc::RpcError> {
        self.calls.lock().unwrap().push(format!("respond:{op_id}"));
        Ok(json!({"status": "ok", "settled": true}))
    }

    fn policy_get(&self, _profile_root: &Path) -> Result<Value, hermes_rpc::RpcError> {
        Ok(
            json!({"layers": [], "effective": {"mode": "unrestricted", "version": 1, "revision": "0", "issued_at_ms": 0}}),
        )
    }
}

#[tokio::test]
async fn connectors_registry_and_refusals() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let mut default_wire = Wire::connect(RpcServer::with_profile_backend(root.clone())).await;
    let account = json!({"owner": {"type": "account"}});
    assert_eq!(
        default_wire
            .result("connectors.list", account.clone())
            .await,
        json!({"available": false, "connectors": []})
    );
    assert_eq!(
        default_wire.error("connectors.list", json!({})).await["data"]["reason"],
        "INVALID_PARAMS"
    );
    let not_owner = default_wire
        .error(
            "connectors.list",
            json!({"owner": {"type": "session", "session_id": "nope"}}),
        )
        .await;
    assert_eq!(not_owner["code"], 4001);
    assert_eq!(not_owner["data"]["reason"], "NOT_OWNER");
    let unavailable = default_wire.error("connectors.catalog", json!({})).await;
    assert_eq!(unavailable["code"], 4031);
    assert_eq!(unavailable["data"]["reason"], "CONNECTORS_UNAVAILABLE");
    let connect_refused = default_wire
        .error(
            "connectors.connect",
            json!({"owner": {"type": "account"}, "connectors": ["gmail"]}),
        )
        .await;
    assert_eq!(connect_refused["code"], 4031);
    assert_eq!(
        default_wire
            .error(
                "connectors.connect",
                json!({"owner": {"type": "account"}, "connectors": ["a", "b"], "alias": "work"}),
            )
            .await["data"]["reason"],
        "INVALID_PARAMS"
    );
    let unknown_op = default_wire
        .error(
            "connectors.operation.status",
            json!({"owner": {"type": "account"}, "op_id": "x"}),
        )
        .await;
    assert_eq!(unknown_op["code"], 4004);
    assert_eq!(unknown_op["data"]["reason"], "UNKNOWN_OPERATION");
    let bad_answer = default_wire
        .error(
            "connection.respond",
            json!({
                "owner": {"type": "account"},
                "op_id": "x",
                "result": {"targets": [{"name": "gmail", "status": "connected"}]},
            }),
        )
        .await;
    assert_eq!(bad_answer["code"], 4002);
    assert_eq!(bad_answer["data"]["reason"], "INVALID_ANSWER");

    let fake = Arc::new(FakeConnectors {
        calls: Mutex::new(Vec::new()),
    });
    let server = RpcServer::with_profile_backend(root).with_connector_registry(fake.clone());
    let mut wire = Wire::connect(server).await;
    let listed = wire.result("connectors.list", account.clone()).await;
    assert_eq!(listed["available"], true);
    assert_eq!(listed["connectors"][0]["connector"], "notion");
    assert_eq!(
        wire.result("connectors.catalog", json!({})).await["connectors"][0]["slug"],
        "notion"
    );
    assert_eq!(
        wire.result("connectors.accounts", json!({"connector": "notion"}))
            .await,
        json!({"accounts": []})
    );
    assert_eq!(
        wire.error("connectors.accounts", json!({"connector": "Not A Slug"}))
            .await["data"]["reason"],
        "INVALID_PARAMS"
    );
    let connected = wire
        .result(
            "connectors.connect",
            json!({"owner": {"type": "account"}, "connectors": ["notion"], "alias": "work"}),
        )
        .await;
    assert_eq!(connected["op_id"], "op-1");
    assert_eq!(
        wire.result(
            "connectors.operation.status",
            json!({"owner": {"type": "account"}, "op_id": "op-1"}),
        )
        .await["op_id"],
        "op-1"
    );
    assert_eq!(
        wire.result(
            "connectors.operation.wake",
            json!({"owner": {"type": "account"}, "op_id": "op-1"}),
        )
        .await,
        json!({"status": "ok"})
    );
    let responded = wire
        .result(
            "connection.respond",
            json!({
                "owner": {"type": "account"},
                "op_id": "op-1",
                "result": {"targets": [{"name": "notion", "status": "skipped"}], "settled_by": "continue"},
            }),
        )
        .await;
    assert_eq!(responded, json!({"status": "ok", "settled": true}));
    let policy = wire.result("connectors.policy.get", json!({})).await;
    assert_eq!(policy["effective"]["mode"], "unrestricted");
    let calls = fake.calls.lock().unwrap().clone();
    assert!(calls.iter().any(|call| call == "list"));
    assert!(calls.iter().any(|call| call == "connect:[\"notion\"]"));
    assert!(calls.iter().any(|call| call == "respond:op-1"));
}

struct FakeBilling;

impl BillingBackend for FakeBilling {
    fn state(&self, _profile_root: &Path) -> Value {
        json!({"ok": true, "logged_in": true, "balance_usd": "12.5", "free_tier_account": false})
    }

    fn usage_bars(&self, _profile_root: &Path) -> Value {
        json!({"ok": true, "available": true, "plan_name": "Plus"})
    }

    fn subscription_state(&self, _profile_root: &Path) -> Value {
        json!({"ok": true, "logged_in": true, "paid_plan": true, "error": null})
    }

    fn call(&self, method: &str, params: &Map<String, Value>) -> Value {
        match method {
            "billing.step_up" => json!({"ok": true, "granted": true}),
            "billing.charge" => json!({
                "ok": true,
                "charge_id": "charge-1",
                "idempotency_key": params.get("idempotency_key").cloned().unwrap_or(Value::Null),
            }),
            "subscription.upgrade" => json!({"ok": true, "status": "upgraded"}),
            _ => json!({"ok": true}),
        }
    }
}

#[tokio::test]
async fn billing_envelopes_and_backend() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    let mut wire = Wire::connect(RpcServer::with_profile_backend(root.clone())).await;
    let state = wire.result("billing.state", json!({})).await;
    assert_eq!(state["ok"], true);
    assert_eq!(state["logged_in"], false);
    assert_eq!(state["free_tier_account"], false);
    assert_eq!(
        wire.result("usage.bars", json!({})).await,
        json!({"ok": true, "available": false})
    );
    assert_eq!(
        wire.result("subscription.state", json!({})).await,
        json!({"ok": true, "logged_in": false, "error": "could not load subscription state"})
    );
    let invalid_charge = wire.result("billing.charge", json!({})).await;
    assert_eq!(invalid_charge["ok"], false);
    assert_eq!(invalid_charge["error"], "invalid_request");
    assert_eq!(invalid_charge["message"], "amount_usd is required");
    let offline_charge = wire
        .result("billing.charge", json!({"amount_usd": 5}))
        .await;
    assert_eq!(offline_charge["ok"], false);
    assert_eq!(offline_charge["error"], "invalid_token");
    assert!(offline_charge["idempotency_key"].as_str().unwrap().len() >= 16);
    let keyed = wire
        .result(
            "billing.charge",
            json!({"amount_usd": 5, "idempotency_key": "retry-key"}),
        )
        .await;
    assert_eq!(keyed["idempotency_key"], "retry-key");
    assert_eq!(
        wire.result("billing.charge_status", json!({})).await,
        json!({"ok": false, "error": "invalid_charge_id", "message": "charge_id is required"})
    );
    assert_eq!(
        wire.result("billing.auto_reload", json!({"enabled": true}))
            .await["message"],
        "threshold and top_up_amount are required"
    );
    assert_eq!(
        wire.result("billing.keep_going_on_credits", json!({"enabled": "true"}))
            .await["message"],
        "enabled (bool) is required"
    );
    assert_eq!(
        wire.result("subscription.preview", json!({})).await["message"],
        "subscription_type_id is required"
    );
    assert_eq!(
        wire.result("subscription.change", json!({})).await["message"],
        "subscription_type_id or cancel is required"
    );
    assert_eq!(
        wire.result("subscription.upgrade", json!({})).await["message"],
        "subscription_type_id is required"
    );
    let step_up = wire.result("billing.step_up", json!({})).await;
    assert_eq!(step_up["ok"], false);
    assert_eq!(step_up["granted"], false);

    let fake_wire = Wire::connect(
        RpcServer::with_profile_backend(root).with_billing_backend(Arc::new(FakeBilling)),
    )
    .await;
    let mut fake_wire = fake_wire;
    assert_eq!(
        fake_wire.result("billing.state", json!({})).await["balance_usd"],
        "12.5"
    );
    assert_eq!(
        fake_wire.result("usage.bars", json!({})).await["plan_name"],
        "Plus"
    );
    assert_eq!(
        fake_wire.result("subscription.state", json!({})).await["paid_plan"],
        true
    );
    assert_eq!(
        fake_wire.result("billing.step_up", json!({})).await,
        json!({"ok": true, "granted": true})
    );
    let charged = fake_wire
        .result(
            "billing.charge",
            json!({"amount_usd": 10, "idempotency_key": "k"}),
        )
        .await;
    assert_eq!(charged["charge_id"], "charge-1");
    assert_eq!(charged["idempotency_key"], "k");
    let upgraded = fake_wire
        .result(
            "subscription.upgrade",
            json!({"subscription_type_id": "plus", "idempotency_key": "up"}),
        )
        .await;
    assert_eq!(upgraded["status"], "upgraded");
    assert_eq!(upgraded["idempotency_key"], "up");
}

#[tokio::test]
async fn browser_client_activity_and_model_keys() {
    let dir = tempfile::tempdir().unwrap();
    let root = profile_dir(&dir);
    std::fs::write(
        root.join("config.yaml"),
        "browser:\n  cdp_url: http://127.0.0.1:9222\n",
    )
    .unwrap();
    let mut wire = Wire::connect(RpcServer::with_profile_backend(root.clone())).await;

    let status = wire
        .result("browser.manage", json!({"action": "status"}))
        .await;
    assert_eq!(status["connected"], true);
    assert_eq!(status["url"], "http://127.0.0.1:9222");
    let disconnected = wire
        .result("browser.manage", json!({"action": "disconnect"}))
        .await;
    assert_eq!(disconnected, json!({"connected": false}));
    let connected = wire
        .result(
            "browser.manage",
            json!({"action": "connect", "url": "localhost:9222/json/version"}),
        )
        .await;
    assert_eq!(
        connected,
        json!({"connected": true, "url": "http://127.0.0.1:9222"})
    );
    let explicit = wire
        .result(
            "browser.manage",
            json!({"action": "connect", "url": "ws://example.com:9222/devtools/browser/abc"}),
        )
        .await;
    assert_eq!(
        explicit,
        json!({"connected": true, "url": "ws://example.com:9222/devtools/browser/abc"})
    );
    for bad in [
        "ftp://example.com",
        "http:///nope",
        "http://example.com:notaport",
    ] {
        let error = wire
            .error("browser.manage", json!({"action": "connect", "url": bad}))
            .await;
        assert_eq!(error["code"], 4015, "{bad}: {error}");
    }
    assert_eq!(
        wire.error("browser.manage", json!({"action": "use"})).await["code"],
        4015
    );
    assert_eq!(
        wire.error("browser.manage", json!({"action": "connect", "url": 5}))
            .await["code"],
        4015
    );

    assert_eq!(
        wire.result(
            "client.activity",
            json!({
                "sessions": ["s1"],
                "idle_seconds": 1.5,
                "basis": "system",
                "can_alert": true,
            }),
        )
        .await,
        json!({})
    );
    assert_eq!(
        wire.error(
            "client.activity",
            json!({"sessions": [], "idle_seconds": -1, "basis": "system"}),
        )
        .await["code"],
        4001
    );
    assert_eq!(
        wire.error(
            "client.activity",
            json!({"sessions": [], "idle_seconds": 0, "basis": "other"}),
        )
        .await["code"],
        4001
    );

    let saved = wire
        .result(
            "model.save_key",
            json!({"slug": "zai", "api_key": "glm-test-key"}),
        )
        .await;
    assert_eq!(saved["provider"]["slug"], "zai");
    assert_eq!(saved["provider"]["authenticated"], true);
    assert_eq!(saved["provider"]["key_env"], "GLM_API_KEY");
    let env_text = std::fs::read_to_string(root.join(".env")).unwrap();
    assert!(env_text.contains("GLM_API_KEY=glm-test-key"), "{env_text}");
    let options = wire
        .result(
            "model.options",
            json!({"profile": "default", "include_unconfigured": false}),
        )
        .await;
    assert!(
        options["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|provider| provider["slug"] == "zai" && provider["authenticated"] == true),
        "{options}"
    );
    assert_eq!(
        wire.error("model.save_key", json!({"slug": "zai", "api_key": ""}),)
            .await["code"],
        4001
    );
    assert_eq!(
        wire.error(
            "model.save_key",
            json!({"slug": "not-a-provider", "api_key": "x"}),
        )
        .await["code"],
        4002
    );
    let disconnected = wire
        .result("model.disconnect", json!({"slug": "zai"}))
        .await;
    assert_eq!(disconnected["disconnected"], true);
    assert_eq!(disconnected["name"], "Z.AI / GLM");
    let env_text = std::fs::read_to_string(root.join(".env")).unwrap();
    assert!(!env_text.contains("GLM_API_KEY"), "{env_text}");
    assert_eq!(
        wire.error("model.disconnect", json!({"slug": "zai"})).await["code"],
        4005
    );
    assert_eq!(
        wire.error("model.disconnect", json!({})).await["code"],
        4001
    );
}
