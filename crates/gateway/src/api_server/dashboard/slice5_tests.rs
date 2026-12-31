//! Deterministic loopback tests for dashboard remaining-routers slice 5.
//!
//! Covers static fonts/ds-assets with active user-theme bootstrap and SPA/API fallback,
//! memory route profile scoping, profile describe-auto seam and export `extra_files`, cron live
//! cancel with output-doc/session run reconciliation, media model catalogs, and
//! model/custom-endpoint profile scoping.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use rusqlite::params;
use serde_json::{Value, json};

use super::memory_runtime::{MemoryOAuthFlowError, MemoryProviderOAuthFlow};
use super::profiles_extras::{ProfileDescribeOutcome, ProfileDescriber};
use super::tests::{
    ScriptedRunner, TOKEN, dashboard, no_redirect_client, spawn_gateway, test_root, test_state,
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

fn create_sibling_profile(state_root: &Path, name: &str, config: &str) -> PathBuf {
    let dir = state_root.join("profiles").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.yaml"), config).unwrap();
    dir
}

async fn seed_cron_session(root: &Path, session_id: &str) {
    let id: SessionId = session_id.parse().unwrap();
    {
        let mut session = SqliteSession::open(root.to_path_buf(), id, false)
            .await
            .unwrap();
        session
            .append(&[Message::User {
                content: "cron prompt".to_owned(),
            }])
            .await
            .unwrap();
    }
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64();
    connection
        .execute(
            "UPDATE session_metadata SET source = 'cron', started_at = ?1, ended_at = ?1 + 10, \
             input_tokens = 12, output_tokens = 7, message_count = 1, \
             model = 'cron-model', cwd = '/work/cron' WHERE session_id = ?2",
            params![now - 60.0, session_id],
        )
        .unwrap();
}

// ---------------------------------------------------------------------------
// Static assets, theme bootstrap and SPA/API fallback
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dashboard_static_assets_theme_bootstrap_and_fallback() {
    let (_dir, root) = test_root();
    let dist = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dist.path().join("fonts")).unwrap();
    std::fs::create_dir_all(dist.path().join("fonts-terminal")).unwrap();
    std::fs::create_dir_all(dist.path().join("ds-assets")).unwrap();
    std::fs::write(dist.path().join("fonts/Font.woff2"), b"font-bytes").unwrap();
    std::fs::write(dist.path().join("fonts-terminal/Term.woff2"), b"term-bytes").unwrap();
    std::fs::write(dist.path().join("ds-assets/bg.png"), b"png-bytes").unwrap();
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: m\ndashboard:\n  theme: ocean\n",
    )
    .unwrap();

    let dash = dashboard(None);
    dash.set_web_dist(Some(dist.path().to_path_buf()));
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let anonymous = no_redirect_client();

    // A missing user theme YAML means no bootstrap injection.
    let index = anonymous.get(format!("{base}/")).send().await.unwrap();
    assert_eq!(index.status(), StatusCode::OK);
    let text = index.text().await.unwrap();
    assert!(!text.contains("hermes-theme-bootstrap"), "{text}");

    // User theme YAML activates the critical-CSS bootstrap inside <head>.
    let themes_dir = root.join("dashboard-themes");
    std::fs::create_dir_all(&themes_dir).unwrap();
    std::fs::write(
        themes_dir.join("ocean.yaml"),
        "name: ocean\nlabel: Ocean\npalette:\n  background:\n    hex: \"#0a1628\"\n  midground:\n    hex: \"#dbe4f0\"\ntypography:\n  fontSans: \"Inter, sans-serif\"\n  baseSize: \"17px\"\n",
    )
    .unwrap();
    let index = anonymous.get(format!("{base}/")).send().await.unwrap();
    let text = index.text().await.unwrap();
    assert!(
        text.contains("<style id=\"hermes-theme-bootstrap\">"),
        "{text}"
    );
    assert!(text.contains("--background-base:#0a1628;"), "{text}");
    assert!(text.contains("--theme-base-size:17px;"), "{text}");
    let head = text.split("</head>").next().unwrap();
    assert!(head.contains("hermes-theme-bootstrap"), "{text}");

    // Built-in theme disables the bootstrap (the bundle owns it).
    std::fs::write(
        root.join("config.yaml"),
        "model:\n  default: m\ndashboard:\n  theme: default\n",
    )
    .unwrap();
    let text = anonymous
        .get(format!("{base}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!text.contains("hermes-theme-bootstrap"), "{text}");

    // Public static asset routes serve configured web-dist files with MIME types.
    for (path, content_type, body) in [
        ("/fonts/Font.woff2", "font/woff2", b"font-bytes".as_slice()),
        (
            "/fonts-terminal/Term.woff2",
            "font/woff2",
            b"term-bytes".as_slice(),
        ),
        ("/ds-assets/bg.png", "image/png", b"png-bytes".as_slice()),
    ] {
        let response = anonymous.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            content_type,
            "{path}"
        );
        assert_eq!(response.bytes().await.unwrap().as_ref(), body, "{path}");
    }
    for path in [
        "/fonts/Missing.woff2",
        "/fonts-terminal/missing.woff2",
        "/ds-assets/missing.png",
        "/fonts/..%2f..%2fconfig.yaml",
    ] {
        let response = anonymous.get(format!("{base}{path}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        let body = response.text().await.unwrap();
        assert!(!body.contains("Hermes Agent Dashboard"), "{path}: {body}");
    }

    // Unknown API routes answer JSON 404; client-side routes return the embedded shell.
    let client = admin_client();
    let missing_api = client.get(format!("{base}/api/nope")).send().await.unwrap();
    assert_eq!(missing_api.status(), StatusCode::NOT_FOUND);
    let payload: Value = missing_api.json().await.unwrap();
    assert_eq!(payload["detail"], json!("No such API endpoint: /api/nope"));
    let client_route = client
        .get(format!("{base}/chat/fonts-and-assets"))
        .send()
        .await
        .unwrap();
    assert_eq!(client_route.status(), StatusCode::OK);
    let html = client_route.text().await.unwrap();
    assert!(html.contains("Hermes Agent Dashboard"), "{html}");
    let unauth_client_route = anonymous
        .get(format!("{base}/chat/fonts-and-assets"))
        .send()
        .await
        .unwrap();
    assert!(
        matches!(
            unauth_client_route.status(),
            StatusCode::UNAUTHORIZED | StatusCode::SEE_OTHER | StatusCode::FOUND
        ),
        "{}",
        unauth_client_route.status()
    );
}

// ---------------------------------------------------------------------------
// Memory provider route profile scoping
// ---------------------------------------------------------------------------

struct ScopedOAuthFlow {
    calls: Mutex<Vec<(String, PathBuf)>>,
}

impl MemoryProviderOAuthFlow for ScopedOAuthFlow {
    fn status(&self, profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError> {
        self.calls
            .lock()
            .unwrap()
            .push((format!("status:{provider}"), profile.to_path_buf()));
        Ok(json!({"status": "idle", "provider": provider}))
    }

    fn start(&self, profile: &Path, provider: &str) -> Result<Value, MemoryOAuthFlowError> {
        self.calls
            .lock()
            .unwrap()
            .push((format!("start:{provider}"), profile.to_path_buf()));
        Ok(
            json!({"status": "pending", "provider": provider, "auth_url": "https://loopback.example"}),
        )
    }
}

#[tokio::test]
async fn dashboard_memory_routes_scope_siblings_for_status_reset_config_and_oauth() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(&state_root, "worker", "model:\n  default: w\n");
    std::fs::write(root.join("config.yaml"), "model:\n  default: r\n").unwrap();
    std::fs::create_dir_all(root.join("memories")).unwrap();
    std::fs::create_dir_all(worker.join("memories")).unwrap();
    std::fs::write(root.join("memories/MEMORY.md"), b"root").unwrap();
    std::fs::write(worker.join("memories/MEMORY.md"), b"worker!").unwrap();
    let dash = dashboard(None);
    let flow = Arc::new(ScopedOAuthFlow {
        calls: Mutex::new(Vec::new()),
    });
    dash.set_memory_oauth_driver(Arc::clone(&flow) as Arc<dyn MemoryProviderOAuthFlow>);
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let root_status: Value = client
        .get(format!("{base}/api/memory"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(root_status["builtin_files"]["memory"], json!(4));
    let worker_status: Value = client
        .get(format!("{base}/api/memory?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(worker_status["builtin_files"]["memory"], json!(7));
    let missing = client
        .get(format!("{base}/api/memory?profile=ghost"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    let status: Value = client
        .get(format!(
            "{base}/api/memory/providers/ownprov/oauth/status?profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["status"], json!("idle"));
    let started: Value = client
        .post(format!(
            "{base}/api/memory/providers/ownprov/oauth/start?profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(started["status"], json!("pending"));
    let calls = flow.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0, "status:ownprov");
    assert_eq!(calls[1].0, "start:ownprov");
    let worker_canonical = worker.canonicalize().unwrap();
    assert_eq!(calls[0].1.canonicalize().unwrap(), worker_canonical);
    assert_eq!(calls[1].1.canonicalize().unwrap(), worker_canonical);
    let bad_profile = client
        .post(format!(
            "{base}/api/memory/providers/ownprov/oauth/start?profile=ghost"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_profile.status(), StatusCode::NOT_FOUND);
    assert_eq!(flow.calls.lock().unwrap().len(), 2);

    // Reset with ?profile=worker deletes only the sibling's memory file.
    let reset: Value = client
        .post(format!("{base}/api/memory/reset?profile=worker"))
        .json(&json!({"target": "memory"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reset["deleted"], json!(["MEMORY.md"]));
    assert!(!worker.join("memories/MEMORY.md").exists());
    assert!(root.join("memories/MEMORY.md").exists());

    // Declared config surface accepts profile scope on read/write routes.
    std::fs::create_dir_all(worker.join("plugins/legacy")).unwrap();
    assert_eq!(
        client
            .get(format!(
                "{base}/api/memory/providers/legacy/config?surface=declared&profile=ghost"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

// ---------------------------------------------------------------------------
// Profile describe-auto seam and export extra_files
// ---------------------------------------------------------------------------

struct FakeDescriber {
    calls: Mutex<Vec<(String, bool)>>,
    reply: ProfileDescribeOutcome,
}

impl ProfileDescriber for FakeDescriber {
    fn describe(
        &self,
        profile_name: &str,
        _profile_dir: &Path,
        overwrite: bool,
    ) -> ProfileDescribeOutcome {
        self.calls
            .lock()
            .unwrap()
            .push((profile_name.to_owned(), overwrite));
        self.reply.clone()
    }
}

#[tokio::test]
async fn dashboard_profile_describe_auto_seam_and_export_extra_files() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(&state_root, "worker", "model:\n  default: w\n");
    std::fs::write(
        worker.join("profile.yaml"),
        "description: Hand-authored role\ndescription_auto: false\n",
    )
    .unwrap();
    let dash = dashboard(None);
    let describer = Arc::new(FakeDescriber {
        calls: Mutex::new(Vec::new()),
        reply: ProfileDescribeOutcome::Described("Generated role".to_owned()),
    });
    dash.set_profile_describer(Arc::clone(&describer) as Arc<dyn ProfileDescriber>);
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // A user-authored description is preserved unless overwrite is requested.
    let preserved: Value = client
        .post(format!("{base}/api/profiles/worker/describe-auto"))
        .json(&json!({"overwrite": false}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preserved["ok"], json!(false));
    assert!(
        preserved["reason"]
            .as_str()
            .unwrap()
            .contains("user-authored description"),
        "{preserved}"
    );
    assert!(describer.calls.lock().unwrap().is_empty());

    let described: Value = client
        .post(format!("{base}/api/profiles/worker/describe-auto"))
        .json(&json!({"overwrite": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(described["ok"], json!(true));
    assert_eq!(described["description"], json!("Generated role"));
    assert_eq!(described["description_auto"], json!(true));
    assert_eq!(
        describer.calls.lock().unwrap().clone(),
        vec![("worker".to_owned(), true)]
    );
    let meta = std::fs::read_to_string(worker.join("profile.yaml")).unwrap();
    assert!(meta.contains("description: Generated role"), "{meta}");
    assert!(meta.contains("description_auto: true"), "{meta}");

    // Failure outcomes leave metadata untouched.
    let failing = Arc::new(FakeDescriber {
        calls: Mutex::new(Vec::new()),
        reply: ProfileDescribeOutcome::Failed("LLM error: Timeout".to_owned()),
    });
    let dash = dashboard(None);
    dash.set_profile_describer(Arc::clone(&failing) as Arc<dyn ProfileDescriber>);
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base_fail, _server_fail) = spawn_gateway(state).await;
    let failed: Value = client
        .post(format!("{base_fail}/api/profiles/worker/describe-auto"))
        .json(&json!({"overwrite": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(failed["ok"], json!(false));
    assert_eq!(failed["reason"], json!("LLM error: Timeout"));
    assert_eq!(failed["description_auto"], json!(false));
    assert!(
        std::fs::read_to_string(worker.join("profile.yaml"))
            .unwrap()
            .contains("description: Generated role")
    );

    // Export accepts extra_files, redacts text secrets, and import reproduces them.
    let out_dir = tempfile::tempdir().unwrap();
    let archive = out_dir.path().join("worker-export");
    let exported: Value = client
        .post(format!("{base}/api/profiles/worker/export"))
        .json(&json!({
            "output": archive.display().to_string(),
            "extra_files": {
                "notes/extra.md": "token sk-ant-api03-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "plain.txt": "hello extra"
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(exported["ok"], json!(true));
    let archive_path = PathBuf::from(exported["archive"].as_str().unwrap());
    assert!(archive_path.is_file());
    let imported: Value = client
        .post(format!("{base}/api/profiles/import"))
        .json(&json!({"archive": archive_path.display().to_string(), "name": "imported"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(imported["ok"], json!(true));
    let imported_dir = state_root.join("profiles/imported");
    assert_eq!(
        std::fs::read_to_string(imported_dir.join("plain.txt")).unwrap(),
        "hello extra"
    );
    let extra = std::fs::read_to_string(imported_dir.join("notes/extra.md")).unwrap();
    assert!(extra.contains("token "), "{extra}");
    assert!(!extra.contains("sk-ant-api03"), "{extra}");

    let traversal = client
        .post(format!("{base}/api/profiles/worker/export"))
        .json(&json!({
            "output": out_dir.path().join("bad").display().to_string(),
            "extra_files": {"../escape.txt": "nope"}
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(traversal.status(), StatusCode::BAD_REQUEST);
    let non_string = client
        .post(format!("{base}/api/profiles/worker/export"))
        .json(&json!({"extra_files": {"a.txt": 1}}))
        .send()
        .await
        .unwrap();
    assert_eq!(non_string.status(), StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------------------
// Cron live cancel + run history reconciliation
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dashboard_cron_cancel_claims_and_run_history_reconciles_outputs_and_sessions() {
    let (_dir, root) = test_root();
    std::fs::write(root.join("config.yaml"), "model:\n  default: m\n").unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let job: Value = client
        .post(format!("{base}/api/cron/jobs"))
        .json(&json!({"name": "run-history", "schedule": "every 1h", "prompt": "work"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let job_id = job["id"].as_str().unwrap().to_owned();

    // Seed a durable in-flight claim using the real SqliteCronClaims schema.
    let claims = hermes_sqlite::SqliteCronClaims::open(root.clone())
        .await
        .unwrap();
    let claim = claims
        .try_claim_at(&job_id, "2026-01-01T00:00:00Z", 1_700_000_000)
        .await
        .unwrap()
        .unwrap();
    let cancelled: Value = client
        .post(format!("{base}/api/cron/jobs/{job_id}/cancel"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancelled["success"], json!(true));
    assert_eq!(cancelled["cancelled"], json!(true));
    assert_eq!(
        cancelled["execution_id"],
        json!(format!("cron-{}", claim.token))
    );
    assert_eq!(cancelled["job_id"], json!(job_id));
    assert!(
        cancelled["detail"]
            .as_str()
            .unwrap()
            .contains("Cancel requested")
    );
    let again: Value = client
        .post(format!("{base}/api/cron/jobs/{job_id}/cancel"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(again["cancelled"], json!(false));

    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    let outcome: String = connection
        .query_row(
            "SELECT outcome FROM cron_outcomes WHERE job_id = ?1 AND occurrence = '2026-01-01T00:00:00Z'",
            params![job_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(outcome, "cancelled");
    let reason: String = connection
        .query_row(
            "SELECT reason FROM cron_cancellations WHERE job_id = ?1 AND occurrence = '2026-01-01T00:00:00Z'",
            params![job_id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(reason, "cancelled on request (Stop)");
    drop(connection);

    // Output docs + cron session rows are reconciled into /runs alongside ledger rows.
    let output_dir = root.join("cron/output").join(&job_id);
    std::fs::create_dir_all(&output_dir).unwrap();
    std::fs::write(
        output_dir.join("2025-12-31_23-59-59.md"),
        "script completed\nwith a result",
    )
    .unwrap();
    let session_id = format!("cron_{job_id}_1700000001");
    seed_cron_session(&root, &session_id).await;

    let runs: Value = client
        .get(format!("{base}/api/cron/jobs/{job_id}/runs?limit=10"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let rows = runs["runs"].as_array().unwrap();
    let doc = rows
        .iter()
        .find(|row| row["source"] == "cron_output")
        .expect("output doc row");
    assert_eq!(doc["preview"], json!("script completed with a result"));
    assert!(doc["id"].as_str().unwrap().starts_with("cron_output:"));
    let session = rows
        .iter()
        .find(|row| row["source"] == "cron")
        .expect("cron session row");
    assert_eq!(session["id"], json!(session_id));
    assert_eq!(session["input_tokens"], json!(12));
    assert_eq!(session["output_tokens"], json!(7));
    assert_eq!(session["model"], json!("cron-model"));
    assert_eq!(session["cron_job_id"], json!(job_id));
    // The cancelled claim/outcome is still represented (folded or as a ledger row).
    assert!(rows.len() >= 3, "{rows:?}");
}

// ---------------------------------------------------------------------------
// Media model catalogs
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dashboard_toolset_media_model_catalog_select_and_scope() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(&state_root, "worker", "video_gen:\n  provider: xai\n");
    std::fs::write(
        root.join("config.yaml"),
        "image_gen:\n  provider: fal\n  model: fal-ai/flux-2-pro\n",
    )
    .unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let models: Value = client
        .get(format!("{base}/api/tools/toolsets/image_gen/models"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(models["has_models"], json!(true));
    assert_eq!(models["provider"], json!("FAL.ai"));
    assert_eq!(models["plugin"], json!("fal"));
    assert_eq!(models["current"], json!("fal-ai/flux-2-pro"));
    assert_eq!(models["default"], json!("fal-ai/flux-2/klein/9b"));
    let rows = models["models"].as_array().unwrap();
    assert_eq!(rows.len(), 11);
    assert!(rows.iter().any(|row| row["id"] == "fal-ai/flux-2/klein/9b"));
    assert!(rows.iter().all(|row| row["display"].is_string()));

    let openai: Value = client
        .get(format!(
            "{base}/api/tools/toolsets/image_gen/models?provider=OpenAI"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(openai["plugin"], json!("openai"));
    assert!(
        openai["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "gpt-image-2-medium")
    );
    let krea_config: Value = client
        .get(format!("{base}/api/tools/toolsets/image_gen/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        krea_config["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "Krea")
    );

    let bad_model = client
        .put(format!("{base}/api/tools/toolsets/image_gen/model"))
        .json(&json!({"model": "not-a-model"}))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_model.status(), StatusCode::BAD_REQUEST);
    let selected: Value = client
        .put(format!("{base}/api/tools/toolsets/image_gen/model"))
        .json(&json!({"model": "gpt-image-2-high", "provider": "OpenAI"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(selected["ok"], json!(true));
    assert_eq!(selected["plugin"], json!("openai"));
    assert_eq!(selected["model"], json!("gpt-image-2-high"));
    let raw = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(raw.contains("model: gpt-image-2-high"), "{raw}");
    assert!(raw.contains("provider: fal"), "{raw}");

    // Sibling profile scope picks that profile's active provider and writes only there.
    let worker_models: Value = client
        .get(format!(
            "{base}/api/tools/toolsets/video_gen/models?profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(worker_models["provider"], json!("xAI Grok Imagine"));
    assert_eq!(worker_models["plugin"], json!("xai"));
    assert_eq!(worker_models["default"], json!("grok-imagine-video"));
    let worker_selected: Value = client
        .put(format!(
            "{base}/api/tools/toolsets/video_gen/model?profile=worker"
        ))
        .json(&json!({"model": "grok-imagine-video-1.5"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(worker_selected["plugin"], json!("xai"));
    let worker_raw = std::fs::read_to_string(worker.join("config.yaml")).unwrap();
    assert!(
        worker_raw.contains("model: grok-imagine-video-1.5"),
        "{worker_raw}"
    );
    assert!(!raw.contains("grok-imagine-video-1.5"));

    let no_catalog = client
        .put(format!("{base}/api/tools/toolsets/web/model"))
        .json(&json!({"model": "anything"}))
        .send()
        .await
        .unwrap();
    assert_eq!(no_catalog.status(), StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------------------
// Model / custom-endpoint profile scoping
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dashboard_model_and_custom_endpoint_routes_scope_profile() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(
        &state_root,
        "worker",
        "model:\n  default: worker-model\n  provider: worker-ep\n",
    );
    std::fs::write(root.join("config.yaml"), "model:\n  default: root-model\n").unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let worker_info: Value = client
        .get(format!("{base}/api/model/info?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(worker_info["model"], json!("worker-model"));
    let root_info: Value = client
        .get(format!("{base}/api/model/info"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(root_info["model"], json!("root-model"));
    assert_eq!(
        client
            .get(format!("{base}/api/model/info?profile=ghost"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    let aux: Value = client
        .get(format!("{base}/api/model/auxiliary?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(aux["main"]["model"], json!("worker-model"));
    let moa: Value = client
        .get(format!("{base}/api/model/moa?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(moa.get("presets").is_some() || moa.get("reference_models").is_some());

    let description = client
        .post(format!(
            "{base}/api/providers/custom-endpoints?profile=worker"
        ))
        .json(&json!({
            "id": "worker-ep",
            "name": "worker-ep",
            "base_url": "http://127.0.0.1:9/v1",
            "model": "worker-model"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(description.status(), StatusCode::OK);
    let listed: Value = client
        .get(format!(
            "{base}/api/providers/custom-endpoints?profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        listed["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "worker-ep")
    );
    let root_listed: Value = client
        .get(format!("{base}/api/providers/custom-endpoints"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !root_listed["endpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "worker-ep")
    );
    assert!(
        std::fs::read_to_string(worker.join("config.yaml"))
            .unwrap()
            .contains("worker-ep")
    );
    assert!(
        !std::fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("worker-ep")
    );

    let selected: Value = client
        .post(format!("{base}/api/model/set?profile=worker"))
        .json(&json!({"scope": "main", "provider": "worker-ep", "model": "worker-model"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(selected["ok"], json!(true));
    assert!(
        std::fs::read_to_string(worker.join("config.yaml"))
            .unwrap()
            .contains("worker-model")
    );
    assert!(
        std::fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("root-model")
    );

    let deleted: Value = client
        .delete(format!(
            "{base}/api/providers/custom-endpoints/worker-ep?profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(deleted["ok"], json!(true));
    assert!(
        !std::fs::read_to_string(worker.join("config.yaml"))
            .unwrap()
            .contains("worker-ep")
    );
}
