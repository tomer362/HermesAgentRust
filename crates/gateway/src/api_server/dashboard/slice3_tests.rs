//! Deterministic loopback tests for dashboard remaining-routers slice 3: gateway lifecycle and
//! drain marker, idle/retirement lifecycle routes, ops import/import-upload, profile open-terminal
//! and transcript PR scan, safe fs download/media, dashboard plugin auto-update/provider config,
//! and computer-use permission grant. All seams are fakes; no network or sleeps.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use base64::Engine;
use hermes_contracts::{Message, SessionId};
use hermes_runtime::Session;
use hermes_sqlite::SqliteSession;
use rusqlite::params;
use serde_json::{Value, json};

use super::browser_admin::{ComputerUseGrantLauncher, ComputerUseGrantOutcome};
use super::gateway_control_admin::{GatewayActionLauncher, GatewayActionOutcome};
use super::health_admin::{LifecycleController, RetirementFence};
use super::import_admin::{ImportRunner, ImportStartError};
use super::profiles_extras::{ProfileTerminalLauncher, ProfileTerminalOutcome};
use super::tests::{
    ScriptedRunner, TOKEN, dashboard, no_redirect_client, spawn_gateway, test_root, test_state,
};
use super::webhooks::{GatewayRestartLauncher, GatewayRestartOutcome};

const EMPTY_ZIP: &[u8] = &[
    b'P', b'K', 5, 6, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
];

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

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn create_sibling_profile(state_root: &Path, name: &str, config: &str) -> PathBuf {
    let dir = state_root.join("profiles").join(name);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("config.yaml"), config).unwrap();
    dir
}

async fn seed_session_messages(root: &Path, session_id: &str, messages: &[Message]) {
    let id: SessionId = session_id.parse().unwrap();
    {
        let mut session = SqliteSession::open(root.to_path_buf(), id, false)
            .await
            .unwrap();
        session.append(messages).await.unwrap();
    }
    let connection = rusqlite::Connection::open(root.join("sessions.sqlite3")).unwrap();
    let now = now_secs();
    connection
        .execute(
            "UPDATE session_metadata SET source = 'tui', started_at = ?1, ended_at = ?1 + 10, \
             message_count = (SELECT COUNT(*) FROM messages WHERE session_id = ?2) \
             WHERE session_id = ?2",
            params![now - 60.0, session_id],
        )
        .unwrap();
}

type GatewayActionCalls = Arc<Mutex<Vec<(Option<String>, String, bool)>>>;
type ImportCalls = Arc<Mutex<Vec<(PathBuf, String, PathBuf, bool, bool)>>>;

struct FakeGatewayActions {
    calls: GatewayActionCalls,
    outcome: GatewayActionOutcome,
}

impl GatewayActionLauncher for FakeGatewayActions {
    fn run(&self, profile: Option<&str>, action: &str, interrupt: bool) -> GatewayActionOutcome {
        self.calls
            .lock()
            .unwrap()
            .push((profile.map(str::to_owned), action.to_owned(), interrupt));
        self.outcome.clone()
    }
}

struct FakeRestart {
    calls: Arc<Mutex<Vec<Option<String>>>>,
}

impl GatewayRestartLauncher for FakeRestart {
    fn restart(&self, profile: Option<&str>) -> GatewayRestartOutcome {
        self.calls.lock().unwrap().push(profile.map(str::to_owned));
        GatewayRestartOutcome {
            started: true,
            pid: Some(5151),
            action: "gateway-restart".to_owned(),
            error: None,
            busy: false,
        }
    }
}

struct FakeLifecycle {
    idle: bool,
    fence: RetirementFence,
}

impl LifecycleController for FakeLifecycle {
    fn gateway_owned(&self) -> bool {
        false
    }

    fn idle_proof(&self) -> Value {
        json!({
            "idle": self.idle,
            "reason": if self.idle { Value::Null } else { json!("turn_in_flight") },
        })
    }

    fn prepare(&self) -> Value {
        self.fence.prepare(Some(self.idle))
    }

    fn commit(&self, token: &str) -> Value {
        self.fence.commit(token)
    }

    fn cancel(&self, token: &str) -> Value {
        self.fence.cancel(token)
    }
}

struct FakeImport {
    calls: ImportCalls,
}

impl ImportRunner for FakeImport {
    fn start(
        &self,
        profile_root: &Path,
        profile_name: &str,
        archive: &Path,
        force: bool,
        keep_host: bool,
    ) -> Result<Option<u32>, ImportStartError> {
        self.calls.lock().unwrap().push((
            profile_root.to_path_buf(),
            profile_name.to_owned(),
            archive.to_path_buf(),
            force,
            keep_host,
        ));
        Ok(Some(4242))
    }
}

struct FakeTerminal {
    calls: Arc<Mutex<Vec<(String, String)>>>,
}

impl ProfileTerminalLauncher for FakeTerminal {
    fn open(&self, profile_name: &str, command: &str) -> ProfileTerminalOutcome {
        self.calls
            .lock()
            .unwrap()
            .push((profile_name.to_owned(), command.to_owned()));
        ProfileTerminalOutcome::Started(Some(9001))
    }
}

struct FakeComputerUseGrant {
    calls: Arc<Mutex<Vec<Option<String>>>>,
}

impl ComputerUseGrantLauncher for FakeComputerUseGrant {
    fn request(&self, profile: Option<&str>) -> ComputerUseGrantOutcome {
        self.calls.lock().unwrap().push(profile.map(str::to_owned));
        ComputerUseGrantOutcome {
            started: true,
            pid: Some(8888),
            error: None,
        }
    }
}

fn multipart_upload(boundary: &str, filename: &str, data: &[u8], force: Option<&str>) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: application/zip\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend(data);
    body.extend(b"\r\n");
    if let Some(force) = force {
        body.extend(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"force\"\r\n\r\n{force}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend(format!("--{boundary}--\r\n").as_bytes());
    body
}

// ---- Gateway lifecycle + drain -------------------------------------------

#[tokio::test]
async fn dashboard_gateway_lifecycle_and_drain_controls() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(&state_root, "worker", "{}\n");
    let action_calls = Arc::new(Mutex::new(Vec::new()));
    let restart_calls = Arc::new(Mutex::new(Vec::new()));
    let dash = dashboard(None);
    dash.set_gateway_action_launcher(Arc::new(FakeGatewayActions {
        calls: Arc::clone(&action_calls),
        outcome: GatewayActionOutcome {
            started: true,
            pid: Some(4321),
            error: None,
            refusal: None,
            busy: false,
        },
    }));
    dash.set_gateway_restart_launcher(Arc::new(FakeRestart {
        calls: Arc::clone(&restart_calls),
    }));
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    assert_eq!(
        anonymous
            .post(format!("{base}/api/gateway/start"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let started: Value = client
        .post(format!("{base}/api/gateway/start"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(started["ok"], json!(true));
    assert_eq!(started["pid"], json!(4321));
    assert_eq!(started["name"], json!("gateway-start"));
    assert_eq!(
        client
            .post(format!("{base}/api/gateway/start?profile=ghost"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let scoped: Value = client
        .post(format!(
            "{base}/api/gateway/stop?profile=worker&interrupt=true"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(scoped["name"], json!("gateway-stop"));
    let restarted: Value = client
        .post(format!("{base}/api/gateway/restart?profile=worker"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(restarted["pid"], json!(5151));
    assert_eq!(restarted["name"], json!("gateway-restart"));
    {
        let calls = action_calls.lock().unwrap();
        assert_eq!(
            calls.as_slice(),
            &[
                (None, "start".to_owned(), false),
                (Some("worker".to_owned()), "stop".to_owned(), true),
            ]
        );
    }
    assert_eq!(
        restart_calls.lock().unwrap().as_slice(),
        &[Some("worker".to_owned())]
    );

    // Drain marker begin/cancel and bad action.
    assert_eq!(
        client
            .post(format!("{base}/api/gateway/drain"))
            .json(&json!({"action": "explode"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let drain: Value = client
        .post(format!("{base}/api/gateway/drain"))
        .json(&json!({"action": "drain", "suppress_notification": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(drain["ok"], json!(true));
    assert_eq!(drain["draining"], json!(true));
    assert_eq!(drain["suppress_notification"], json!(true));
    assert!(drain["requested_at"].as_str().is_some());
    let marker = root.join(".drain_request.json");
    let stored: Value = serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
    assert_eq!(stored["action"], json!("drain"));
    assert_eq!(stored["principal"], json!("dashboard"));
    assert_eq!(stored["suppress_notification"], json!(true));
    assert!(stored["epoch"].is_string());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&marker).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    let cancel: Value = client
        .post(format!("{base}/api/gateway/drain"))
        .json(&json!({"action": "cancel"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancel["was_draining"], json!(true));
    assert!(!marker.exists());
    let cancel_again: Value = client
        .post(format!("{base}/api/gateway/drain"))
        .json(&json!({"action": "cancel"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancel_again["was_draining"], json!(false));

    // Sibling-scoped drain writes that profile's marker only.
    let worker_drain = client
        .post(format!("{base}/api/gateway/drain?profile=worker"))
        .json(&json!({"action": "drain"}))
        .send()
        .await
        .unwrap();
    assert_eq!(worker_drain.status(), StatusCode::OK);
    assert!(worker.join(".drain_request.json").is_file());
    assert!(!root.join(".drain_request.json").exists());
    assert_eq!(
        client
            .post(format!("{base}/api/gateway/drain?profile=ghost"))
            .json(&json!({"action": "cancel"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

// ---- Idle proof + retirement fence ---------------------------------------

#[tokio::test]
async fn dashboard_health_idle_and_retirement_lifecycle_routes() {
    let (_dir, root) = test_root();
    let dash = dashboard(None);
    let state = test_state(&root, Arc::clone(&dash), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    assert_eq!(
        anonymous
            .get(format!("{base}/api/health/idle"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let idle: Value = client
        .get(format!("{base}/api/health/idle"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        idle,
        json!({"ok": true, "idle": false, "reason": "gateway_owns_lifecycle"})
    );
    // The gateway listener refuses retirement before parsing the body.
    for body in [
        b"not-json".as_slice(),
        br#"{"action":"prepare"}"#.as_slice(),
    ] {
        let response = client
            .post(format!("{base}/api/health/retirement"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(body.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.json::<Value>().await.unwrap(),
            json!({"ok": false, "idle": false, "reason": "gateway_owns_lifecycle"})
        );
    }

    dash.set_lifecycle_controller(Arc::new(FakeLifecycle {
        idle: true,
        fence: RetirementFence::new(),
    }));
    let idle: Value = client
        .get(format!("{base}/api/health/idle"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(idle, json!({"ok": true, "idle": true, "reason": null}));
    assert_eq!(
        client
            .post(format!("{base}/api/health/retirement"))
            .body("not-json".to_owned())
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(format!("{base}/api/health/retirement"))
            .json(&json!({"action": "explode"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(format!("{base}/api/health/retirement"))
            .json(&json!({"action": "commit"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let permit: Value = client
        .post(format!("{base}/api/health/retirement"))
        .json(&json!({"action": "prepare"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(permit["ok"], json!(true));
    let token = permit["token"].as_str().unwrap().to_owned();
    let cancelled: Value = client
        .post(format!("{base}/api/health/retirement"))
        .json(&json!({"action": "cancel", "token": token}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancelled, json!({"ok": true}));
    let permit: Value = client
        .post(format!("{base}/api/health/retirement"))
        .json(&json!({"action": "prepare"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let token = permit["token"].as_str().unwrap().to_owned();
    let wrong: Value = client
        .post(format!("{base}/api/health/retirement"))
        .json(&json!({"action": "commit", "token": "guessed"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(wrong, json!({"ok": false}));
    let committed: Value = client
        .post(format!("{base}/api/health/retirement"))
        .json(&json!({"action": "commit", "token": token}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(committed, json!({"ok": true}));
    let cancel_after: Value = client
        .post(format!("{base}/api/health/retirement"))
        .json(&json!({"action": "cancel", "token": token}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(cancel_after, json!({"ok": false}));
}

// ---- Ops import + import upload ------------------------------------------

#[tokio::test]
async fn dashboard_ops_import_and_import_upload_routes() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(&state_root, "worker", "{}\n");
    let dash = dashboard(None);
    let state = test_state(&root, Arc::clone(&dash), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    let archive = root.join("incoming.zip");
    std::fs::write(&archive, EMPTY_ZIP).unwrap();
    // Default seam refuses with 501.
    let refused = client
        .post(format!("{base}/api/ops/import"))
        .json(&json!({"archive": archive.display().to_string()}))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::NOT_IMPLEMENTED);
    assert_eq!(
        anonymous
            .post(format!("{base}/api/ops/import"))
            .json(&json!({"archive": archive.display().to_string()}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    // Default import-upload seam stages, then refuses 501 and cleans the staged archive.
    let boundary = "SLICE3BOUNDARY";
    let upload_body = multipart_upload(boundary, "my backup.zip", EMPTY_ZIP, Some("true"));
    let refused = client
        .post(format!("{base}/api/ops/import-upload"))
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(upload_body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::NOT_IMPLEMENTED);
    let backups = root.join("backups");
    let staged_entries: Vec<_> = std::fs::read_dir(&backups)
        .map(|read| read.flatten().collect())
        .unwrap_or_default();
    assert!(staged_entries.is_empty());

    let calls = Arc::new(Mutex::new(Vec::new()));
    dash.set_import_runner(Arc::new(FakeImport {
        calls: Arc::clone(&calls),
    }));
    assert_eq!(
        client
            .post(format!("{base}/api/ops/import"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(format!("{base}/api/ops/import"))
            .json(&json!({"archive": root.join("missing.zip").display().to_string()}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let imported: Value = client
        .post(format!("{base}/api/ops/import?profile=worker"))
        .json(&json!({
            "archive": archive.display().to_string(),
            "force": true,
            "keep_host": true
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(imported["ok"], json!(true));
    assert_eq!(imported["pid"], json!(4242));
    assert_eq!(imported["name"], json!("import"));
    assert_eq!(imported["force"], json!(true));
    assert_eq!(imported["keep_host"], json!(true));
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, worker.canonicalize().unwrap());
        assert_eq!(calls[0].1, "worker");
        assert_eq!(calls[0].2, archive.canonicalize().unwrap());
        assert!(calls[0].3);
        assert!(calls[0].4);
    }

    let uploaded: Value = client
        .post(format!("{base}/api/ops/import-upload"))
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(upload_body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(uploaded["ok"], json!(true));
    assert_eq!(uploaded["pid"], json!(4242));
    assert_eq!(uploaded["uploaded_bytes"], json!(EMPTY_ZIP.len()));
    assert_eq!(uploaded["force"], json!(true));
    let staged = PathBuf::from(uploaded["archive"].as_str().unwrap());
    assert!(staged.is_file());
    let name = staged.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("dashboard-import-"), "{name}");
    assert!(name.ends_with("-my-backup.zip"), "{name}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&staged).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    assert_eq!(calls.lock().unwrap().last().unwrap().2, staged);

    let bad_body = multipart_upload(boundary, "bad.zip", b"not a zip", None);
    let bad = client
        .post(format!("{base}/api/ops/import-upload"))
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(bad_body)
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        bad.json::<Value>().await.unwrap()["detail"],
        json!("Uploaded archive is not a valid zip file")
    );
    let after_bad: Vec<_> = std::fs::read_dir(&backups).unwrap().flatten().collect();
    assert_eq!(after_bad.len(), 1);
    // Reject non-multipart / missing file part.
    assert_eq!(
        client
            .post(format!("{base}/api/ops/import-upload"))
            .header(header::CONTENT_TYPE, "application/json")
            .body("{}")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
}

// ---- Profile open-terminal + PR transcript scan --------------------------

#[tokio::test]
async fn dashboard_profile_open_terminal_and_session_pr_scan() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(&state_root, "worker", "{}\n");
    let dash = dashboard(None);
    let state = test_state(&root, Arc::clone(&dash), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    // Default seam refuses 501; injected seam reports success/command.
    let refused = client
        .post(format!("{base}/api/profiles/worker/open-terminal"))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::NOT_IMPLEMENTED);
    let calls = Arc::new(Mutex::new(Vec::new()));
    dash.set_profile_terminal_launcher(Arc::new(FakeTerminal {
        calls: Arc::clone(&calls),
    }));
    let opened: Value = client
        .post(format!("{base}/api/profiles/worker/open-terminal"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(opened, json!({"ok": true, "command": "worker setup"}));
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[("worker".to_owned(), "worker setup".to_owned())]
    );
    assert_eq!(
        client
            .post(format!("{base}/api/profiles/ghost/open-terminal"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        no_redirect_client()
            .post(format!("{base}/api/profiles/worker/open-terminal"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );

    // PR transcript scan: tool output whole-PR URL only, oldest-first so later wins.
    let pr =
        |number: u32| format!("{{\"output\":\"https://github.com/acme/widgets/pull/{number}\"}}");
    seed_session_messages(
        &root,
        "tester-pr",
        &[
            Message::Tool {
                tool_call_id: "call-1".to_owned(),
                content: pr(41),
                effect_disposition: None,
            },
            Message::Assistant {
                content: pr(99),
                reasoning: Vec::new(),
            },
            Message::Tool {
                tool_call_id: "call-2".to_owned(),
                content: pr(42),
                effect_disposition: None,
            },
        ],
    )
    .await;
    seed_session_messages(
        &worker,
        "worker-pr",
        &[
            Message::Tool {
                tool_call_id: "call-3".to_owned(),
                content: "{\"output\":\"https://github.com/acme/widgets/pull/7\"}".to_owned(),
                effect_disposition: None,
            },
            Message::Tool {
                tool_call_id: "call-4".to_owned(),
                content: "{\"output\":\"see https://github.com/acme/widgets/pull/8 in prose\"}"
                    .to_owned(),
                effect_disposition: None,
            },
        ],
    )
    .await;
    let scanned: Value = client
        .post(format!("{base}/api/profiles/sessions/pull-requests"))
        .json(&json!({"ids": ["tester-pr", "worker-pr", "tester-pr", "missing"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        scanned["scanned"],
        json!(["tester-pr", "worker-pr", "missing"])
    );
    assert_eq!(
        scanned["pull_requests"]["tester-pr"],
        json!({"number": 42, "url": "https://github.com/acme/widgets/pull/42"})
    );
    assert_eq!(
        scanned["pull_requests"]["worker-pr"],
        json!({"number": 7, "url": "https://github.com/acme/widgets/pull/7"})
    );
    let scoped: Value = client
        .post(format!(
            "{base}/api/profiles/sessions/pull-requests?profile=worker"
        ))
        .json(&json!({"ids": ["tester-pr", "worker-pr"]}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(scoped["pull_requests"].get("tester-pr").is_none());
    assert_eq!(scoped["pull_requests"]["worker-pr"]["number"], json!(7));
    let empty: Value = client
        .post(format!("{base}/api/profiles/sessions/pull-requests"))
        .json(&json!({"ids": []}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(empty, json!({"pull_requests": {}, "scanned": []}));
    assert_eq!(
        client
            .post(format!(
                "{base}/api/profiles/sessions/pull-requests?profile=ghost"
            ))
            .json(&json!({"ids": ["tester-pr"]}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(format!("{base}/api/profiles/sessions/pull-requests"))
            .json(&json!({"ids": [1, 2]}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
}

// ---- Safe fs download + media --------------------------------------------

#[tokio::test]
async fn dashboard_fs_download_and_media_routes() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(&state_root, "worker", "{}\n");
    let root_work = state_root.join("root-work");
    let worker_work = state_root.join("worker-work");
    std::fs::create_dir_all(&root_work).unwrap();
    std::fs::create_dir_all(&worker_work).unwrap();
    std::fs::write(
        root.join("config.yaml"),
        format!("terminal:\n  cwd: {}\n", root_work.display()),
    )
    .unwrap();
    std::fs::write(
        worker.join("config.yaml"),
        format!("terminal:\n  cwd: {}\n", worker_work.display()),
    )
    .unwrap();
    std::fs::write(root_work.join("note.txt"), "root file\n").unwrap();
    std::fs::write(worker_work.join("note.txt"), "worker file\n").unwrap();
    std::fs::write(root_work.join(".env"), "SECRET=hidden\n").unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let response = client
        .get(format!("{base}/api/fs/download?path=note.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .unwrap()
            .to_str()
            .unwrap(),
        "attachment; filename*=UTF-8''note.txt"
    );
    assert_eq!(
        response.headers().get(header::CONTENT_LENGTH).unwrap(),
        "10"
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"root file\n");
    let worker_bytes = client
        .get(format!(
            "{base}/api/fs/download?path=note.txt&profile=worker"
        ))
        .send()
        .await
        .unwrap()
        .bytes()
        .await
        .unwrap();
    assert_eq!(worker_bytes.as_ref(), b"worker file\n");
    let head = client
        .head(format!("{base}/api/fs/download?path=note.txt"))
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers().get(header::CONTENT_LENGTH).unwrap(), "10");
    assert!(head.bytes().await.unwrap().is_empty());
    assert_eq!(
        client
            .get(format!("{base}/api/fs/download?path=.env"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .get(format!("{base}/api/fs/download?path=missing.txt"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .get(format!("{base}/api/fs/download"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .get(format!(
                "{base}/api/fs/download?path=note.txt&profile=ghost"
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    let images = root.join("images");
    std::fs::create_dir_all(&images).unwrap();
    let png = images.join("pic.png");
    std::fs::write(&png, b"\x89PNG\r\n\x1a\nfake").unwrap();
    let media: Value = client
        .get(format!(
            "{base}/api/media?path={}",
            png.display().to_string().replace(' ', "%20")
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let data_url = media["data_url"].as_str().unwrap();
    assert!(data_url.starts_with("data:image/png;base64,"), "{data_url}");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(data_url.split_once(',').unwrap().1)
            .unwrap(),
        b"\x89PNG\r\n\x1a\nfake"
    );
    let outside = root_work.join("outside.png");
    std::fs::write(&outside, b"\x89PNG\r\n\x1a\nfake").unwrap();
    assert_eq!(
        client
            .get(format!(
                "{base}/api/media?path={}",
                outside.display().to_string().replace(' ', "%20")
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    let not_image = images.join("note.txt");
    std::fs::write(&not_image, "nope").unwrap();
    assert_eq!(
        client
            .get(format!(
                "{base}/api/media?path={}",
                not_image.display().to_string().replace(' ', "%20")
            ))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    assert_eq!(
        client
            .get(format!("{base}/api/media?path=missing.png"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        no_redirect_client()
            .get(format!("{base}/api/media?path=missing.png"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

// ---- Plugin auto-update + plugin-providers -------------------------------

#[tokio::test]
async fn dashboard_plugin_auto_update_and_provider_config_routes() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    let worker = create_sibling_profile(&state_root, "worker", "# worker keep\n");
    std::fs::write(
        root.join("config.yaml"),
        "# root keep\nplugins:\n  auto_update_check_hours: 12\n",
    )
    .unwrap();
    let marker = root.join("plugin-update-checks").join("last-run");
    std::fs::create_dir_all(marker.parent().unwrap()).unwrap();
    std::fs::write(&marker, "stamp").unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    let state_json: Value = client
        .get(format!("{base}/api/dashboard/plugins/auto-update"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(state_json, json!({"auto_apply": false, "check_hours": 12}));
    let updated: Value = client
        .put(format!("{base}/api/dashboard/plugins/auto-update"))
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated, json!({"auto_apply": true, "check_hours": 12}));
    assert!(!marker.exists());
    let raw = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(raw.contains("# root keep"), "{raw}");
    assert!(raw.contains("auto_apply: true"), "{raw}");
    assert_eq!(
        client
            .put(format!("{base}/api/dashboard/plugins/auto-update"))
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let worker_state: Value = client
        .put(format!(
            "{base}/api/dashboard/plugins/auto-update?profile=worker"
        ))
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(worker_state["auto_apply"], json!(true));
    let worker_raw = std::fs::read_to_string(worker.join("config.yaml")).unwrap();
    assert!(worker_raw.contains("# worker keep"), "{worker_raw}");
    assert!(worker_raw.contains("auto_apply: true"), "{worker_raw}");
    std::fs::write(worker.join(".managed"), "apt\n").unwrap();
    let managed = client
        .put(format!(
            "{base}/api/dashboard/plugins/auto-update?profile=worker"
        ))
        .json(&json!({"enabled": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(managed.status(), StatusCode::BAD_REQUEST);
    assert!(
        managed.json::<Value>().await.unwrap()["detail"]
            .as_str()
            .unwrap()
            .contains("package manager")
    );
    std::fs::remove_file(worker.join(".managed")).unwrap();

    // plugin-providers writes context.engine / memory.provider under the write lock.
    let providers: Value = client
        .put(format!("{base}/api/dashboard/plugin-providers"))
        .json(&json!({"context_engine": "builtin"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(providers, json!({"ok": true}));
    let raw = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(raw.contains("# root keep"), "{raw}");
    assert!(raw.contains("engine: builtin"), "{raw}");
    assert_eq!(
        client
            .put(format!("{base}/api/dashboard/plugin-providers"))
            .json(&json!({"memory_provider": ""}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let config: Value = hermes_config::document::parse_document(
        &std::fs::read_to_string(root.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(config["context"]["engine"], json!("builtin"));
    assert_eq!(config["memory"]["provider"], json!(""));
    assert_eq!(
        client
            .put(format!("{base}/api/dashboard/plugin-providers"))
            .json(&json!({"memory_provider": "ghost"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let scoped: Value = client
        .put(format!(
            "{base}/api/dashboard/plugin-providers?profile=worker"
        ))
        .json(&json!({"context_engine": "compaction-v2"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(scoped, json!({"ok": true}));
    let worker_config: Value = hermes_config::document::parse_document(
        &std::fs::read_to_string(worker.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(worker_config["context"]["engine"], json!("compaction-v2"));
    let root_config: Value = hermes_config::document::parse_document(
        &std::fs::read_to_string(root.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert!(!root_config.to_string().contains("compaction-v2"));
    assert_eq!(
        no_redirect_client()
            .put(format!("{base}/api/dashboard/plugin-providers"))
            .json(&json!({"context_engine": "builtin"}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
}

// ---- Computer-use permission grant ---------------------------------------

#[tokio::test]
async fn dashboard_computer_use_permission_grant_route() {
    let (_dir, root) = test_root();
    let state_root = root.parent().unwrap().parent().unwrap().to_path_buf();
    create_sibling_profile(&state_root, "worker", "{}\n");
    let calls = Arc::new(Mutex::new(Vec::new()));
    let dash = dashboard(None);
    dash.set_computer_use_grant_launcher(Arc::new(FakeComputerUseGrant {
        calls: Arc::clone(&calls),
    }));
    let state = test_state(&root, dash, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = admin_client();

    assert_eq!(
        no_redirect_client()
            .post(format!("{base}/api/tools/computer-use/permissions/grant"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    if cfg!(target_os = "macos") {
        let granted: Value = client
            .post(format!(
                "{base}/api/tools/computer-use/permissions/grant?profile=worker"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(granted["ok"], json!(true));
        assert_eq!(granted["pid"], json!(8888));
        assert_eq!(granted["name"], json!("computer-use-grant"));
        assert_eq!(granted["profile"], json!("worker"));
        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[Some("worker".to_owned())]
        );
        assert_eq!(
            client
                .post(format!(
                    "{base}/api/tools/computer-use/permissions/grant?profile=ghost"
                ))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
    } else {
        assert_eq!(
            client
                .post(format!("{base}/api/tools/computer-use/permissions/grant"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
        assert!(calls.lock().unwrap().is_empty());
    }
}
