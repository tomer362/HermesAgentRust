//! Deterministic loopback/tempdir tests for dashboard runtime depth slice 2:
//! local-models admin, gateway/backend migration, Hermes update, Webapp window/socket handoffs,
//! host-terminal + display RFB WebSockets, and streaming TTS/STT WebSockets. All external work
//! goes through injectable fakes; no network or sleeps.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use futures_util::{SinkExt, StreamExt};
use hermes_rpc::{DisplayBackend, RpcServer};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::backend_migration_admin::{BackendApplyRequest, MigrationHost, MigrationLaunchOutcome};
use super::local_models_admin::{
    DownloadError, DownloadFile, HardwareFacts, LocalModelsRuntime, RuntimeSnapshot, ServerError,
};
use super::tests::{
    ScriptedRunner, TOKEN, dashboard, no_redirect_client, spawn_gateway, test_root, test_state,
    ws_url,
};
use super::update_admin::{UpdateAdmission, UpdateCheck, UpdateRuntime};
use super::webapp_admin::{
    DisplaySession, DisplayTransport, HostTerminalCommand, HostTerminalSession,
    HostTerminalTransport,
};

fn admin_client() -> reqwest::Client {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
    );
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()
        .unwrap()
}

async fn wait_until<F: FnMut() -> bool>(mut check: F) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if check() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "condition was not reached in time"
        );
        tokio::task::yield_now().await;
    }
}

async fn ws_recv_message<S>(ws: &mut WebSocketStream<S>) -> Message
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for ws message")
        .expect("ws closed")
        .expect("ws message error")
}

async fn ws_recv_json<S>(ws: &mut WebSocketStream<S>) -> Value
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match ws_recv_message(ws).await {
        Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
        Message::Binary(bytes) => serde_json::from_slice(&bytes).unwrap(),
        Message::Close(frame) => panic!("ws closed before JSON frame: {frame:?}"),
        _ => panic!("unexpected ws frame"),
    }
}

async fn ws_recv_close_code<S>(ws: &mut WebSocketStream<S>) -> u16
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        match ws_recv_message(ws).await {
            Message::Close(frame) => return frame.map(|frame| frame.code.into()).unwrap_or(1005),
            Message::Text(_) | Message::Binary(_) | Message::Ping(_) | Message::Pong(_) => {}
            Message::Frame(_) => {}
        }
    }
}

async fn ws_rpc<S>(ws: &mut WebSocketStream<S>, id: u64, method: &str, params: Value) -> Value
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    ws.send(Message::Text(
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
            .to_string()
            .into(),
    ))
    .await
    .unwrap();
    loop {
        let frame = ws_recv_json(ws).await;
        if frame.get("id").and_then(Value::as_u64) == Some(id) {
            return frame;
        }
    }
}

fn cookie_from(response: &reqwest::Response, name: &str) -> String {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find_map(|cookie| {
            let pair = cookie.split(';').next()?.trim();
            let (key, _) = pair.split_once('=')?;
            (key == name).then(|| pair.to_owned())
        })
        .expect("expected session cookie")
}

fn create_sibling_profile(state_root: &Path, name: &str, config: &str) -> PathBuf {
    let dir = state_root.join("profiles").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.yaml"), config).unwrap();
    dir
}

fn state_root(root: &Path) -> PathBuf {
    super::scope::state_root(root)
}

// ---------------------------------------------------------------------------
// Local models
// ---------------------------------------------------------------------------

struct FakeLocalModelsRuntime {
    calls: Mutex<Vec<String>>,
    snapshot: Mutex<RuntimeSnapshot>,
    hardware: HardwareFacts,
    gate: Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    fail_download: AtomicBool,
    fail_install: AtomicBool,
    fail_search: AtomicBool,
    fail_repo: AtomicBool,
}

impl FakeLocalModelsRuntime {
    fn new() -> Self {
        let mut snapshot = RuntimeSnapshot {
            tag: "b11671".to_owned(),
            configured_tag: "b11671".to_owned(),
            runtime_installed: true,
            runtime_backend: Some("metal".to_owned()),
            server_running: true,
            server_base_url: Some("http://127.0.0.1:8080".to_owned()),
            ..RuntimeSnapshot::default()
        };
        snapshot
            .loaded_models
            .insert("loaded".to_owned(), json!({"model_id": "qwen3.8-27b"}));
        snapshot
            .placement
            .insert("qwen3.8-27b".to_owned(), json!({"gpu": true}));
        Self {
            calls: Mutex::default(),
            snapshot: Mutex::new(snapshot),
            hardware: HardwareFacts {
                uma: true,
                vram_total_bytes: 1 << 40,
                vram_usable_bytes: 1 << 40,
                ram_total_bytes: 1 << 40,
                ram_available_bytes: 1 << 40,
                vram_label: "1024.0 GB".to_owned(),
                gpu_name: Some("Fake GPU".to_owned()),
                gpu_util_percent: Some(7),
                vram_used_bytes: Some(1024),
            },
            gate: Mutex::default(),
            fail_download: AtomicBool::new(false),
            fail_install: AtomicBool::new(false),
            fail_search: AtomicBool::new(false),
            fail_repo: AtomicBool::new(false),
        }
    }

    fn record(&self, label: &str) {
        self.calls.lock().unwrap().push(label.to_owned());
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }

    fn set_gate(&self, started: std::sync::mpsc::Sender<()>, go: std::sync::mpsc::Receiver<()>) {
        *self.gate.lock().unwrap() = Some((started, go));
    }
}

impl LocalModelsRuntime for FakeLocalModelsRuntime {
    fn snapshot(&self, _profile_root: &Path, _config: &Value) -> RuntimeSnapshot {
        self.snapshot.lock().unwrap().clone()
    }

    fn hardware(&self, _profile_root: &Path) -> HardwareFacts {
        self.hardware.clone()
    }

    fn install_runtime(
        &self,
        _profile_root: &Path,
        backend: &str,
        progress: &mut dyn FnMut(&str, u64, Option<u64>),
    ) -> Result<String, String> {
        self.record(&format!("install:{backend}"));
        if self.fail_install.load(Ordering::SeqCst) {
            return Err("install failed".to_owned());
        }
        progress("download", 50, Some(100));
        progress("verify", 100, Some(100));
        Ok("b11671".to_owned())
    }

    fn download(
        &self,
        _profile_root: &Path,
        files: &[DownloadFile],
        progress: &mut dyn FnMut(u64, Option<u64>),
        pause: &std::sync::atomic::AtomicBool,
    ) -> Result<(), DownloadError> {
        self.record("download");
        if let Some((started, go)) = self.gate.lock().unwrap().take() {
            let _ = started.send(());
            let _ = go.recv_timeout(Duration::from_secs(5));
            if pause.load(Ordering::SeqCst) {
                return Err(DownloadError::Paused);
            }
        }
        if self.fail_download.load(Ordering::SeqCst) {
            return Err(DownloadError::Failed("download failed".to_owned()));
        }
        let total: u64 = files.iter().map(|file| file.size_bytes).sum();
        let total_opt = (total > 0).then_some(total);
        let mut done = 0u64;
        for file in files {
            if let Some(parent) = file.destination.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&file.destination, b"fake-gguf").unwrap();
            done = done.saturating_add(file.size_bytes.max(1));
            progress(done, total_opt);
        }
        Ok(())
    }

    fn unload_model(&self, _profile_root: &Path, model_id: &str) -> Result<(), ServerError> {
        self.record(&format!("eject:{model_id}"));
        Ok(())
    }

    fn start_server(&self, _profile_root: &Path) -> Result<(), ServerError> {
        self.record("start_server");
        Ok(())
    }

    fn stop_server(&self, _profile_root: &Path) -> Result<(), ServerError> {
        self.record("stop_server");
        Ok(())
    }

    fn assign_default(&self, profile_root: &Path, model_id: &str) -> Result<(), String> {
        self.record(&format!("assign:{model_id}"));
        let raw = hermes_config::profile_config::read_config(profile_root).unwrap_or_default();
        let trimmed = raw.trim_start_matches('\u{feff}').to_owned();
        let base = if trimmed.trim().is_empty() {
            "{}".to_owned()
        } else {
            trimmed
        };
        let mut updated =
            hermes_config::document::set_text(&base, "model.provider", &json!("llamacpp"), false)
                .map_err(|error| format!("{error:#}"))?;
        updated =
            hermes_config::document::set_text(&updated, "model.default", &json!(model_id), false)
                .map_err(|error| format!("{error:#}"))?;
        hermes_tools::profile_store::write_config(profile_root, &updated)
            .map_err(|error| format!("{error:#}"))
    }

    fn refresh(&self, _profile_root: &Path) {
        self.record("refresh");
    }

    fn search_models(
        &self,
        _profile_root: &Path,
        query: &str,
        limit: usize,
    ) -> Result<Vec<Value>, String> {
        self.record(&format!("search:{query}:{limit}"));
        if self.fail_search.load(Ordering::SeqCst) {
            return Err("search down".to_owned());
        }
        Ok(vec![json!({"id": "owner/qwen", "query": query})])
    }

    fn repo_files(
        &self,
        _profile_root: &Path,
        repo: &str,
        _budget: &HardwareFacts,
    ) -> Result<Vec<Value>, String> {
        self.record(&format!("repo:{repo}"));
        if self.fail_repo.load(Ordering::SeqCst) {
            return Err("repo down".to_owned());
        }
        Ok(vec![json!({"quant": "Q4", "paths": ["a.gguf"]})])
    }
}

async fn wait_job(client: &reqwest::Client, base: &str, job_id: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let job: Value = client
            .get(format!("{base}/api/local-models/jobs/{job_id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if matches!(job["status"].as_str(), Some("done" | "error" | "paused")) {
            return job;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "job did not settle: {job}"
        );
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn local_models_routes_manage_catalog_jobs_config_and_files() {
    let (_dir, root) = test_root();
    let state_root = state_root(&root);
    let models = state_root.join("models");
    std::fs::create_dir_all(&models).unwrap();
    std::fs::write(models.join("stage-00001-of-00002.gguf"), b"abc").unwrap();
    std::fs::write(models.join("stage-00002-of-00002.gguf"), b"defgh").unwrap();
    std::fs::write(models.join("partial-00001-of-00002.gguf"), b"x").unwrap();
    std::fs::write(
        root.join("config.yaml"),
        "local_runtime:\n  enabled: true\n  backend: auto\n",
    )
    .unwrap();
    let dash = dashboard(None);
    let runtime = Arc::new(FakeLocalModelsRuntime::new());
    dash.local_models.set_runtime(runtime.clone());
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    assert_eq!(
        anonymous
            .get(format!("{base}/api/local-models/status"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let status: Value = client
        .get(format!("{base}/api/local-models/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["enabled"], json!(true));
    assert_eq!(status["tag"], json!("b11671"));
    assert_eq!(status["runtime_installed"], json!(true));
    assert_eq!(status["runtime_backend"], json!("metal"));
    assert_eq!(status["server_running"], json!(true));
    assert_eq!(
        status["loaded_models"]["loaded"]["model_id"],
        json!("qwen3.8-27b")
    );
    assert_eq!(status["models"].as_array().unwrap().len(), 1);
    assert_eq!(status["models"][0]["id"], json!("stage"));
    assert_eq!(status["models"][0]["size_bytes"], json!(8));
    assert_eq!(status["models_dir"], json!(models.display().to_string()));

    let hardware: Value = client
        .get(format!("{base}/api/local-models/hardware"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hardware["uma"], json!(true));
    assert_eq!(hardware["gpu_name"], json!("Fake GPU"));
    assert_eq!(hardware["vram_usable_bytes"], json!(1u64 << 40));

    let catalog: Value = client
        .get(format!("{base}/api/local-models/catalog"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = catalog["models"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert!(
        rows.iter()
            .any(|row| row["recommended"] == json!(true) && row["fits"] == json!(true))
    );
    let qwen = rows
        .iter()
        .find(|row| row["id"] == json!("qwen3.8-27b"))
        .unwrap();
    assert_eq!(qwen["fits"], json!(true));
    assert_eq!(qwen["model_id"], json!("Qwen3.8-27B-UD-Q4_K_M"));
    assert_eq!(qwen["vision"], json!(true));
    assert_eq!(qwen["mtp"], json!(true));

    // Runtime install job.
    let installed: Value = client
        .post(format!("{base}/api/local-models/runtime/install"))
        .json(&json!({"backend": "cuda"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let install_job = installed["job_id"].as_str().unwrap().to_owned();
    assert_eq!(installed["backend"], json!("cuda"));
    let job = wait_job(&client, &base, &install_job).await;
    assert_eq!(job["status"], json!("done"));
    assert_eq!(job["phase"], json!("done"));
    assert_eq!(job["done_bytes"], json!(100));
    assert_eq!(job["total_bytes"], json!(100));
    assert_eq!(job["detail"], json!("llama.cpp b11671 ready (cuda)"));
    assert_eq!(
        client
            .post(format!("{base}/api/local-models/runtime/install"))
            .json(&json!({"backend": "bogus"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(format!(
                "{base}/api/local-models/runtime/install?profile=missing"
            ))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Download job with deterministic pause -> resume.
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    runtime.set_gate(started_tx, go_rx);
    let download: Value = client
        .post(format!("{base}/api/local-models/download"))
        .json(&json!({"model_id": "qwen3.8-27b"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let download_job = download["job_id"].as_str().unwrap().to_owned();
    assert_eq!(download["model_id"], json!("Qwen3.8-27B-UD-Q4_K_M"));
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(5)).unwrap())
        .await
        .unwrap();
    let paused: Value = client
        .post(format!("{base}/api/local-models/download/pause"))
        .json(&json!({"job_id": download_job}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(paused, json!({"ok": true, "paused": true}));
    go_tx.send(()).unwrap();
    let paused_job = wait_job(&client, &base, &download_job).await;
    assert_eq!(paused_job["status"], json!("paused"));
    assert_eq!(paused_job["can_resume"], json!(true));
    let resumed: Value = client
        .post(format!("{base}/api/local-models/download/resume"))
        .json(&json!({"job_id": download_job}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(resumed, json!({"ok": true, "resumed": true}));
    let done_job = wait_job(&client, &base, &download_job).await;
    assert_eq!(done_job["status"], json!("done"));
    assert_eq!(done_job["phase"], json!("done"));
    assert!(models.join("Qwen3.8-27B-UD-Q4_K_M.gguf").is_file());
    assert!(models.join("assets/mmproj-Qwen3.8-27B-BF16.gguf").is_file());
    assert!(
        models
            .join("assets/Qwen3.8-27B-DFlash2-Q4_K_M.gguf")
            .is_file()
    );

    let again: Value = client
        .post(format!("{base}/api/local-models/download"))
        .json(&json!({"model_id": "qwen3.8-27b"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["job_id"], Value::Null);
    assert_eq!(again["already_downloaded"], json!(true));
    assert_eq!(
        client
            .post(format!("{base}/api/local-models/download"))
            .json(&json!({"model_id": "../escape"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    assert_eq!(
        client
            .post(format!("{base}/api/local-models/download"))
            .json(&json!({"model_id": "unknown"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Delete removes the variant plus assets and split parts.
    let deleted = client
        .delete(format!(
            "{base}/api/local-models/models/Qwen3.8-27B-UD-Q4_K_M"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    assert!(!models.join("Qwen3.8-27B-UD-Q4_K_M.gguf").exists());
    assert!(!models.join("assets/mmproj-Qwen3.8-27B-BF16.gguf").exists());
    assert_eq!(
        client
            .delete(format!(
                "{base}/api/local-models/models/Qwen3.8-27B-UD-Q4_K_M"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .delete(format!("{base}/api/local-models/models/stage"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert!(!models.join("stage-00001-of-00002.gguf").exists());
    assert!(!models.join("stage-00002-of-00002.gguf").exists());
    assert!(models.join("partial-00001-of-00002.gguf").exists());

    // Quickstart holds the one-at-a-time lock and writes the default model config.
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    runtime.set_gate(started_tx, go_rx);
    let quick: Value = client
        .post(format!("{base}/api/local-models/quickstart"))
        .json(&json!({"model_id": "qwen3.8-27b"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let quick_job = quick["job_id"].as_str().unwrap().to_owned();
    assert_eq!(quick["needs_runtime"], json!(false));
    assert_eq!(quick["needs_download"], json!(true));
    assert!(quick["download_bytes"].as_u64().unwrap() > 0);
    tokio::task::spawn_blocking(move || started_rx.recv_timeout(Duration::from_secs(5)).unwrap())
        .await
        .unwrap();
    let busy = client
        .post(format!("{base}/api/local-models/quickstart"))
        .json(&json!({"model_id": "qwen3.8-27b"}))
        .send()
        .await
        .unwrap();
    assert_eq!(busy.status(), StatusCode::CONFLICT);
    go_tx.send(()).unwrap();
    let quick_done = wait_job(&client, &base, &quick_job).await;
    assert_eq!(quick_done["status"], json!("done"));
    let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config.contains("provider: llamacpp"), "{config}");
    assert!(
        config.contains("default: Qwen3.8-27B-UD-Q4_K_M"),
        "{config}"
    );

    // Activate job on a staged split model.
    let browse: Value = client
        .post(format!("{base}/api/local-models/download-browsed"))
        .json(&json!({
            "repo": "owner/repo",
            "paths": ["folder/MyModel-00001-of-00002.gguf", "folder/MyModel-00002-of-00002.gguf"],
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let browse_job = browse["job_id"].as_str().unwrap().to_owned();
    assert_eq!(browse["model_id"], json!("MyModel"));
    let browse_done = wait_job(&client, &base, &browse_job).await;
    assert_eq!(browse_done["status"], json!("done"));
    let activate: Value = client
        .post(format!("{base}/api/local-models/activate"))
        .json(&json!({"model_id": "MyModel"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let activate_job = activate["job_id"].as_str().unwrap().to_owned();
    assert_eq!(
        wait_job(&client, &base, &activate_job).await["status"],
        json!("done")
    );
    let config = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(config.contains("default: MyModel"), "{config}");
    assert_eq!(
        client
            .post(format!("{base}/api/local-models/activate"))
            .json(&json!({"model_id": "NotStaged"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Server action, eject and validation.
    let stop: Value = client
        .post(format!("{base}/api/local-models/server"))
        .json(&json!({"action": "stop"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stop, json!({"ok": true, "action": "stop"}));
    let start: Value = client
        .post(format!("{base}/api/local-models/server"))
        .json(&json!({"action": "start"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(start, json!({"ok": true, "action": "start"}));
    assert_eq!(
        client
            .post(format!("{base}/api/local-models/server"))
            .json(&json!({"action": "restart"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let ejected: Value = client
        .post(format!("{base}/api/local-models/eject"))
        .json(&json!({"model_id": "loaded"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ejected, json!({"ok": true}));
    assert!(runtime.calls().iter().any(|call| call == "stop_server"));
    assert!(runtime.calls().iter().any(|call| call == "start_server"));
    assert!(runtime.calls().iter().any(|call| call == "eject:loaded"));

    // HF search and browsed download validation.
    let hits: Value = client
        .get(format!("{base}/api/local-models/search?q=qwen&limit=5"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(hits["hits"][0]["query"], json!("qwen"));
    let empty: Value = client
        .get(format!("{base}/api/local-models/search?q="))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty["hits"], json!([]));
    assert_eq!(
        client
            .get(format!("{base}/api/local-models/search"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let files: Value = client
        .get(format!(
            "{base}/api/local-models/search/files?repo=owner/repo"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(files["files"][0]["quant"], json!("Q4"));
    runtime.fail_repo.store(true, Ordering::SeqCst);
    let repo_fail = client
        .get(format!(
            "{base}/api/local-models/search/files?repo=owner/repo"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(repo_fail.status(), StatusCode::BAD_GATEWAY);
    assert!(
        repo_fail.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("repo down")
    );
    runtime.fail_repo.store(false, Ordering::SeqCst);
    assert_eq!(
        client
            .post(format!("{base}/api/local-models/download-browsed"))
            .json(&json!({"repo": "owner/repo", "paths": ["../evil.gguf"]}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let already_browsed: Value = client
        .post(format!("{base}/api/local-models/download-browsed"))
        .json(&json!({
            "repo": "owner/repo",
            "paths": ["folder/MyModel-00001-of-00002.gguf", "folder/MyModel-00002-of-00002.gguf"],
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(already_browsed["already_downloaded"], json!(true));

    // Sideload hard-links/copies a local GGUF into the managed models dir.
    let source = state_root.join("external-model.gguf");
    std::fs::write(&source, b"external").unwrap();
    let sideload: Value = client
        .post(format!("{base}/api/local-models/sideload"))
        .json(&json!({"path": source.display().to_string()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sideload["ok"], json!(true));
    assert_eq!(sideload["model_id"], json!("external-model"));
    assert!(models.join("external-model.gguf").is_file());
    let again: Value = client
        .post(format!("{base}/api/local-models/sideload"))
        .json(&json!({"path": source.display().to_string()}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["already_present"], json!(true));
    let not_gguf = state_root.join("note.txt");
    std::fs::write(&not_gguf, b"x").unwrap();
    assert_eq!(
        client
            .post(format!("{base}/api/local-models/sideload"))
            .json(&json!({"path": not_gguf.display().to_string()}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );

    let jobs: Value = client
        .get(format!("{base}/api/local-models/jobs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!jobs["jobs"].as_array().unwrap().is_empty());
    assert_eq!(
        client
            .get(format!("{base}/api/local-models/jobs/missing"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!("{base}/api/local-models/download/pause"))
            .json(&json!({"job_id": "missing"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!("{base}/api/local-models/download/resume"))
            .json(&json!({"job_id": "missing"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

// ---------------------------------------------------------------------------
// Gateway / backend migration
// ---------------------------------------------------------------------------

struct FakeMigrationHost {
    calls: Mutex<Vec<String>>,
    plan: Mutex<Value>,
    multiplex_plan: Mutex<Value>,
    report: Mutex<Vec<Value>>,
    busy: AtomicBool,
    same_process: AtomicBool,
    outcome: Mutex<MigrationLaunchOutcome>,
}

impl FakeMigrationHost {
    fn new() -> Self {
        Self {
            calls: Mutex::default(),
            plan: Mutex::new(json!({})),
            multiplex_plan: Mutex::new(json!({})),
            report: Mutex::new(Vec::new()),
            busy: AtomicBool::new(false),
            same_process: AtomicBool::new(false),
            outcome: Mutex::new(MigrationLaunchOutcome::Started { pid: Some(4321) }),
        }
    }

    fn set_plan(&self, plan: Value) {
        *self.plan.lock().unwrap() = plan;
    }

    fn set_multiplex_plan(&self, plan: Value) {
        *self.multiplex_plan.lock().unwrap() = plan;
    }

    fn set_outcome(&self, outcome: MigrationLaunchOutcome) {
        *self.outcome.lock().unwrap() = outcome;
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl MigrationHost for FakeMigrationHost {
    fn backend_plan(
        &self,
        _profile_root: &Path,
        _profile: Option<&str>,
        _request: &BackendApplyRequest,
    ) -> Value {
        self.calls.lock().unwrap().push("plan".to_owned());
        self.plan.lock().unwrap().clone()
    }

    fn backend_report(&self, _profile_root: &Path) -> Vec<Value> {
        self.report.lock().unwrap().clone()
    }

    fn backend_same_process(
        &self,
        _profile_root: &Path,
        _pid: Option<i64>,
        _start_time: Option<f64>,
    ) -> bool {
        self.same_process.load(Ordering::SeqCst)
    }

    fn launcher_busy(&self, _profile_root: &Path) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn launch_backend(
        &self,
        _profile_root: &Path,
        profile: Option<&str>,
        mode: &str,
        request: &BackendApplyRequest,
    ) -> MigrationLaunchOutcome {
        self.calls.lock().unwrap().push(format!(
            "launch:{mode}:{}:{}:{}:{}",
            profile.unwrap_or(""),
            request.address.as_deref().unwrap_or(""),
            request.expect.as_deref().unwrap_or(""),
            request.keep_webapp_address
        ));
        self.calls
            .lock()
            .unwrap()
            .push(format!("force:{}", request.force_interrupt));
        self.outcome.lock().unwrap().clone()
    }

    fn multiplex_plan(&self, _profile_root: &Path) -> Value {
        self.multiplex_plan.lock().unwrap().clone()
    }

    fn launch_multiplex(
        &self,
        _profile_root: &Path,
        profile: Option<&str>,
    ) -> MigrationLaunchOutcome {
        self.calls
            .lock()
            .unwrap()
            .push(format!("multiplex:{}", profile.unwrap_or("")));
        self.outcome.lock().unwrap().clone()
    }

    fn now(&self) -> f64 {
        111.0
    }
}

fn plan_with_old_backend() -> Value {
    json!({
        "home": "",
        "old_backend": {
            "supervisor": "manual",
            "unit": null,
            "scope": null,
            "pid": 4321,
            "start_time": 1.0,
        },
        "old_address": "http://user:pass@127.0.0.1:8000",
        "new_address": "http://127.0.0.1:8642",
        "keep_webapp_address": false,
        "copy_env_keys": ["OPENAI_API_KEY"],
        "generate_secret": false,
        "public_url": "https://user:pass@example.test",
        "auth_before": null,
        "gateway": {"mode": "multiplex"},
        "linger": null,
        "webapp_bundle_missing": false,
        "running_turns": 0,
        "blockers": [],
        "forceable_blockers": [],
        "takes_over": [],
        "unsupported": [],
        "notices": ["uses secret super-secret-token-12345"],
    })
}

#[tokio::test]
async fn backend_migration_and_multiplex_routes_fail_closed() {
    let (_dir, root) = test_root();
    let state_root = state_root(&root);
    let worker = create_sibling_profile(&state_root, "worker", "{}\n");
    std::fs::write(
        worker.join(".env"),
        "HERMES_DASHBOARD_SESSION_TOKEN=super-secret-token-12345\n",
    )
    .unwrap();
    std::fs::write(
        root.join(".env"),
        "HERMES_DASHBOARD_SESSION_TOKEN=root-secret-token-99999\n",
    )
    .unwrap();
    let dash = dashboard(None);
    let host = Arc::new(FakeMigrationHost::new());
    dash.set_migration_host(host.clone());
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    assert_eq!(
        anonymous
            .get(format!("{base}/api/gateway/migrate/backends/plan"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // Plan view scrubs secrets + userinfo and returns token/commands.
    host.set_plan(plan_with_old_backend());
    let plan_resp = client
        .get(format!(
            "{base}/api/gateway/migrate/backends/plan?profile=worker"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(plan_resp.status(), StatusCode::OK);
    let text = plan_resp.text().await.unwrap();
    assert!(!text.contains("super-secret-token-12345"), "{text}");
    assert!(!text.contains("user:pass"), "{text}");
    assert!(text.contains("***@"), "{text}");
    assert!(text.contains("expect_token"));
    let plan_body: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(plan_body["applied"], json!(false));
    assert_eq!(plan_body["dry_run"], json!(true));
    assert_eq!(plan_body["profile"], json!("worker"));
    assert_eq!(plan_body["plan"]["found"], json!(true));
    assert_eq!(plan_body["plan"]["nothing_to_do"], json!(false));
    assert_eq!(plan_body["plan"]["old_backend"]["pid"], json!(4321));
    assert_eq!(
        plan_body["commands"]["status"],
        json!("hermes -p worker gateway migrate --backends --status")
    );
    let expected_token = plan_body["plan"]["expect_token"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_eq!(
        client
            .get(format!(
                "{base}/api/gateway/migrate/backends/plan?profile=missing"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let missing_profile = client
        .get(format!(
            "{base}/api/gateway/migrate/backends/plan?profile=missing"
        ))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(missing_profile["error"], json!("unknown_profile"));
    assert_eq!(
        client
            .get(format!(
                "{base}/api/gateway/migrate/backends/plan?address=not-an-address"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    // Apply validation and plan drift.
    assert_eq!(
        client
            .post(format!(
                "{base}/api/gateway/migrate/backends/apply?profile=worker"
            ))
            .json(&json!({"unknown": true}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(format!(
                "{base}/api/gateway/migrate/backends/apply?profile=worker"
            ))
            .json(&json!({"address": "bad"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let drift = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/apply?profile=worker"
        ))
        .json(&json!({"expect": "wrong-token"}))
        .send()
        .await
        .unwrap();
    assert_eq!(drift.status(), StatusCode::CONFLICT);
    let drift: Value = drift.json().await.unwrap();
    assert_eq!(drift["error"], json!("plan_changed"));
    assert_eq!(drift["plan"]["expect_token"], json!(expected_token));

    // Apply with matching token launches detached, passing normalized options.
    host.set_outcome(MigrationLaunchOutcome::Started { pid: Some(4321) });
    let applied = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/apply?profile=worker"
        ))
        .json(&json!({
            "address": "127.0.0.1:9666",
            "keep_webapp_address": true,
            "force_interrupt": true,
            "expect": expected_token,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(applied.status(), StatusCode::OK);
    let applied: Value = applied.json().await.unwrap();
    assert_eq!(applied["ok"], json!(true));
    assert_eq!(applied["name"], json!("gateway-migrate-backends"));
    assert_eq!(applied["pid"], json!(4321));
    assert_eq!(applied["confirmed"], json!(true));
    assert_eq!(applied["outcome"], json!("started"));
    assert_eq!(applied["profile"], json!("worker"));
    assert_eq!(applied["old_address"], json!("http://***@127.0.0.1:8000"));
    assert!(host.calls().iter().any(|call| {
        call == "launch:apply:worker:127.0.0.1:9666:expected_token:true"
            || call.starts_with("launch:apply:worker:127.0.0.1:9666:")
    }));
    assert!(host.calls().iter().any(|call| call == "force:true"));

    // Launcher busy / unconfirmed / refusal outcomes.
    host.busy.store(true, Ordering::SeqCst);
    assert_eq!(
        client
            .post(format!(
                "{base}/api/gateway/migrate/backends/apply?profile=worker"
            ))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    host.busy.store(false, Ordering::SeqCst);
    host.set_outcome(MigrationLaunchOutcome::Unconfirmed {
        pid: Some(9),
        exit_code: Some(0),
    });
    let unconfirmed = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/apply?profile=worker"
        ))
        .json(&json!({"expect": expected_token}))
        .send()
        .await
        .unwrap();
    assert_eq!(unconfirmed.status(), StatusCode::ACCEPTED);
    assert_eq!(
        unconfirmed.json::<Value>().await.unwrap()["confirmed"],
        json!(false)
    );
    host.set_outcome(MigrationLaunchOutcome::Busy { pid: Some(9) });
    assert_eq!(
        client
            .post(format!(
                "{base}/api/gateway/migrate/backends/apply?profile=worker"
            ))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
    host.set_outcome(MigrationLaunchOutcome::Refused {
        pid: None,
        message: "custom refusal".to_owned(),
        exit_code: Some(2),
    });
    let refused: Value = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/apply?profile=worker"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(refused["error"], json!("not_started"));
    assert_eq!(refused["message"], json!("custom refusal"));
    host.set_outcome(MigrationLaunchOutcome::SpawnFailed {
        message: "boom".to_owned(),
    });
    let spawn_failed = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/apply?profile=worker"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(spawn_failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        spawn_failed.json::<Value>().await.unwrap()["error"],
        json!("spawn_failed")
    );

    // nothing_to_do / blockers / unsupported / malformed and unfinished manifests.
    host.set_outcome(MigrationLaunchOutcome::Started { pid: Some(1) });
    let mut nothing = plan_with_old_backend();
    nothing["old_backend"] = Value::Null;
    nothing["notices"] = json!([]);
    host.set_plan(nothing);
    let nothing_resp = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/apply?profile=worker"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(nothing_resp.status(), StatusCode::CONFLICT);
    assert_eq!(
        nothing_resp.json::<Value>().await.unwrap()["error"],
        json!("nothing_to_do")
    );
    let mut blocked = plan_with_old_backend();
    blocked["blockers"] = json!(["busy profile"]);
    host.set_plan(blocked);
    let blocked_resp = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/apply?profile=worker"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_resp.status(), StatusCode::CONFLICT);
    assert_eq!(
        blocked_resp.json::<Value>().await.unwrap()["error"],
        json!("blocked")
    );
    let mut unsupported = plan_with_old_backend();
    unsupported["unsupported"] = json!([{
        "supervisor": "s6",
        "unit": null,
        "pid": 99,
        "instructions": "run hermes manually",
        "steps": ["stop hermes", "start hermes"],
    }]);
    host.set_plan(unsupported);
    let unsupported_resp = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/apply?profile=worker"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(unsupported_resp.status(), StatusCode::CONFLICT);
    let unsupported_body: Value = unsupported_resp.json().await.unwrap();
    assert_eq!(unsupported_body["error"], json!("unsupported"));
    assert!(
        unsupported_body["unsupported"][0]["instructions"]
            .as_str()
            .unwrap()
            .contains("hermes -p worker")
    );

    host.set_plan(plan_with_old_backend());
    let manifest = json!({
        "state": "running",
        "step": "write_config",
        "steps": [{"name": "write_config", "state": "running"}],
        "old_backend": null,
        "gateway": {},
        "backups": {},
        "dial": {},
        "pid": 999,
        "pid_start_time": 1.0,
        "started_at": 5.0,
        "message": "moving",
    });
    std::fs::write(
        worker.join("backend_migration.json"),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();
    let unfinished = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/apply?profile=worker"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(unfinished.status(), StatusCode::CONFLICT);
    let unfinished: Value = unfinished.json().await.unwrap();
    assert_eq!(unfinished["error"], json!("unfinished_run"));
    host.same_process.store(true, Ordering::SeqCst);
    let running = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/apply?profile=worker"
        ))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        running.json::<Value>().await.unwrap()["error"],
        json!("already_running")
    );
    host.same_process.store(false, Ordering::SeqCst);
    let malformed = client
        .get(format!(
            "{base}/api/gateway/migrate/backends/plan?profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(malformed["run"]["state"], json!("running"));
    assert_eq!(malformed["run"]["alive"], json!(false));

    // Restore requires a done manifest and launches restore.
    std::fs::remove_file(worker.join("backend_migration.json")).unwrap();
    let restore_none = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/restore?profile=worker"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(restore_none.status(), StatusCode::CONFLICT);
    assert_eq!(
        restore_none.json::<Value>().await.unwrap()["error"],
        json!("nothing_to_restore")
    );
    let done_manifest = json!({
        "state": "done",
        "step": "verify",
        "steps": [{"name": "preflight", "state": "done"}],
        "old_backend": null,
        "gateway": {},
        "backups": {},
        "dial": {},
        "old_address": "http://127.0.0.1:8000",
        "new_address": "http://127.0.0.1:8642",
        "message": "moved",
        "started_at": 1.0,
        "finished_at": 2.0,
        "pid": 3,
        "pid_start_time": 1.0,
    });
    std::fs::write(
        worker.join("backend_migration.json"),
        serde_json::to_string(&done_manifest).unwrap(),
    )
    .unwrap();
    let restored = client
        .post(format!(
            "{base}/api/gateway/migrate/backends/restore?profile=worker"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(restored.status(), StatusCode::OK);
    assert!(
        host.calls()
            .iter()
            .any(|call| call.starts_with("launch:restore:worker:"))
    );

    // Status includes bounded redacted logs and profile-qualified steps.
    std::fs::create_dir_all(worker.join("logs")).unwrap();
    std::fs::write(
        worker.join("logs/backend-migration.log"),
        format!(
            "Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123\n{}\n",
            "x".repeat(600)
        ),
    )
    .unwrap();
    let status: Value = client
        .get(format!(
            "{base}/api/gateway/migrate/backends/status?profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["state"], json!("done"));
    assert_eq!(status["served_by"], json!("gateway"));
    assert_eq!(status["now"], json!(111.0));
    assert_eq!(status["profile"], json!("worker"));
    assert_eq!(status["launcher"], Value::Null);
    assert_eq!(
        status["commands"]["webapp"],
        json!("hermes -p worker webapp")
    );
    let log_tail = status["log_tail"].as_array().unwrap();
    assert_eq!(log_tail.len(), 2);
    assert!(
        !log_tail[0]
            .as_str()
            .unwrap()
            .contains("abcdefghijklmnopqrstuvwxyz0123")
    );
    assert!(log_tail[1].as_str().unwrap().chars().count() <= 512);

    // Refusal marker surfaces failed preflight with qualified manual steps.
    std::fs::create_dir_all(worker.join("backend_migration")).unwrap();
    std::fs::write(
        worker.join("backend_migration/detached-refused.json"),
        serde_json::to_string(&json!({
            "at": 300.0,
            "mode": "apply",
            "exit_code": 3,
            "reason": "old backend still answering",
            "old_address": "",
            "new_address": "",
            "manual_steps": ["hermes gateway migrate --backends --status"],
        }))
        .unwrap(),
    )
    .unwrap();
    let refused_status: Value = client
        .get(format!(
            "{base}/api/gateway/migrate/backends/status?profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(refused_status["state"], json!("failed"));
    assert_eq!(refused_status["refused"], json!(true));
    assert_eq!(
        refused_status["manual_steps"][0],
        json!("hermes -p worker gateway migrate --backends --status")
    );
    assert!(
        refused_status["message"]
            .as_str()
            .unwrap()
            .contains("old backend still answering")
    );

    // Multiplex plan/apply.
    let mut multi = json!({
        "profiles": [
            {"profile": "default", "home": "/tmp/d"}, {"profile": "worker", "home": "/tmp/w"}
        ],
        "already_multiplexed": false,
        "blockers": [],
        "notices": [],
        "eligible": true,
    });
    host.set_multiplex_plan(multi.clone());
    let plan: Value = client
        .get(format!("{base}/api/gateway/migrate/plan?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(plan["already_multiplexed"], json!(false));
    multi["blockers"] = json!(["multiplex unsupported"]);
    host.set_multiplex_plan(multi.clone());
    let blocked: Value = client
        .post(format!("{base}/api/gateway/migrate?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(blocked["error"], json!("blocked"));
    multi["blockers"] = json!([]);
    multi["already_multiplexed"] = json!(true);
    host.set_multiplex_plan(multi.clone());
    let already: Value = client
        .post(format!("{base}/api/gateway/migrate?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(already["error"], json!("already_multiplexed"));
    multi["already_multiplexed"] = json!(false);
    multi["profiles"] = json!([{"profile": "default", "home": "/tmp/d"}]);
    host.set_multiplex_plan(multi.clone());
    let nothing_multi: Value = client
        .post(format!("{base}/api/gateway/migrate?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(nothing_multi["error"], json!("nothing_to_do"));
    multi["profiles"] = json!([
        {"profile": "default", "home": "/tmp/d"},
        {"profile": "worker", "home": "/tmp/w"}
    ]);
    host.set_multiplex_plan(multi);
    host.set_outcome(MigrationLaunchOutcome::Started { pid: Some(8765) });
    let started: Value = client
        .post(format!("{base}/api/gateway/migrate?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(started["ok"], json!(true));
    assert_eq!(started["pid"], json!(8765));
    assert_eq!(started["name"], json!("gateway-migrate"));
    assert!(host.calls().iter().any(|call| call == "multiplex:worker"));
    host.set_outcome(MigrationLaunchOutcome::Busy { pid: None });
    assert_eq!(
        client
            .post(format!("{base}/api/gateway/migrate?profile=worker"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::CONFLICT
    );
}

// ---------------------------------------------------------------------------
// Hermes self-update
// ---------------------------------------------------------------------------

struct FakeUpdateRuntime {
    admission: Mutex<UpdateAdmission>,
    managed_externally: AtomicBool,
    install_method: Mutex<String>,
    current_version: Mutex<String>,
    check: Mutex<Option<UpdateCheck>>,
    running: Mutex<Option<(u32, Option<String>)>>,
    spawn_result: Mutex<Result<u32, String>>,
    spawn_calls: Mutex<Vec<String>>,
    check_calls: Mutex<Vec<(String, bool)>>,
    receipt: Mutex<Option<Value>>,
}

impl FakeUpdateRuntime {
    fn new() -> Self {
        Self {
            admission: Mutex::new(UpdateAdmission::Allowed),
            managed_externally: AtomicBool::new(false),
            install_method: Mutex::new("git".to_owned()),
            current_version: Mutex::new("1.2.3".to_owned()),
            check: Mutex::new(None),
            running: Mutex::new(None),
            spawn_result: Mutex::new(Ok(4242)),
            spawn_calls: Mutex::default(),
            check_calls: Mutex::default(),
            receipt: Mutex::new(None),
        }
    }
}

impl UpdateRuntime for FakeUpdateRuntime {
    fn admission(&self, _profile_root: &Path) -> UpdateAdmission {
        self.admission.lock().unwrap().clone()
    }

    fn managed_externally(&self) -> bool {
        self.managed_externally.load(Ordering::SeqCst)
    }

    fn install_method(&self, _profile_root: &Path) -> String {
        self.install_method.lock().unwrap().clone()
    }

    fn current_version(&self) -> String {
        self.current_version.lock().unwrap().clone()
    }

    fn check(&self, profile_root: &Path, force: bool) -> Option<UpdateCheck> {
        self.check_calls
            .lock()
            .unwrap()
            .push((profile_root.display().to_string(), force));
        self.check.lock().unwrap().clone()
    }

    fn running_update(&self) -> Option<(u32, Option<String>)> {
        self.running.lock().unwrap().clone()
    }

    fn spawn_update(&self, _profile_root: &Path, action_id: &str) -> Result<u32, String> {
        self.spawn_calls.lock().unwrap().push(action_id.to_owned());
        self.spawn_result.lock().unwrap().clone()
    }

    fn read_latest_receipt(&self, profile_root: &Path) -> Option<Value> {
        if let Some(receipt) = self.receipt.lock().unwrap().clone() {
            return Some(receipt);
        }
        let path = state_root(profile_root)
            .join("logs")
            .join("update_receipts")
            .join("latest.json");
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok()
    }
}

#[tokio::test]
async fn hermes_update_routes_admit_spawn_check_and_receipt() {
    let (_dir, root) = test_root();
    let state_root = state_root(&root);
    let _worker = create_sibling_profile(&state_root, "worker", "{}\n");
    let dash = dashboard(None);
    let runtime = Arc::new(FakeUpdateRuntime::new());
    dash.set_update_runtime(runtime.clone());
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    let leak = "provider rejected key sk-proj-A1b2C3d4E5f6G7h8I9j0K1l2M3n4 (Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123)";

    assert_eq!(
        anonymous
            .post(format!("{base}/api/hermes/update"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .get(format!("{base}/api/hermes/update/receipt"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Refused admission writes a minimal receipt and returns HTTP 200 ok:false.
    *runtime.admission.lock().unwrap() = UpdateAdmission::Refused {
        code: "commit-build".to_owned(),
        message: "This build doesn't get updates.".to_owned(),
        update_command: String::new(),
    };
    let refused = client
        .post(format!("{base}/api/hermes/update"))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::OK);
    let refused: Value = refused.json().await.unwrap();
    assert_eq!(refused["ok"], json!(false));
    assert_eq!(refused["pid"], Value::Null);
    assert_eq!(refused["name"], json!("hermes-update"));
    assert_eq!(refused["error"], json!("commit-build"));
    assert_eq!(refused["update_command"], json!(""));
    let receipt_path = state_root.join("logs/update_receipts/latest.json");
    assert!(receipt_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&receipt_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    let receipt: Value = client
        .get(format!("{base}/api/hermes/update/receipt"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(receipt["summary"]["outcome"], json!("refused"));
    assert_eq!(receipt["receipt"]["outcome"], json!("refused"));
    assert_eq!(receipt["receipt"]["steps"][0]["name"], json!("admission"));
    assert_eq!(receipt["receipt"]["stop_reason"], json!("commit-build"));
    *runtime.receipt.lock().unwrap() = Some(json!({
        "outcome": "success",
        "started_at": "t0",
        "finished_at": "t1",
        "action_id": "act-1",
        "pre_update": {"sha": "aaa"},
        "post_update": {"sha": "bbb", "version": "1.3.0"},
        "fleet": [{"state": "ok"}, {"state": "ok"}, {"state": "failed"}],
        "followups": [{"step": "restart", "reason": "queued"}],
        "user_action": {"kind": "restart"},
    }));
    let receipt: Value = client
        .get(format!("{base}/api/hermes/update/receipt"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(receipt["summary"]["outcome"], json!("success"));
    assert_eq!(receipt["summary"]["pre_sha"], json!("aaa"));
    assert_eq!(receipt["summary"]["post_sha"], json!("bbb"));
    assert_eq!(receipt["summary"]["post_version"], json!("1.3.0"));
    assert_eq!(receipt["summary"]["fleet_states"], json!(["failed", "ok"]));
    assert_eq!(receipt["summary"]["followups"][0]["step"], json!("restart"));
    assert_eq!(receipt["summary"]["user_action"]["kind"], json!("restart"));
    *runtime.receipt.lock().unwrap() = None;

    // Already running reports the existing pid/action id.
    *runtime.admission.lock().unwrap() = UpdateAdmission::Allowed;
    *runtime.running.lock().unwrap() = Some((777, Some("act-1".to_owned())));
    let already: Value = client
        .post(format!("{base}/api/hermes/update"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(already["ok"], json!(true));
    assert_eq!(already["already_running"], json!(true));
    assert_eq!(already["pid"], json!(777));
    assert_eq!(already["action_id"], json!("act-1"));
    assert!(runtime.spawn_calls.lock().unwrap().is_empty());

    // Fresh spawn returns 32-hex action id; spawn errors are redacted.
    *runtime.running.lock().unwrap() = None;
    *runtime.spawn_result.lock().unwrap() = Ok(4242);
    let spawned: Value = client
        .post(format!("{base}/api/hermes/update"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(spawned["ok"], json!(true));
    assert_eq!(spawned["pid"], json!(4242));
    assert_eq!(spawned["name"], json!("hermes-update"));
    let action_id = spawned["action_id"].as_str().unwrap().to_owned();
    assert_eq!(action_id.len(), 32);
    assert!(action_id.chars().all(|ch| ch.is_ascii_hexdigit()));
    assert_eq!(
        runtime.spawn_calls.lock().unwrap().last().unwrap(),
        &action_id
    );
    *runtime.spawn_result.lock().unwrap() = Err(format!("spawn failed: {leak}"));
    let failed = client
        .post(format!("{base}/api/hermes/update"))
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let failed_text = failed.text().await.unwrap();
    assert!(!failed_text.contains("sk-proj-A1b2C3d4E5f6G7h8I9j0K1l2M3n4"));
    assert!(!failed_text.contains("abcdefghijklmnopqrstuvwxyz0123"));

    // Update check shapes.
    let unreachable: Value = client
        .get(format!("{base}/api/hermes/update/check"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unreachable["install_method"], json!("git"));
    assert_eq!(unreachable["current_version"], json!("1.2.3"));
    assert_eq!(unreachable["behind"], Value::Null);
    assert_eq!(unreachable["update_available"], json!(false));
    assert_eq!(unreachable["can_apply"], json!(true));
    assert_eq!(unreachable["update_command"], json!("hermes update"));
    assert_eq!(
        unreachable["message"],
        json!("Couldn't reach the update source — try again later.")
    );

    *runtime.check.lock().unwrap() = Some(UpdateCheck {
        behind: Some(0),
        ..UpdateCheck::default()
    });
    let latest: Value = client
        .get(format!("{base}/api/hermes/update/check"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(latest["message"], json!("You're on the latest version."));
    assert_eq!(latest["update_available"], json!(false));

    *runtime.check.lock().unwrap() = Some(UpdateCheck {
        behind: Some(0),
        held: Some("waiting".to_owned()),
        source_version: Some("1.3.0".to_owned()),
        channel: Some("stable".to_owned()),
        ..UpdateCheck::default()
    });
    let held: Value = client
        .get(format!("{base}/api/hermes/update/check"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(held["held"], json!("waiting"));
    assert_eq!(held["source_version"], json!("1.3.0"));
    assert!(
        held["message"]
            .as_str()
            .unwrap()
            .contains("predates the gateway runtime")
    );

    let commits: Vec<Value> = (0..25)
        .map(|index| {
            json!({
                "sha": format!("abcdef{index:02}1234567890"),
                "summary": "change",
                "author": "a",
                "at": 1_700_000_000_123i64,
            })
        })
        .collect();
    *runtime.check.lock().unwrap() = Some(UpdateCheck {
        behind: Some(2),
        rollback: true,
        source_version: Some("1.2.0".to_owned()),
        channel: Some("stable".to_owned()),
        branch: Some("main".to_owned()),
        commits,
        ..UpdateCheck::default()
    });
    let rollback: Value = client
        .get(format!(
            "{base}/api/hermes/update/check?force=true&profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rollback["behind"], json!(2));
    assert_eq!(rollback["update_available"], json!(true));
    assert_eq!(rollback["rollback_to"], json!("1.2.0"));
    assert_eq!(rollback["channel"], json!("stable"));
    assert_eq!(rollback["branch"], json!("main"));
    assert!(
        rollback["message"]
            .as_str()
            .unwrap()
            .contains("newer than stable release v1.2.0")
    );
    assert_eq!(rollback["commits"].as_array().unwrap().len(), 20);
    assert_eq!(rollback["commits"][0]["sha"], json!("abcdef0"));
    assert_eq!(rollback["commits"][0]["at"], json!(1_700_000_000));
    let check_calls = runtime.check_calls.lock().unwrap().clone();
    assert!(check_calls.last().unwrap().1);
    assert!(
        check_calls
            .last()
            .unwrap()
            .0
            .replace('\\', "/")
            .ends_with("profiles/worker")
    );

    runtime.managed_externally.store(true, Ordering::SeqCst);
    let managed: Value = client
        .get(format!("{base}/api/hermes/update/check"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(managed["install_method"], json!("managed-runtime"));
    assert_eq!(managed["can_apply"], json!(false));
    assert_eq!(managed["update_command"], json!(""));
    assert!(
        managed["message"]
            .as_str()
            .unwrap()
            .contains("managed outside this dashboard")
    );
    runtime.managed_externally.store(false, Ordering::SeqCst);

    for (method, needle, command) in [
        (
            "docker",
            "Docker",
            "docker pull nousresearch/hermes-agent:latest",
        ),
        ("apt", "Termux APT", "pkg upgrade hermes-agent"),
        ("nix", "Nix", "nix profile upgrade hermes-agent"),
    ] {
        *runtime.install_method.lock().unwrap() = method.to_owned();
        let body: Value = client
            .get(format!("{base}/api/hermes/update/check"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(body["install_method"], json!(method));
        assert_eq!(body["can_apply"], json!(false));
        assert_eq!(body["update_command"], json!(command));
        assert!(body["message"].as_str().unwrap().contains(needle), "{body}");
    }
    *runtime.install_method.lock().unwrap() = "git".to_owned();

    // Commit-build stamp refuses installs in check.
    std::fs::write(
        state_root.join("install-stamp.json"),
        r#"{"source":"commit-build"}"#,
    )
    .unwrap();
    let commit_build: Value = client
        .get(format!("{base}/api/hermes/update/check"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(commit_build["install_method"], json!("desktop-app"));
    assert_eq!(commit_build["update_available"], json!(false));
    assert_eq!(commit_build["can_apply"], json!(false));
    assert_eq!(
        commit_build["message"],
        json!(
            "This build doesn't get updates. Ask the developer who gave it to you for a new build."
        )
    );
    std::fs::remove_file(state_root.join("install-stamp.json")).unwrap();

    assert_eq!(
        client
            .get(format!("{base}/api/hermes/update/check?profile=missing"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!("{base}/api/hermes/update?profile=missing"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

// ---------------------------------------------------------------------------
// Webapp window/socket handoffs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn webapp_window_ticket_handoff_socket_tickets_and_rotation() {
    let (_dir, root) = test_root();
    let state_root = state_root(&root);
    create_sibling_profile(&state_root, "worker", "{}\n");
    let dash = dashboard(None);
    dash.set_ui_surface("gateway");
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    // Other surfaces do not expose private Webapp handoffs or mint socket tickets.
    assert_eq!(
        anonymous
            .get(format!("{base}/webapp/launch"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!("{base}/api/webapp/window-ticket"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    for socket in [
        "gateway",
        "host-terminal",
        "speak-stream",
        "transcribe-stream",
        "relay",
    ] {
        assert_eq!(
            client
                .post(format!("{base}/api/webapp/socket-ticket?socket={socket}"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND,
            "{socket}"
        );
    }
    assert_eq!(
        client
            .post(format!("{base}/api/webapp/socket-ticket?socket=unknown"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    dash.set_ui_surface("webapp");
    dash.set_launch_peer_owner(Arc::new(|| false));

    // Public launch/window handoff pages: CSP nonce, no-store, prefix validation.
    let launch = client
        .get(format!("{base}/webapp/launch"))
        .send()
        .await
        .unwrap();
    assert_eq!(launch.status(), StatusCode::OK);
    assert_eq!(
        launch.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    assert_eq!(
        launch.headers().get(header::REFERRER_POLICY).unwrap(),
        "no-referrer"
    );
    let csp = launch
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(csp.contains("script-src 'nonce-"), "{csp}");
    let launch_body = launch.text().await.unwrap();
    assert!(launch_body.contains("/webapp/window-session"));
    assert!(launch_body.contains("const basePath = \"\";"));
    let prefixed = client
        .get(format!("{base}/webapp/launch"))
        .header("x-forwarded-prefix", "/pre/fix/")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(prefixed.contains("const basePath = \"/pre/fix\";"));
    let invalid_prefix = client
        .get(format!("{base}/webapp/launch"))
        .header("x-forwarded-prefix", "../evil")
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(invalid_prefix.contains("const basePath = \"\";"));
    let window = client
        .get(format!("{base}/webapp/window"))
        .send()
        .await
        .unwrap();
    assert_eq!(window.status(), StatusCode::OK);
    assert!(window.text().await.unwrap().contains("BroadcastChannel"));

    // Window ticket -> same-origin one-use redemption.
    let ticket_resp = client
        .post(format!("{base}/api/webapp/window-ticket"))
        .send()
        .await
        .unwrap();
    assert_eq!(ticket_resp.status(), StatusCode::OK);
    assert_eq!(
        ticket_resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let ticket: Value = ticket_resp.json().await.unwrap();
    let ticket = ticket["ticket"].as_str().unwrap().to_owned();
    assert_eq!(ticket.len(), 43);
    assert!(
        ticket
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    );
    let origin = base.clone();
    let missing_origin = anonymous
        .post(format!("{base}/webapp/window-session"))
        .header("x-hermes-window-ticket", &ticket)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_origin.status(), StatusCode::FORBIDDEN);
    let wrong_origin = anonymous
        .post(format!("{base}/webapp/window-session"))
        .header(header::ORIGIN, "http://evil.test")
        .header("x-hermes-window-ticket", &ticket)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_origin.status(), StatusCode::FORBIDDEN);
    let redeemed = anonymous
        .post(format!("{base}/webapp/window-session"))
        .header(header::ORIGIN, &origin)
        .header("x-hermes-window-ticket", &ticket)
        .send()
        .await
        .unwrap();
    assert_eq!(redeemed.status(), StatusCode::OK);
    assert_eq!(
        redeemed.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store"
    );
    let redeemed: Value = redeemed.json().await.unwrap();
    assert_eq!(redeemed["token"], json!(TOKEN));
    assert_eq!(
        anonymous
            .post(format!("{base}/webapp/window-session"))
            .header(header::ORIGIN, &origin)
            .header("x-hermes-window-ticket", &ticket)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        anonymous
            .post(format!("{base}/webapp/window-session"))
            .header(header::ORIGIN, &origin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Launcher-carried ticket checks the peer owner before burning the ticket.
    let state_ref = dash.clone();
    let launch_state = test_state(&root, state_ref, Arc::new(ScriptedRunner));
    let launch_ticket = super::webapp_admin::mint_launch_ticket(&launch_state).unwrap();
    assert_eq!(
        anonymous
            .post(format!("{base}/webapp/window-session"))
            .header(header::ORIGIN, &origin)
            .header("x-hermes-window-ticket", &launch_ticket)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    dash.set_launch_peer_owner(Arc::new(|| true));
    let launched = anonymous
        .post(format!("{base}/webapp/window-session"))
        .header(header::ORIGIN, &origin)
        .header("x-hermes-window-ticket", &launch_ticket)
        .send()
        .await
        .unwrap();
    assert_eq!(launched.status(), StatusCode::OK);
    assert_eq!(
        launched.json::<Value>().await.unwrap()["token"],
        json!(TOKEN)
    );
    assert_eq!(
        anonymous
            .post(format!("{base}/webapp/window-session"))
            .header(header::ORIGIN, &origin)
            .header("x-hermes-window-ticket", &launch_ticket)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    dash.set_launch_peer_owner(Arc::new(|| false));
    let printed = super::webapp_admin::mint_printed_launch_ticket(&launch_state).unwrap();
    assert_eq!(
        anonymous
            .post(format!("{base}/webapp/window-session"))
            .header(header::ORIGIN, &origin)
            .header("x-hermes-window-ticket", &printed)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Sign-out rotates the browser credential generation and kills pending handoffs.
    let login = anonymous
        .post(format!("{base}/auth/password-login"))
        .json(&json!({"provider": "session-token", "password": TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = cookie_from(&login, "hermes_session_at");
    let pending: Value = client
        .post(format!("{base}/api/webapp/window-ticket"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pending = pending["ticket"].as_str().unwrap().to_owned();
    let logout = anonymous
        .post(format!("{base}/auth/logout"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::FOUND);
    assert_eq!(
        anonymous
            .post(format!("{base}/webapp/window-session"))
            .header(header::ORIGIN, &origin)
            .header("x-hermes-window-ticket", &pending)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Socket tickets: scoped names, profile validation, no-store.
    for socket in [
        "gateway",
        "host-terminal",
        "speak-stream",
        "transcribe-stream",
        "relay",
    ] {
        let response = client
            .post(format!("{base}/api/webapp/socket-ticket?socket={socket}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{socket}");
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        let body: Value = response.json().await.unwrap();
        assert_eq!(body["ttl_seconds"], json!(30));
        assert!(!body["ticket"].as_str().unwrap().is_empty());
    }
    assert_eq!(
        client
            .post(format!(
                "{base}/api/webapp/socket-ticket?socket=gateway&profile=worker"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .post(format!(
                "{base}/api/webapp/socket-ticket?socket=gateway&profile=missing"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Pending handoff cap -> 429.
    let mut minted = 0usize;
    while dash
        .mint_window_ticket(false, Duration::from_secs(30))
        .is_ok()
    {
        minted += 1;
        assert!(minted <= 128);
    }
    assert_eq!(minted, 128);
    assert_eq!(
        client
            .post(format!("{base}/api/webapp/window-ticket"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );
}

// ---------------------------------------------------------------------------
// Host terminal + display RFB
// ---------------------------------------------------------------------------

struct FakeHostTransportCompat {
    inner: Arc<FakeHostState>,
}

struct FakeHostState {
    spawns: Mutex<Vec<(PathBuf, PathBuf, u16, u16)>>,
    inputs: Mutex<Vec<Vec<u8>>>,
    resizes: Mutex<Vec<(u16, u16)>>,
    output_tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    fail: AtomicBool,
}

impl FakeHostTransportCompat {
    fn new() -> Self {
        Self {
            inner: Arc::new(FakeHostState {
                spawns: Mutex::default(),
                inputs: Mutex::default(),
                resizes: Mutex::default(),
                output_tx: Mutex::default(),
                fail: AtomicBool::new(false),
            }),
        }
    }

    fn send_output(&self, bytes: &[u8]) {
        let sender = self
            .inner
            .output_tx
            .lock()
            .unwrap()
            .clone()
            .expect("spawned");
        sender.try_send(bytes.to_vec()).unwrap();
    }

    fn close_output(&self) {
        self.inner.output_tx.lock().unwrap().take();
    }
}

#[async_trait]
impl HostTerminalTransport for FakeHostTransportCompat {
    async fn spawn(
        &self,
        profile_root: &Path,
        cwd: &Path,
        cols: u16,
        rows: u16,
    ) -> Result<HostTerminalSession, String> {
        self.inner.spawns.lock().unwrap().push((
            profile_root.to_path_buf(),
            cwd.to_path_buf(),
            cols,
            rows,
        ));
        if self.inner.fail.load(Ordering::SeqCst) {
            return Err("spawn failed".to_owned());
        }
        let (output_tx, output_rx) = mpsc::channel::<Vec<u8>>(4);
        *self.inner.output_tx.lock().unwrap() = Some(output_tx);
        let (commands_tx, mut commands_rx) = mpsc::channel::<HostTerminalCommand>(8);
        let state = Arc::clone(&self.inner);
        tokio::spawn(async move {
            while let Some(command) = commands_rx.recv().await {
                match command {
                    HostTerminalCommand::Input(data) => {
                        state.inputs.lock().unwrap().push(data);
                    }
                    HostTerminalCommand::Resize { cols, rows } => {
                        state.resizes.lock().unwrap().push((cols, rows));
                    }
                }
            }
        });
        Ok(HostTerminalSession {
            pid: 1234,
            shell: "fake-shell".to_owned(),
            cwd: cwd.to_path_buf(),
            output: output_rx,
            commands: commands_tx,
        })
    }
}

fn host_ticket_ws_url(base: &str, ticket: &str, extra: &str) -> String {
    ws_url(base, &format!("/api/host-terminal?ticket={ticket}{extra}"))
}

async fn mint_socket_ticket(client: &reqwest::Client, base: &str, socket: &str) -> String {
    let response = client
        .post(format!("{base}/api/webapp/socket-ticket?socket={socket}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    body["ticket"].as_str().unwrap().to_owned()
}

async fn wait_metadata<S>(ws: &mut WebSocketStream<S>) -> Value
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    loop {
        match ws_recv_message(ws).await {
            Message::Text(text) => {
                if let Some(json) = text.as_str().strip_prefix("\0HERMES_TERMINAL_META:") {
                    return serde_json::from_str(json).unwrap();
                }
            }
            other => panic!("unexpected frame before metadata: {other:?}"),
        }
    }
}

#[tokio::test]
async fn host_terminal_ticket_policy_metadata_frames_and_lifecycle() {
    let (_dir, root) = test_root();
    let dash = dashboard(None);
    dash.set_ui_surface("webapp");
    let transport = Arc::new(FakeHostTransportCompat::new());
    dash.set_host_terminal_transport(transport.clone());
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // No ticket / standing token / wrong socket tickets refuse before upgrade.
    assert!(
        tokio_tungstenite::connect_async(ws_url(&base, "/api/host-terminal"))
            .await
            .is_err()
    );
    assert!(
        tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!("/api/host-terminal?token={TOKEN}")
        ))
        .await
        .is_err()
    );
    let gateway_ticket = mint_socket_ticket(&client, &base, "gateway").await;
    assert!(
        tokio_tungstenite::connect_async(host_ticket_ws_url(&base, &gateway_ticket, ""))
            .await
            .is_err()
    );
    let speak_ticket = mint_socket_ticket(&client, &base, "speak-stream").await;
    assert!(
        tokio_tungstenite::connect_async(host_ticket_ws_url(&base, &speak_ticket, ""))
            .await
            .is_err()
    );

    // Origin check and query validation happen before spawning.
    let origin_ticket = mint_socket_ticket(&client, &base, "host-terminal").await;
    let mut request = host_ticket_ws_url(&base, &origin_ticket, "")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(header::ORIGIN, HeaderValue::from_static("http://evil.test"));
    assert!(tokio_tungstenite::connect_async(request).await.is_err());
    let cwd_ticket = mint_socket_ticket(&client, &base, "host-terminal").await;
    assert!(
        tokio_tungstenite::connect_async(host_ticket_ws_url(
            &base,
            &cwd_ticket,
            "&cwd=definitely-missing"
        ))
        .await
        .is_err()
    );
    let dims_ticket = mint_socket_ticket(&client, &base, "host-terminal").await;
    assert!(
        tokio_tungstenite::connect_async(host_ticket_ws_url(&base, &dims_ticket, "&cols=9999"))
            .await
            .is_err()
    );
    assert!(transport.inner.spawns.lock().unwrap().is_empty());

    // Happy path: metadata, binary output, text/binary input, resize escapes.
    let ticket = mint_socket_ticket(&client, &base, "host-terminal").await;
    let (mut ws, _) =
        tokio_tungstenite::connect_async(host_ticket_ws_url(&base, &ticket, "&cols=100&rows=40"))
            .await
            .unwrap();
    let metadata = wait_metadata(&mut ws).await;
    assert_eq!(metadata["shell"], json!("fake-shell"));
    assert_eq!(metadata["cwd"], json!(root.display().to_string()));
    assert_eq!(metadata["reconnected"], json!(false));
    assert_eq!(metadata["retentionSeconds"], json!(900));
    assert_eq!(metadata["truncated"], json!(false));
    let terminal_id = metadata["terminalId"].as_str().unwrap().to_owned();
    assert_eq!(terminal_id.len(), 43);
    let spawns = transport.inner.spawns.lock().unwrap().clone();
    assert_eq!(spawns.len(), 1);
    assert_eq!(spawns[0], (root.clone(), root.clone(), 100, 40));

    transport.send_output(b"hello-shell");
    match ws_recv_message(&mut ws).await {
        Message::Binary(bytes) => assert_eq!(bytes.as_ref(), b"hello-shell"),
        other => panic!("expected binary output, got {other:?}"),
    }
    ws.send(Message::Text("ls\r".into())).await.unwrap();
    wait_until(|| {
        transport
            .inner
            .inputs
            .lock()
            .unwrap()
            .iter()
            .any(|input| input == b"ls\r")
    })
    .await;
    ws.send(Message::Text("\x1b[RESIZE:100;30]".into()))
        .await
        .unwrap();
    wait_until(|| transport.inner.resizes.lock().unwrap().contains(&(100, 30))).await;
    ws.send(Message::Binary(
        b"{\"type\":\"resize\",\"cols\":120,\"rows\":40}"
            .to_vec()
            .into(),
    ))
    .await
    .unwrap();
    wait_until(|| transport.inner.resizes.lock().unwrap().contains(&(120, 40))).await;
    ws.send(Message::Text("x".repeat(70 * 1024).into()))
        .await
        .unwrap();
    assert_eq!(ws_recv_close_code(&mut ws).await, 1009);

    // Single use.
    assert!(
        tokio_tungstenite::connect_async(host_ticket_ws_url(&base, &ticket, ""))
            .await
            .is_err()
    );

    // Child EOF sends closed metadata then close 4410.
    let eof_ticket = mint_socket_ticket(&client, &base, "host-terminal").await;
    let (mut ws, _) = tokio_tungstenite::connect_async(host_ticket_ws_url(&base, &eof_ticket, ""))
        .await
        .unwrap();
    let metadata = wait_metadata(&mut ws).await;
    assert_eq!(metadata["shell"], json!("fake-shell"));
    transport.close_output();
    let closed = wait_metadata(&mut ws).await;
    assert_eq!(closed["closed"], json!(true));
    assert_eq!(ws_recv_close_code(&mut ws).await, 4410);

    // Spawn failure reports an error line then closes 1011.
    transport.inner.fail.store(true, Ordering::SeqCst);
    let fail_ticket = mint_socket_ticket(&client, &base, "host-terminal").await;
    let (mut ws, _) = tokio_tungstenite::connect_async(host_ticket_ws_url(&base, &fail_ticket, ""))
        .await
        .unwrap();
    match ws_recv_message(&mut ws).await {
        Message::Text(text) => assert!(text.as_str().contains("Could not start a host terminal")),
        other => panic!("expected failure line, got {other:?}"),
    }
    assert_eq!(ws_recv_close_code(&mut ws).await, 1011);
    transport.inner.fail.store(false, Ordering::SeqCst);

    // Non-webapp surfaces refuse the route even with a manually minted ticket.
    let manual_ticket = dash.mint_ticket_scoped(
        &super::Principal::token(false),
        Some("host-terminal".to_owned()),
        None,
        Duration::from_secs(30),
    );
    dash.set_ui_surface("gateway");
    assert!(
        tokio_tungstenite::connect_async(host_ticket_ws_url(&base, &manual_ticket, ""))
            .await
            .is_err()
    );
}

struct FakeDisplayTransport {
    opened: Mutex<Vec<PathBuf>>,
    inbound_tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    outbound_rx: Mutex<Option<mpsc::Receiver<Vec<u8>>>>,
    fail: AtomicBool,
}

impl FakeDisplayTransport {
    fn new() -> Self {
        Self {
            opened: Mutex::default(),
            inbound_tx: Mutex::default(),
            outbound_rx: Mutex::default(),
            fail: AtomicBool::new(false),
        }
    }
}

impl DisplayTransport for FakeDisplayTransport {
    fn open(&self, profile_root: &Path) -> Result<DisplaySession, String> {
        self.opened.lock().unwrap().push(profile_root.to_path_buf());
        if self.fail.load(Ordering::SeqCst) {
            return Err("desktop down".to_owned());
        }
        let (inbound_tx, inbound_rx) = mpsc::channel::<Vec<u8>>(4);
        let (outbound_tx, outbound_rx) = mpsc::channel::<Vec<u8>>(4);
        *self.inbound_tx.lock().unwrap() = Some(inbound_tx);
        *self.outbound_rx.lock().unwrap() = Some(outbound_rx);
        Ok(DisplaySession {
            inbound: inbound_rx,
            outbound: outbound_tx,
        })
    }
}

struct FakeDisplayBackend {
    running: AtomicBool,
}

impl FakeDisplayBackend {
    fn new(running: bool) -> Self {
        Self {
            running: AtomicBool::new(running),
        }
    }

    fn status_value(&self) -> Value {
        json!({
            "supported": true,
            "installed": true,
            "running": self.running.load(Ordering::SeqCst),
            "geometry": "1024x768",
            "missing": [],
        })
    }
}

impl DisplayBackend for FakeDisplayBackend {
    fn status(&self, _profile_root: &Path) -> Result<Value, String> {
        Ok(self.status_value())
    }

    fn start(&self, _profile_root: &Path) -> Result<Value, String> {
        self.running.store(true, Ordering::SeqCst);
        Ok(self.status_value())
    }

    fn observe_ready(&self, _profile_root: &Path) -> bool {
        self.running.load(Ordering::SeqCst)
    }
}

#[tokio::test]
async fn display_ws_consumes_single_use_ticket_and_bridges_binary_frames() {
    let (_dir, root) = test_root();
    let dash = dashboard(None);
    let transport = Arc::new(FakeDisplayTransport::new());
    dash.set_display_transport(transport.clone());
    let backend = Arc::new(FakeDisplayBackend::new(true));
    let mut state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    state.ws_chat = Arc::new(
        RpcServer::new(root.clone(), Arc::new(ScriptedRunner))
            .with_display_backend(backend.clone()),
    );
    let (base, _server) = spawn_gateway(state).await;
    let mut rpc =
        tokio_tungstenite::connect_async(ws_url(&base, &format!("/api/ws?token={TOKEN}")))
            .await
            .unwrap()
            .0;
    let ready = ws_recv_json(&mut rpc).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    let started = ws_rpc(&mut rpc, 1, "display.start", json!({})).await;
    assert_eq!(started["result"]["running"], json!(true));
    let observed = ws_rpc(&mut rpc, 2, "display.observe", json!({})).await;
    let ticket = observed["result"]["ticket"].as_str().unwrap().to_owned();
    assert!(ticket.starts_with("display_"));
    assert_eq!(observed["result"]["path"], json!("/api/display/ws"));

    // Missing / unknown ticket closes 4401 after accept.
    for path in [
        "/api/display/ws",
        "/api/display/ws?display_ticket=display_unknown",
    ] {
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_url(&base, path))
            .await
            .unwrap();
        assert_eq!(ws_recv_close_code(&mut ws).await, 4401);
    }

    // Cross-origin upgrade is refused before the ticket is consumed.
    let mut request = ws_url(&base, &format!("/api/display/ws?display_ticket={ticket}"))
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(header::ORIGIN, HeaderValue::from_static("http://evil.test"));
    assert!(tokio_tungstenite::connect_async(request).await.is_err());

    // Valid ticket opens the RFB transport, bridges binary both ways, text closes 1003.
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/display/ws?display_ticket={ticket}"),
    ))
    .await
    .unwrap();
    wait_until(|| !transport.opened.lock().unwrap().is_empty()).await;
    assert_eq!(transport.opened.lock().unwrap()[0], root);
    transport
        .inbound_tx
        .lock()
        .unwrap()
        .clone()
        .unwrap()
        .try_send(b"RFB-SERVER".to_vec())
        .unwrap();
    match ws_recv_message(&mut ws).await {
        Message::Binary(bytes) => assert_eq!(bytes.as_ref(), b"RFB-SERVER"),
        other => panic!("expected binary, got {other:?}"),
    }
    ws.send(Message::Binary(b"RFB-CLIENT".to_vec().into()))
        .await
        .unwrap();
    wait_until(|| {
        transport
            .outbound_rx
            .lock()
            .unwrap()
            .as_mut()
            .and_then(|rx| rx.try_recv().ok())
            .is_some_and(|bytes| bytes == b"RFB-CLIENT")
    })
    .await;
    ws.send(Message::Text("not-binary".into())).await.unwrap();
    assert_eq!(ws_recv_close_code(&mut ws).await, 1003);

    // Replayed ticket is refused.
    let (mut replay, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/display/ws?display_ticket={ticket}"),
    ))
    .await
    .unwrap();
    assert_eq!(ws_recv_close_code(&mut replay).await, 4401);

    // Transport failure closes 4001 and still burns the single-use ticket.
    let observed = ws_rpc(&mut rpc, 3, "display.observe", json!({})).await;
    let fail_ticket = observed["result"]["ticket"].as_str().unwrap().to_owned();
    transport.fail.store(true, Ordering::SeqCst);
    let (mut failed, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/display/ws?display_ticket={fail_ticket}"),
    ))
    .await
    .unwrap();
    assert_eq!(ws_recv_close_code(&mut failed).await, 4001);
    let (mut replay_failed, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/display/ws?display_ticket={fail_ticket}"),
    ))
    .await
    .unwrap();
    assert_eq!(ws_recv_close_code(&mut replay_failed).await, 4401);
    transport.fail.store(false, Ordering::SeqCst);

    // RFB endpoint EOF closes 4001.
    let observed = ws_rpc(&mut rpc, 4, "display.observe", json!({})).await;
    let eof_ticket = observed["result"]["ticket"].as_str().unwrap().to_owned();
    let (mut eof_ws, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/display/ws?display_ticket={eof_ticket}"),
    ))
    .await
    .unwrap();
    wait_until(|| transport.inbound_tx.lock().unwrap().is_some()).await;
    transport.inbound_tx.lock().unwrap().take();
    assert_eq!(ws_recv_close_code(&mut eof_ws).await, 4001);
}

// ---------------------------------------------------------------------------
// Streaming TTS / STT WebSockets
// ---------------------------------------------------------------------------

struct FakeStreamState {
    opened: AtomicUsize,
    rate: Mutex<Option<u32>>,
    pushed: Mutex<Vec<u8>>,
    cancelled: AtomicBool,
    finalized: AtomicBool,
    partials_sent: AtomicBool,
}

struct FakeTranscribeSession {
    partials: mpsc::Sender<String>,
    state: Arc<FakeStreamState>,
    finalize_error: Option<String>,
}

#[async_trait]
impl super::audio_admin::TranscribeStreamSession for FakeTranscribeSession {
    fn set_input_rate(&mut self, sample_rate: u32) -> Result<(), String> {
        *self.state.rate.lock().unwrap() = Some(sample_rate);
        Ok(())
    }

    async fn push_audio(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        self.state.pushed.lock().unwrap().extend_from_slice(&bytes);
        if !self.state.partials_sent.swap(true, Ordering::SeqCst) {
            let _ = self.partials.try_send("partial".to_owned());
        }
        Ok(())
    }

    async fn finalize(self: Box<Self>) -> Result<super::audio_admin::TranscribeOutput, String> {
        self.state.finalized.store(true, Ordering::SeqCst);
        if let Some(error) = self.finalize_error {
            return Err(error);
        }
        Ok(super::audio_admin::TranscribeOutput {
            transcript: "final text".to_owned(),
            provider: Some("fake-stt".to_owned()),
        })
    }

    fn cancel(self: Box<Self>) {
        self.state.cancelled.store(true, Ordering::SeqCst);
    }
}

struct FakeStreamAudio {
    synthesized: Mutex<Vec<String>>,
    stream_state: Arc<FakeStreamState>,
    open_none: AtomicBool,
    finalize_error: Mutex<Option<String>>,
}

impl FakeStreamAudio {
    fn new() -> Self {
        Self {
            synthesized: Mutex::default(),
            stream_state: Arc::new(FakeStreamState {
                opened: AtomicUsize::new(0),
                rate: Mutex::default(),
                pushed: Mutex::default(),
                cancelled: AtomicBool::new(false),
                finalized: AtomicBool::new(false),
                partials_sent: AtomicBool::new(false),
            }),
            open_none: AtomicBool::new(false),
            finalize_error: Mutex::default(),
        }
    }
}

#[async_trait]
impl super::audio_admin::AudioRuntime for FakeStreamAudio {
    async fn speak(
        &self,
        _profile: &Path,
        _text: &str,
    ) -> Result<super::audio_admin::SpeakOutput, super::audio_admin::SpeakError> {
        Ok(super::audio_admin::SpeakOutput {
            bytes: b"audio".to_vec(),
            mime_type: "audio/mpeg".to_owned(),
            provider: Some("fake".to_owned()),
        })
    }

    async fn transcribe(
        &self,
        _profile: &Path,
        _audio: &[u8],
        _mime_type: &str,
    ) -> Result<super::audio_admin::TranscribeOutput, super::audio_admin::TranscribeError> {
        Ok(super::audio_admin::TranscribeOutput {
            transcript: "text".to_owned(),
            provider: Some("fake".to_owned()),
        })
    }

    async fn elevenlabs_voices(
        &self,
        _profile: &Path,
        _api_key: &str,
    ) -> Result<Value, super::audio_admin::VoicesError> {
        Ok(json!({"available": false, "voices": []}))
    }

    async fn voice_live_session(
        &self,
        _profile: &Path,
        _sdp: &str,
        _history: Option<&Value>,
    ) -> Result<Value, super::audio_admin::LiveError> {
        Ok(json!({"session": {}}))
    }

    async fn warm_tts(&self, _profile: &Path, _lease: &str) -> Result<Value, String> {
        Ok(json!({}))
    }

    async fn warm_stt(&self, _profile: &Path, _lease: &str) -> Result<Value, String> {
        Ok(json!({}))
    }

    async fn open_transcribe_stream(
        &self,
        _profile: &Path,
        partials: mpsc::Sender<String>,
    ) -> Result<Option<Box<dyn super::audio_admin::TranscribeStreamSession>>, String> {
        self.stream_state.opened.fetch_add(1, Ordering::SeqCst);
        if self.open_none.load(Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(Some(Box::new(FakeTranscribeSession {
            partials,
            state: Arc::clone(&self.stream_state),
            finalize_error: self.finalize_error.lock().unwrap().clone(),
        })))
    }

    async fn synthesize_sentence(
        &self,
        _profile: &Path,
        text: &str,
    ) -> Result<super::audio_admin::SpeakPcm, super::audio_admin::SpeakError> {
        self.synthesized.lock().unwrap().push(text.to_owned());
        if text.contains("fail") {
            return Err(super::audio_admin::SpeakError::BadRequest(
                "synthesis failed".to_owned(),
            ));
        }
        Ok(super::audio_admin::SpeakPcm {
            bytes: vec![1, 2, 3, 4],
            sample_rate: 16_000,
            channels: 1,
        })
    }
}

#[tokio::test]
async fn audio_stream_websockets_require_scoped_tickets_and_bound_frames() {
    let (_dir, root) = test_root();
    let dash = dashboard(None);
    dash.set_ui_surface("webapp");
    let runtime = Arc::new(FakeStreamAudio::new());
    dash.set_audio_runtime(runtime.clone());
    let state = test_state(&root, dash.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();
    let leak = "provider rejected key sk-proj-A1b2C3d4E5f6G7h8I9j0K1l2M3n4 (Authorization: Bearer abcdefghijklmnopqrstuvwxyz0123)";

    // Missing / wrong / replayed credentials refuse the audio sockets.
    assert!(
        tokio_tungstenite::connect_async(ws_url(&base, "/api/audio/speak-stream"))
            .await
            .is_err()
    );
    assert!(
        tokio_tungstenite::connect_async(ws_url(&base, "/api/audio/transcribe-stream"))
            .await
            .is_err()
    );

    // Same-origin check before upgrade.
    let wrong_origin_ticket = mint_socket_ticket(&client, &base, "speak-stream").await;
    let mut request = ws_url(
        &base,
        &format!("/api/audio/speak-stream?ticket={wrong_origin_ticket}"),
    )
    .into_client_request()
    .unwrap();
    request
        .headers_mut()
        .insert(header::ORIGIN, HeaderValue::from_static("http://evil.test"));
    assert!(tokio_tungstenite::connect_async(request).await.is_err());

    // Speak stream: tickets are single-use and socket-scoped.
    let gateway_ticket = mint_socket_ticket(&client, &base, "gateway").await;
    assert!(
        tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!("/api/audio/speak-stream?ticket={gateway_ticket}")
        ))
        .await
        .is_err()
    );
    let transcribe_ticket = mint_socket_ticket(&client, &base, "transcribe-stream").await;
    assert!(
        tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!("/api/audio/speak-stream?ticket={transcribe_ticket}")
        ))
        .await
        .is_err()
    );
    let speak_ticket = mint_socket_ticket(&client, &base, "speak-stream").await;
    let (mut speak, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/audio/speak-stream?ticket={speak_ticket}"),
    ))
    .await
    .unwrap();
    speak
        .send(Message::Text(json!({"text": "Hello. "}).to_string().into()))
        .await
        .unwrap();
    assert_eq!(
        ws_recv_json(&mut speak).await,
        json!({"type": "start", "sample_rate": 16000, "channels": 1})
    );
    match ws_recv_message(&mut speak).await {
        Message::Binary(bytes) => assert_eq!(bytes.as_ref(), &[1, 2, 3, 4]),
        other => panic!("expected pcm, got {other:?}"),
    }
    speak
        .send(Message::Text(
            json!({"text": "Again.", "done": true}).to_string().into(),
        ))
        .await
        .unwrap();
    match ws_recv_message(&mut speak).await {
        Message::Binary(bytes) => assert_eq!(bytes.as_ref(), &[1, 2, 3, 4]),
        other => panic!("expected pcm, got {other:?}"),
    }
    assert_eq!(ws_recv_json(&mut speak).await, json!({"type": "end"}));
    assert_eq!(
        runtime.synthesized.lock().unwrap().as_slice(),
        ["Hello.", "Again."]
    );
    assert!(
        tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!("/api/audio/speak-stream?ticket={speak_ticket}")
        ))
        .await
        .is_err()
    );

    // Fallback when synthesis fails; empty text still emits start/end.
    let fail_ticket = mint_socket_ticket(&client, &base, "speak-stream").await;
    let (mut failed, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/audio/speak-stream?ticket={fail_ticket}"),
    ))
    .await
    .unwrap();
    failed
        .send(Message::Text(
            json!({"text": "fail please", "done": true})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    assert_eq!(ws_recv_json(&mut failed).await, json!({"type": "fallback"}));
    let empty_ticket = mint_socket_ticket(&client, &base, "speak-stream").await;
    let (mut empty, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/audio/speak-stream?ticket={empty_ticket}"),
    ))
    .await
    .unwrap();
    empty
        .send(Message::Text(
            json!({"text": "   ", "done": true}).to_string().into(),
        ))
        .await
        .unwrap();
    assert_eq!(
        ws_recv_json(&mut empty).await,
        json!({"type": "start", "sample_rate": 24000, "channels": 1})
    );
    assert_eq!(ws_recv_json(&mut empty).await, json!({"type": "end"}));

    // Oversized text frame closes 1009.
    let big_ticket = mint_socket_ticket(&client, &base, "speak-stream").await;
    let (mut big, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/audio/speak-stream?ticket={big_ticket}"),
    ))
    .await
    .unwrap();
    big.send(Message::Text(
        format!("{{\"text\":\"{}\"}}", "x".repeat(70 * 1024)).into(),
    ))
    .await
    .unwrap();
    assert_eq!(ws_recv_close_code(&mut big).await, 1009);

    // Unnamed native ticket opens a voice stream.
    let unnamed: Value = client
        .post(format!("{base}/api/auth/ws-ticket"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let unnamed = unnamed["ticket"].as_str().unwrap().to_owned();
    let (mut native, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/audio/speak-stream?ticket={unnamed}"),
    ))
    .await
    .unwrap();
    native
        .send(Message::Text(
            json!({"text": "Hi.", "done": true}).to_string().into(),
        ))
        .await
        .unwrap();
    assert_eq!(ws_recv_json(&mut native).await["type"], json!("start"));
    match ws_recv_message(&mut native).await {
        Message::Binary(bytes) => assert_eq!(bytes.as_ref(), &[1, 2, 3, 4]),
        other => panic!("expected pcm, got {other:?}"),
    }
    assert_eq!(ws_recv_json(&mut native).await["type"], json!("end"));

    // Transcribe stream: live session partial + final, scoped ticket.
    let transcribe_ticket = mint_socket_ticket(&client, &base, "transcribe-stream").await;
    let (mut transcribe, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/audio/transcribe-stream?ticket={transcribe_ticket}"),
    ))
    .await
    .unwrap();
    transcribe
        .send(Message::Text(
            json!({"sample_rate": 16000}).to_string().into(),
        ))
        .await
        .unwrap();
    transcribe
        .send(Message::Binary(vec![1, 2, 3].into()))
        .await
        .unwrap();
    assert_eq!(
        ws_recv_json(&mut transcribe).await,
        json!({"type": "partial", "text": "partial"})
    );
    transcribe
        .send(Message::Text(json!({"eos": true}).to_string().into()))
        .await
        .unwrap();
    assert_eq!(
        ws_recv_json(&mut transcribe).await,
        json!({"type": "final", "transcript": "final text", "provider": "fake-stt"})
    );
    assert_eq!(*runtime.stream_state.rate.lock().unwrap(), Some(16000));
    assert_eq!(
        runtime.stream_state.pushed.lock().unwrap().as_slice(),
        &[1, 2, 3]
    );

    // No live STT answers a typed error so clients fall back.
    runtime.open_none.store(true, Ordering::SeqCst);
    let no_stt_ticket = mint_socket_ticket(&client, &base, "transcribe-stream").await;
    let (mut no_stt, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/audio/transcribe-stream?ticket={no_stt_ticket}"),
    ))
    .await
    .unwrap();
    let error = ws_recv_json(&mut no_stt).await;
    assert_eq!(error["type"], json!("error"));
    assert_eq!(
        error["message"],
        json!("no live STT for the configured provider")
    );
    runtime.open_none.store(false, Ordering::SeqCst);

    // Invalid sample rate cancels the session.
    runtime
        .stream_state
        .cancelled
        .store(false, Ordering::SeqCst);
    let bad_rate_ticket = mint_socket_ticket(&client, &base, "transcribe-stream").await;
    let (mut bad_rate, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/audio/transcribe-stream?ticket={bad_rate_ticket}"),
    ))
    .await
    .unwrap();
    bad_rate
        .send(Message::Text(
            json!({"sample_rate": 1000}).to_string().into(),
        ))
        .await
        .unwrap();
    let bad_rate_close = ws_recv_close_code(&mut bad_rate).await;
    assert!(
        matches!(bad_rate_close, 1000 | 1005),
        "unexpected close {bad_rate_close}"
    );
    wait_until(|| runtime.stream_state.cancelled.load(Ordering::SeqCst)).await;

    // Finalize errors are redacted.
    *runtime.finalize_error.lock().unwrap() = Some(leak.to_owned());
    let error_ticket = mint_socket_ticket(&client, &base, "transcribe-stream").await;
    let (mut failing, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/audio/transcribe-stream?ticket={error_ticket}"),
    ))
    .await
    .unwrap();
    failing
        .send(Message::Text(
            json!({"sample_rate": 16000}).to_string().into(),
        ))
        .await
        .unwrap();
    failing
        .send(Message::Text(json!({"eos": true}).to_string().into()))
        .await
        .unwrap();
    let error = ws_recv_json(&mut failing).await;
    assert_eq!(error["type"], json!("error"));
    let message = error["message"].as_str().unwrap();
    assert!(!message.contains("sk-proj-A1b2C3d4E5f6G7h8I9j0K1l2M3n4"));
    assert!(!message.contains("abcdefghijklmnopqrstuvwxyz0123"));
    *runtime.finalize_error.lock().unwrap() = None;

    // Cookie-session logout closes a live audio socket with 4401.
    let login = anonymous
        .post(format!("{base}/auth/password-login"))
        .json(&json!({"provider": "session-token", "password": TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = cookie_from(&login, "hermes_session_at");
    let cookie_ticket: Value = anonymous
        .post(format!(
            "{base}/api/webapp/socket-ticket?socket=speak-stream"
        ))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let cookie_ticket = cookie_ticket["ticket"].as_str().unwrap().to_owned();
    let (mut live, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/audio/speak-stream?ticket={cookie_ticket}"),
    ))
    .await
    .unwrap();
    let logout = anonymous
        .post(format!("{base}/auth/logout"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::FOUND);
    assert_eq!(ws_recv_close_code(&mut live).await, 4401);
}
