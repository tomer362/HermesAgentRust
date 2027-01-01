#![forbid(unsafe_code)]

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_acp::content::{normalize_prompt_blocks, sniff_image_mime};
use hermes_acp::runner::{AcpRunner, AcpTurnRequest};
use hermes_acp::staging::{MAX_STAGED_IMAGES, RemoteImageFetcher, SsrfGuardedImageFetcher};
use hermes_acp::{AcpServer, AcpServerConfig, serve_stdio};
use hermes_contracts::{TokenUsage, TurnEvent};
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const ONE_PX_PNG: &[u8] = &[
    0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1f, 0x15, 0xc4,
    0x89, 0x00, 0x00, 0x00, 0x0a, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9c, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae,
    0x42, 0x60, 0x82,
];

struct Wire {
    reader: BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>,
    writer: tokio::io::WriteHalf<tokio::io::DuplexStream>,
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

    async fn request(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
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
        let mut seen = Vec::new();
        loop {
            let mut line = String::new();
            let read =
                tokio::time::timeout(Duration::from_secs(10), self.reader.read_line(&mut line))
                    .await
                    .expect("timed out waiting for frame")
                    .expect("read frame");
            assert!(read > 0, "server closed before response");
            let text = line.trim();
            if text.is_empty() {
                continue;
            }
            let frame: Value = serde_json::from_str(text).unwrap();
            if frame.get("id").and_then(Value::as_u64) == Some(id) {
                return (frame, seen);
            }
            seen.push(frame);
        }
    }

    async fn result(&mut self, method: &str, params: Value) -> Value {
        let (frame, _) = self.request(method, params).await;
        assert!(frame.get("error").is_none(), "{method} failed: {frame}");
        frame["result"].clone()
    }
}

struct RecordingRunner {
    seen: Arc<Mutex<Vec<AcpTurnRequest>>>,
}

#[async_trait]
impl AcpRunner for RecordingRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
        }
    }

    async fn run(
        &self,
        request: AcpTurnRequest,
        events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        self.seen.lock().unwrap().push(request);
        let _ = events
            .send(TurnEvent::Text {
                delta: "ok".to_owned(),
            })
            .await;
        Ok(TurnOutcome {
            response: "ok".to_owned(),
            usage: TokenUsage::default(),
            model: "fake-model".to_owned(),
            provider: "fake".to_owned(),
            transcript: None,
        })
    }
}

struct FakeFetcher {
    result: Result<Vec<u8>, String>,
    urls: Mutex<Vec<String>>,
}

#[async_trait]
impl RemoteImageFetcher for FakeFetcher {
    async fn fetch(
        &self,
        _profile_root: &Path,
        url: &str,
        _max_bytes: usize,
    ) -> Result<Vec<u8>, String> {
        self.urls.lock().unwrap().push(url.to_owned());
        self.result.clone()
    }
}

#[tokio::test]
async fn editor_images_stage_into_profile_cache_and_reach_runner_as_attachments() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();

    let seen = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(RecordingRunner {
        seen: Arc::clone(&seen),
    });
    let jpeg = vec![0xff, 0xd8, 0xff, 0x11, 0x22, 0x33];
    let fetcher = Arc::new(FakeFetcher {
        result: Ok(jpeg.clone()),
        urls: Mutex::new(Vec::new()),
    });
    let server = AcpServer::new(
        runner,
        AcpServerConfig::default()
            .with_profile_root(profile.clone())
            .with_remote_image_fetcher(fetcher.clone()),
    );
    let mut wire = Wire::connect(server).await;
    wire.result("initialize", json!({"protocolVersion": 1}))
        .await;
    let created = wire
        .result(
            "session/new",
            json!({"cwd": workspace.to_string_lossy(), "mcpServers": []}),
        )
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_owned();

    let (response, _) = wire
        .request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [
                    {"type": "text", "text": "describe"},
                    // Declared type must never select the staged extension/mime.
                    {"type": "image", "data": BASE64.encode(ONE_PX_PNG), "mimeType": "application/octet-stream"},
                    {"type": "image", "uri": "https://images.example/pic", "mimeType": "image/png"},
                ],
            }),
        )
        .await;
    assert!(response.get("error").is_none(), "{response}");
    assert_eq!(response["result"]["stopReason"], "end_turn");

    let requests = seen.lock().unwrap();
    let request = requests.last().expect("turn ran");
    assert!(request.text.contains("describe"));
    assert!(request.text.contains("[Attached image:"));
    assert!(
        request
            .text
            .contains("[Image attached: https://images.example/pic]")
    );
    assert_eq!(request.attachments.len(), 2);
    let inline = &request.attachments[0];
    assert_eq!(inline.mime_type, "image/png");
    assert_eq!(inline.bytes, ONE_PX_PNG.len());
    assert_eq!(
        inline.path.parent(),
        Some(profile.join("cache/images").as_path())
    );
    assert_eq!(
        inline.path.extension().and_then(|value| value.to_str()),
        Some("png")
    );
    assert_eq!(std::fs::read(&inline.path).unwrap(), ONE_PX_PNG);
    let remote = &request.attachments[1];
    assert_eq!(remote.mime_type, "image/jpeg");
    assert_eq!(
        remote.path.extension().and_then(|value| value.to_str()),
        Some("jpg")
    );
    assert_eq!(std::fs::read(&remote.path).unwrap(), jpeg);
    assert_eq!(sniff_image_mime(ONE_PX_PNG), Some("image/png"));
    assert_eq!(
        fetcher.urls.lock().unwrap().as_slice(),
        ["https://images.example/pic"]
    );
}

#[tokio::test]
async fn failed_remote_image_degrades_to_text_and_admission_limit_rejects_extra_images() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path().join("profile");
    let workspace = dir.path().join("workspace");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(profile.join("config.yaml"), "{}\n").unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let runner = Arc::new(RecordingRunner {
        seen: Arc::clone(&seen),
    });
    let fetcher = Arc::new(FakeFetcher {
        result: Err("Blocked unsafe file URL".to_owned()),
        urls: Mutex::new(Vec::new()),
    });
    let server = AcpServer::new(
        runner,
        AcpServerConfig::default()
            .with_profile_root(profile.clone())
            .with_remote_image_fetcher(fetcher.clone()),
    );
    let mut wire = Wire::connect(server).await;
    wire.result("initialize", json!({"protocolVersion": 1}))
        .await;
    let created = wire
        .result(
            "session/new",
            json!({"cwd": workspace.to_string_lossy(), "mcpServers": []}),
        )
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_owned();

    let (response, _) = wire
        .request(
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": [
                    {"type": "text", "text": "describe"},
                    {"type": "image", "uri": "http://127.0.0.1/pic.png", "mimeType": "image/png"},
                ],
            }),
        )
        .await;
    assert_eq!(response["result"]["stopReason"], "end_turn", "{response}");
    {
        let requests = seen.lock().unwrap();
        let request = requests.last().unwrap();
        assert!(request.attachments.is_empty());
        assert!(
            request
                .text
                .contains("[Image attached: http://127.0.0.1/pic.png]")
        );
    }

    // One more than the upstream admission cap is rejected as invalid params and never runs.
    let mut blocks = vec![json!({"type": "text", "text": "many"})];
    for _ in 0..=MAX_STAGED_IMAGES {
        blocks.push(json!({
            "type": "image",
            "data": BASE64.encode(ONE_PX_PNG),
            "mimeType": "image/png",
        }));
    }
    let (rejected, _) = wire
        .request(
            "session/prompt",
            json!({"sessionId": session_id, "prompt": blocks}),
        )
        .await;
    assert_eq!(rejected["error"]["code"], -32602, "{rejected}");
    assert_eq!(seen.lock().unwrap().len(), 1);
}

#[test]
fn content_normalization_records_remote_image_references_without_fetching() {
    let normalized = normalize_prompt_blocks(
        &json!([
            {"type": "text", "text": "describe"},
            {"type": "image", "uri": "https://example.test/a.png", "mimeType": "image/png"},
        ]),
        None,
    )
    .unwrap();
    assert_eq!(normalized.remote_images.len(), 1);
    assert_eq!(
        normalized.remote_images[0].uri,
        "https://example.test/a.png"
    );
    assert_eq!(
        normalized.remote_images[0].mime_type.as_deref(),
        Some("image/png")
    );
    assert_eq!(
        normalized.text,
        "describe\n[Image attached: https://example.test/a.png]"
    );
}

#[tokio::test]
async fn default_fetcher_refuses_loopback_remote_images_before_network_io() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("config.yaml"), "{}\n").unwrap();
    let error = SsrfGuardedImageFetcher
        .fetch(
            dir.path(),
            "http://127.0.0.1:9/pic.png",
            hermes_acp::staging::MAX_IMAGE_BYTES,
        )
        .await
        .expect_err("loopback URL must be blocked");
    assert!(
        error.to_lowercase().contains("blocked") || error.contains("private"),
        "{error}"
    );
}
