#![forbid(unsafe_code)]

//! Session-backed OAuth flow registry tests: loopback callback login, client-owned
//! callback relay (`start` → `poll` → `callback`), ownership checks, cancellation, replay
//! rejection and pending limits against a local fake authorization server.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hermes_tools::mcp::{
    FlowApprovalHandler, FlowApprovalOutcome, MemoryOAuthFlowStore, OAuthConfig, OAuthFlowRecord,
    OAuthFlowRegistry, OAuthFlowStore, TokenStorage, validate_client_redirect_uri,
};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct AuthState {
    base: Arc<Mutex<String>>,
    token_calls: Arc<AtomicUsize>,
}

async fn metadata(State(state): State<AuthState>) -> Json<Value> {
    let base = state.base.lock().unwrap().clone();
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"]
    }))
}

async fn register(Json(body): Json<Value>) -> Json<Value> {
    Json(json!({
        "client_id": "session-client",
        "redirect_uris": body["redirect_uris"],
        "grant_types": body["grant_types"],
        "response_types": body["response_types"],
        "token_endpoint_auth_method": "none"
    }))
}

async fn authorize() -> &'static str {
    "authorize"
}

async fn token(State(state): State<AuthState>, body: String) -> Response {
    let form = body
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .collect::<std::collections::HashMap<_, _>>();
    if form.get("grant_type").copied() != Some("authorization_code") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "unsupported_grant_type"})),
        )
            .into_response();
    }
    let Some(code) = form.get("code").copied().filter(|code| !code.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
            .into_response();
    };
    state.token_calls.fetch_add(1, Ordering::SeqCst);
    Json(json!({
        "access_token": format!("access-{code}"),
        "token_type": "Bearer",
        "refresh_token": format!("refresh-{code}"),
        "expires_in": 3600
    }))
    .into_response()
}

fn spawn_auth_server() -> String {
    let state = AuthState::default();
    let app = Router::new()
        .route("/.well-known/oauth-authorization-server", get(metadata))
        .route("/register", post(register))
        .route("/token", post(token))
        .route("/authorize", get(authorize))
        .with_state(state.clone());
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            *state.base.lock().unwrap() = base.clone();
            sender.send(base).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    receiver.recv().unwrap()
}

fn query_value(url: &str, key: &str) -> String {
    reqwest::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find_map(|(name, value)| (name == key).then(|| value.into_owned()))
        .unwrap_or_else(|| panic!("missing {key} in {url}"))
}

async fn wait_status(
    registry: &OAuthFlowRegistry,
    home: &std::path::Path,
    name: &str,
    session_id: &str,
    wanted: &str,
) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let poll = registry.poll_flow(home, name, session_id);
        let status = poll["status"].as_str().unwrap_or("");
        if status == wanted {
            return poll;
        }
        if status == "error" && wanted != "error" {
            panic!("flow errored while waiting for {wanted}: {poll}");
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {wanted}, last poll: {poll}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn client_callback_flow_relays_verifies_ownership_and_persists_tokens() {
    let base = spawn_auth_server();
    let home = tempfile::tempdir().unwrap();
    let other_home = tempfile::tempdir().unwrap();
    let registry = OAuthFlowRegistry::new();
    let oauth = OAuthConfig::default();

    let started = registry
        .start_flow(
            home.path(),
            "remote",
            &format!("{base}/mcp"),
            &oauth,
            Some("http://127.0.0.1:43210/callback"),
        )
        .await
        .unwrap();
    assert_eq!(started.flow, "pkce");
    assert!(
        started.auth_url.starts_with(&format!("{base}/authorize")),
        "{}",
        started.auth_url
    );
    let state = query_value(&started.auth_url, "state");
    assert_eq!(
        query_value(&started.auth_url, "redirect_uri"),
        "http://127.0.0.1:43210/callback"
    );
    let pending = registry.poll_flow(home.path(), "remote", &started.session_id);
    assert_eq!(pending["status"], json!("pending"));
    assert_eq!(pending["ok"], Value::Null);

    // Ownership checks reject wrong server and wrong profile without cancelling the flow.
    let wrong_server = registry.poll_flow(home.path(), "other", &started.session_id);
    assert_eq!(wrong_server["status"], json!("error"));
    assert!(
        wrong_server["error_message"]
            .as_str()
            .unwrap()
            .contains("server name mismatch"),
        "{wrong_server}"
    );
    let wrong_profile = registry.poll_flow(other_home.path(), "remote", &started.session_id);
    assert_eq!(wrong_profile["status"], json!("error"));
    assert!(
        wrong_profile["error_message"]
            .as_str()
            .unwrap()
            .contains("profile mismatch"),
        "{wrong_profile}"
    );
    assert_eq!(
        registry.deliver_callback_flow(
            other_home.path(),
            "remote",
            &started.session_id,
            Some("c"),
            Some(&state),
            None,
            None
        )["ok"],
        json!(false)
    );
    assert_eq!(
        registry.deliver_callback_flow(
            home.path(),
            "other",
            &started.session_id,
            Some("c"),
            Some(&state),
            None,
            None
        )["ok"],
        json!(false)
    );
    assert_eq!(
        registry.deliver_callback_flow(
            home.path(),
            "remote",
            &started.session_id,
            None,
            None,
            None,
            None
        )["ok"],
        json!(false)
    );
    assert_eq!(
        registry.cancel_flow(other_home.path(), "remote", &started.session_id)["ok"],
        json!(false)
    );

    let delivered = registry.deliver_callback_flow(
        home.path(),
        "remote",
        &started.session_id,
        Some("flow-code"),
        Some(&state),
        None,
        None,
    );
    assert_eq!(
        delivered,
        json!({"ok": true, "session_id": started.session_id})
    );
    let approved = wait_status(
        &registry,
        home.path(),
        "remote",
        &started.session_id,
        "approved",
    )
    .await;
    assert_eq!(approved["tokens_present"], json!(true));
    assert_eq!(approved["tools"], json!([]));
    let storage = TokenStorage::new("remote", Some(home.path()));
    let saved = storage.load_tokens().unwrap();
    assert_eq!(saved.access_token, "access-flow-code");
    assert_eq!(
        storage.load_client_info().unwrap()["client_id"],
        json!("session-client")
    );

    // Replay delivery is rejected, and cancelling an approved flow never revokes tokens.
    let replay = registry.deliver_callback_flow(
        home.path(),
        "remote",
        &started.session_id,
        Some("flow-code"),
        Some(&state),
        None,
        None,
    );
    assert_eq!(replay["ok"], json!(false));
    let cancelled = registry.cancel_flow(home.path(), "remote", &started.session_id);
    assert_eq!(cancelled, json!({"ok": true, "status": "approved"}));
    assert!(storage.has_cached_tokens());
}

#[tokio::test]
async fn loopback_flow_completes_and_cancel_is_scoped_and_releases_slot() {
    let base = spawn_auth_server();
    let home = tempfile::tempdir().unwrap();
    let other_home = tempfile::tempdir().unwrap();
    let registry = OAuthFlowRegistry::new();
    let oauth = OAuthConfig::default();

    // Server-hosted loopback listener: drive the real callback request.
    let started = registry
        .start_flow(
            home.path(),
            "loopback",
            &format!("{base}/mcp"),
            &oauth,
            None,
        )
        .await
        .unwrap();
    let redirect_uri = query_value(&started.auth_url, "redirect_uri");
    let state = query_value(&started.auth_url, "state");
    assert!(
        redirect_uri.starts_with("http://127.0.0.1:"),
        "{redirect_uri}"
    );
    let response = reqwest::Client::new()
        .get(&redirect_uri)
        .query(&[("code", "loop-code"), ("state", state.as_str())])
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success());
    let approved = wait_status(
        &registry,
        home.path(),
        "loopback",
        &started.session_id,
        "approved",
    )
    .await;
    assert_eq!(approved["tokens_present"], json!(true));
    assert_eq!(
        TokenStorage::new("loopback", Some(home.path()))
            .load_tokens()
            .unwrap()
            .access_token,
        "access-loop-code"
    );

    // Cancellation requires profile ownership, wakes the flow and lets the server restart.
    let cancel_started = registry
        .start_flow(
            home.path(),
            "cancelme",
            &format!("{base}/mcp"),
            &oauth,
            Some("http://127.0.0.1:43211/callback"),
        )
        .await
        .unwrap();
    let wrong_profile =
        registry.cancel_flow(other_home.path(), "cancelme", &cancel_started.session_id);
    assert_eq!(wrong_profile["ok"], json!(false));
    assert_eq!(
        registry.poll_flow(home.path(), "cancelme", &cancel_started.session_id)["status"],
        json!("pending")
    );
    let cancelled = registry.cancel_flow(home.path(), "cancelme", &cancel_started.session_id);
    assert_eq!(cancelled["ok"], json!(true));
    assert_eq!(cancelled["status"], json!("error"));
    let after_cancel = registry.poll_flow(home.path(), "cancelme", &cancel_started.session_id);
    assert_eq!(after_cancel["status"], json!("error"));
    assert!(
        after_cancel["error_message"]
            .as_str()
            .unwrap()
            .contains("cancelled"),
        "{after_cancel}"
    );
    assert_eq!(
        registry.deliver_callback_flow(
            home.path(),
            "cancelme",
            &cancel_started.session_id,
            Some("late"),
            Some("state"),
            None,
            None
        )["ok"],
        json!(false)
    );
    // Slot is free again after cancellation.
    let retry = registry
        .start_flow(
            home.path(),
            "cancelme",
            &format!("{base}/mcp"),
            &oauth,
            Some("http://127.0.0.1:43211/callback"),
        )
        .await
        .unwrap();
    assert_eq!(
        registry.cancel_flow(home.path(), "cancelme", &retry.session_id)["ok"],
        json!(true)
    );

    // Duplicate pending name and pending cap fail cleanly.
    let limited = OAuthFlowRegistry::with_limits(900.0, 1);
    let first = limited
        .start_flow(
            home.path(),
            "one",
            &format!("{base}/mcp"),
            &oauth,
            Some("http://127.0.0.1:43212/callback"),
        )
        .await
        .unwrap();
    let duplicate = limited
        .start_flow(
            home.path(),
            "one",
            &format!("{base}/mcp"),
            &oauth,
            Some("http://127.0.0.1:43212/callback"),
        )
        .await
        .unwrap_err();
    assert!(duplicate.contains("already in progress"), "{duplicate}");
    let cap = limited
        .start_flow(
            home.path(),
            "two",
            &format!("{base}/mcp"),
            &oauth,
            Some("http://127.0.0.1:43213/callback"),
        )
        .await
        .unwrap_err();
    assert!(cap.contains("Too many"), "{cap}");
    assert_eq!(
        limited.cancel_flow(home.path(), "one", &first.session_id)["ok"],
        json!(true)
    );

    // Invalid redirect URIs and unsupported stdio-style config fail before registering.
    let error = registry
        .start_flow(
            home.path(),
            "badredir",
            &format!("{base}/mcp"),
            &oauth,
            Some("http://evil.example.com:43210/callback"),
        )
        .await
        .unwrap_err();
    assert!(error.contains("127.0.0.1"), "{error}");
    assert!(validate_client_redirect_uri("http://127.0.0.1:43210").is_ok());
}

#[tokio::test]
async fn failed_token_exchange_marks_flow_error_and_restores_state() {
    let base = spawn_auth_server();
    let home = tempfile::tempdir().unwrap();
    let registry = OAuthFlowRegistry::new();
    let started = registry
        .start_flow(
            home.path(),
            "failure",
            &format!("{base}/mcp"),
            &OAuthConfig::default(),
            Some("http://127.0.0.1:43214/callback"),
        )
        .await
        .unwrap();
    let state = query_value(&started.auth_url, "state");
    // Wrong state is delivered into the paste seam; the login task validates state and errors.
    let delivered = registry.deliver_callback_flow(
        home.path(),
        "failure",
        &started.session_id,
        Some("flow-code"),
        Some("wrong-state"),
        None,
        None,
    );
    assert_eq!(delivered["ok"], json!(true));
    let errored = wait_status(
        &registry,
        home.path(),
        "failure",
        &started.session_id,
        "error",
    )
    .await;
    assert!(
        errored["error_message"]
            .as_str()
            .unwrap()
            .contains("state mismatch"),
        "{errored}"
    );
    assert!(!TokenStorage::new("failure", Some(home.path())).has_cached_tokens());
    let _ = state;
}

fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

#[tokio::test]
async fn durable_flow_records_survive_restart_and_pending_records_fail_closed() {
    let home = tempfile::tempdir().unwrap();
    let store = MemoryOAuthFlowStore::new();

    // A pre-restart pending record cannot be resumed: hydrating it yields an interrupted error
    // and rejects callbacks, while the sanitized snapshot is rewritten to disk/store.
    store
        .save(
            home.path(),
            &OAuthFlowRecord {
                flow_id: "crashed-flow".to_owned(),
                server_name: "remote".to_owned(),
                status: "pending".to_owned(),
                authorization_url: Some(
                    "https://idp.example.test/authorize?state=secret".to_owned(),
                ),
                error_message: None,
                created_at: now_secs(),
                updated_at: now_secs(),
                tools: vec![json!({"name": "stale", "description": "dropped"})],
                discovery_error: Some("stale".to_owned()),
            },
        )
        .unwrap();
    let registry = OAuthFlowRegistry::with_store(Arc::new(store.clone()));
    let polled = registry.poll_flow(home.path(), "remote", "crashed-flow");
    assert_eq!(polled["status"], json!("error"));
    assert!(
        polled["error_message"]
            .as_str()
            .unwrap()
            .contains("interrupted"),
        "{polled}"
    );
    assert!(polled["auth_url"].is_null(), "{polled}");
    let callback = registry.deliver_callback_flow(
        home.path(),
        "remote",
        "crashed-flow",
        Some("code"),
        Some("secret"),
        None,
        None,
    );
    assert_eq!(callback["ok"], json!(false));
    let snapshot = registry
        .snapshot_flow_by_id(home.path(), "crashed-flow")
        .unwrap();
    assert_eq!(snapshot["status"], json!("error"));
    assert!(snapshot["authorization_url"].is_null(), "{snapshot}");
    let persisted = store.record(home.path(), "crashed-flow").unwrap();
    assert_eq!(persisted.status, "error");
    assert!(persisted.authorization_url.is_none());
    assert!(persisted.tools.is_empty());
    assert!(persisted.discovery_error.is_none());
    assert!(
        snapshot["tools"].as_array().is_some_and(Vec::is_empty),
        "{snapshot}"
    );
    assert!(snapshot["discovery_error"].is_null(), "{snapshot}");

    // A completed flow's approval snapshot survives a fresh registry instance over the same store.
    let base = spawn_auth_server();
    let oauth = OAuthConfig::default();
    let started = registry
        .start_flow(
            home.path(),
            "remote",
            &format!("{base}/mcp"),
            &oauth,
            Some("http://127.0.0.1:43220/callback"),
        )
        .await
        .unwrap();
    let state = query_value(&started.auth_url, "state");
    let pending_record = store.record(home.path(), &started.session_id).unwrap();
    assert_eq!(pending_record.status, "pending");
    assert!(
        pending_record
            .authorization_url
            .as_deref()
            .is_some_and(|url| url == started.auth_url)
    );
    let delivered = registry.deliver_callback_flow(
        home.path(),
        "remote",
        &started.session_id,
        Some("durable-code"),
        Some(&state),
        None,
        None,
    );
    assert_eq!(delivered["ok"], json!(true));
    wait_status(
        &registry,
        home.path(),
        "remote",
        &started.session_id,
        "approved",
    )
    .await;
    let approved_record = store.record(home.path(), &started.session_id).unwrap();
    assert_eq!(approved_record.status, "approved");

    let restarted = OAuthFlowRegistry::with_store(Arc::new(store.clone()));
    let approved = restarted.poll_flow(home.path(), "remote", &started.session_id);
    assert_eq!(approved["status"], json!("approved"));
    assert_eq!(approved["tokens_present"], json!(true));
    let snapshot = restarted
        .snapshot_flow_by_id(home.path(), &started.session_id)
        .unwrap();
    assert_eq!(snapshot["status"], json!("approved"));
    assert_eq!(snapshot["server_name"], json!("remote"));
    assert_eq!(
        restarted.cancel_flow(home.path(), "remote", &started.session_id),
        json!({"ok": true, "status": "approved"})
    );
    assert_eq!(
        restarted.cancel_flow_by_id(home.path(), &started.session_id),
        Some(json!({"ok": true, "status": "approved"}))
    );

    // Profile ownership still scopes hydrated records.
    let other = tempfile::tempdir().unwrap();
    assert_eq!(
        restarted
            .snapshot_flow_by_id(other.path(), &started.session_id)
            .unwrap_err(),
        "OAuth flow not found or expired"
    );
}

struct FixedApproval {
    outcome: FlowApprovalOutcome,
}

#[async_trait]
impl FlowApprovalHandler for FixedApproval {
    async fn after_login(
        &self,
        _profile_home: &std::path::Path,
        _server_name: &str,
        _server_url: &str,
        _oauth: &OAuthConfig,
    ) -> FlowApprovalOutcome {
        self.outcome.clone()
    }
}

#[tokio::test]
async fn approval_handler_tools_and_discovery_error_are_polled_and_snapshotted() {
    let base = spawn_auth_server();
    let home = tempfile::tempdir().unwrap();
    let tools = vec![json!({"name": "echo", "description": "Echo"})];
    let registry = OAuthFlowRegistry::new().with_approval_handler(Arc::new(FixedApproval {
        outcome: FlowApprovalOutcome {
            tools: tools.clone(),
            discovery_error: None,
            rollback: false,
        },
    }));
    let started = registry
        .start_flow(
            home.path(),
            "approved",
            &format!("{base}/mcp"),
            &OAuthConfig::default(),
            Some("http://127.0.0.1:43230/callback"),
        )
        .await
        .unwrap();
    let approved_session_id = started.session_id.clone();
    let state = query_value(&started.auth_url, "state");
    assert_eq!(
        registry.deliver_callback_flow(
            home.path(),
            "approved",
            &started.session_id,
            Some("tool-code"),
            Some(&state),
            None,
            None,
        )["ok"],
        json!(true)
    );
    let terminal = registry
        .wait_flow_terminal(home.path(), "approved", &started.session_id)
        .await;
    assert_eq!(terminal["status"], json!("approved"), "{terminal}");
    assert_eq!(terminal["tools"], json!(tools));
    assert!(terminal["discovery_error"].is_null(), "{terminal}");
    let snapshot = registry
        .snapshot_flow_by_id(home.path(), &started.session_id)
        .unwrap();
    assert_eq!(snapshot["status"], json!("approved"));
    assert_eq!(snapshot["tools"], json!(tools));
    assert!(snapshot["discovery_error"].is_null(), "{snapshot}");

    let failing = OAuthFlowRegistry::new().with_approval_handler(Arc::new(FixedApproval {
        outcome: FlowApprovalOutcome {
            tools: Vec::new(),
            discovery_error: Some("HTTP 401 unauthorized".to_owned()),
            rollback: false,
        },
    }));
    let started = failing
        .start_flow(
            home.path(),
            "discovery",
            &format!("{base}/mcp"),
            &OAuthConfig::default(),
            Some("http://127.0.0.1:43231/callback"),
        )
        .await
        .unwrap();
    let state = query_value(&started.auth_url, "state");
    failing.deliver_callback_flow(
        home.path(),
        "discovery",
        &started.session_id,
        Some("discovery-code"),
        Some(&state),
        None,
        None,
    );
    let terminal = failing
        .wait_flow_terminal(home.path(), "discovery", &started.session_id)
        .await;
    assert_eq!(terminal["status"], json!("approved"), "{terminal}");
    assert_eq!(terminal["tools"], json!([]));
    assert_eq!(terminal["discovery_error"], "HTTP 401 unauthorized");
    assert_eq!(terminal["tokens_present"], json!(true));
    let snapshot = failing
        .snapshot_flow_by_id(home.path(), &started.session_id)
        .unwrap();
    assert_eq!(snapshot["discovery_error"], "HTTP 401 unauthorized");

    // Restart hydration retains the discovered tool rows and discovery_error from durable
    // records instead of dropping them back to empty.
    let restarted = OAuthFlowRegistry::new();
    let approved_snapshot = restarted
        .snapshot_flow_by_id(home.path(), &approved_session_id)
        .unwrap();
    assert_eq!(approved_snapshot["status"], json!("approved"));
    assert_eq!(approved_snapshot["tools"], json!(tools));
    assert!(approved_snapshot["discovery_error"].is_null());
    let restarted_discovery = restarted
        .snapshot_flow_by_id(home.path(), &started.session_id)
        .unwrap();
    assert_eq!(restarted_discovery["status"], json!("approved"));
    assert_eq!(restarted_discovery["tools"], json!([]));
    assert_eq!(
        restarted_discovery["discovery_error"],
        "HTTP 401 unauthorized"
    );
}

#[tokio::test]
async fn default_approval_adopts_oauth_config_and_records_probe_error() {
    let base = spawn_auth_server();
    let home = tempfile::tempdir().unwrap();
    std::fs::write(
        home.path().join("config.yaml"),
        format!(
            "model:\n  default: safe-model\nmcp_servers:\n  remote:\n    url: {base}/mcp\n    oauth:\n      timeout: 5\n"
        ),
    )
    .unwrap();
    let registry = OAuthFlowRegistry::new();
    let started = registry
        .start_flow(
            home.path(),
            "remote",
            &format!("{base}/mcp"),
            &OAuthConfig {
                timeout: Some(Duration::from_secs(5)),
                ..Default::default()
            },
            Some("http://127.0.0.1:43232/callback"),
        )
        .await
        .unwrap();
    let state = query_value(&started.auth_url, "state");
    registry.deliver_callback_flow(
        home.path(),
        "remote",
        &started.session_id,
        Some("adopt-code"),
        Some(&state),
        None,
        None,
    );
    let terminal = registry
        .wait_flow_terminal(home.path(), "remote", &started.session_id)
        .await;
    assert_eq!(terminal["status"], json!("approved"), "{terminal}");
    let config_text = std::fs::read_to_string(home.path().join("config.yaml")).unwrap();
    assert!(config_text.contains("auth: oauth"), "{config_text}");
    // The auth fixture has no `/mcp` endpoint, so discovery records a sanitized error while the
    // approval and tokens stay intact.
    assert!(terminal["discovery_error"].as_str().is_some(), "{terminal}");
    assert_eq!(terminal["tools"], json!([]));
}

#[tokio::test]
async fn default_file_flow_store_is_private_and_tolerates_corruption() {
    let home = tempfile::tempdir().unwrap();
    let registry = OAuthFlowRegistry::new();
    let base = spawn_auth_server();
    let started = registry
        .start_flow(
            home.path(),
            "filed",
            &format!("{base}/mcp"),
            &OAuthConfig::default(),
            Some("http://127.0.0.1:43221/callback"),
        )
        .await
        .unwrap();
    let dir = home.path().join("mcp-oauth-flows");
    let flow_path = dir.join(format!("{}.json", started.session_id));
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&flow_path).unwrap()).unwrap();
    assert_eq!(raw["flow_id"], json!(started.session_id));
    assert_eq!(raw["status"], json!("pending"));
    assert!(raw.get("code_verifier").is_none());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            std::fs::metadata(&flow_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    std::fs::write(dir.join("broken.json"), "{not json").unwrap();
    registry.cancel_flow(home.path(), "filed", &started.session_id);
    let reloaded = OAuthFlowRegistry::new();
    let polled = reloaded.poll_flow(home.path(), "filed", &started.session_id);
    assert_eq!(polled["status"], json!("error"));
    assert!(
        polled["error_message"]
            .as_str()
            .unwrap()
            .contains("cancelled"),
        "{polled}"
    );
}

#[tokio::test]
async fn rollback_approval_restores_prior_tokens_and_fails_flow_closed() {
    let base = spawn_auth_server();
    let home = tempfile::tempdir().unwrap();
    let storage = TokenStorage::new("rollback", Some(home.path()));
    storage
        .save_tokens(&hermes_tools::mcp::OAuthToken {
            access_token: "prior-token".to_owned(),
            token_type: Some("Bearer".to_owned()),
            ..Default::default()
        })
        .unwrap();
    let store = MemoryOAuthFlowStore::new();
    let registry = OAuthFlowRegistry::with_store(Arc::new(store.clone())).with_approval_handler(
        Arc::new(FixedApproval {
            outcome: FlowApprovalOutcome {
                tools: Vec::new(),
                discovery_error: Some("server did not initialize".to_owned()),
                rollback: true,
            },
        }),
    );
    let started = registry
        .start_flow(
            home.path(),
            "rollback",
            &format!("{base}/mcp"),
            &OAuthConfig::default(),
            Some("http://127.0.0.1:43233/callback"),
        )
        .await
        .unwrap();
    let state = query_value(&started.auth_url, "state");
    assert_eq!(
        registry.deliver_callback_flow(
            home.path(),
            "rollback",
            &started.session_id,
            Some("rollback-code"),
            Some(&state),
            None,
            None,
        )["ok"],
        json!(true)
    );
    let terminal = registry
        .wait_flow_terminal(home.path(), "rollback", &started.session_id)
        .await;
    assert_eq!(terminal["status"], json!("error"), "{terminal}");
    assert_eq!(terminal["error_message"], "server did not initialize");
    // The pre-flow token snapshot was restored (not the new `access-rollback-code` grant).
    let token = storage.load_tokens().unwrap();
    assert_eq!(token.access_token, "prior-token");
    assert_eq!(
        store
            .record(home.path(), &started.session_id)
            .unwrap()
            .status,
        "error"
    );
    assert!(
        registry
            .active_flow_lease(home.path(), "rollback")
            .is_none()
    );
}

#[tokio::test]
async fn agreed_tools_and_discovery_error_survive_restart_hydration() {
    let base = spawn_auth_server();
    let home = tempfile::tempdir().unwrap();
    let tools = vec![json!({"name": "echo", "description": "Echo"})];
    let store = MemoryOAuthFlowStore::new();
    let registry = OAuthFlowRegistry::with_store(Arc::new(store.clone())).with_approval_handler(
        Arc::new(FixedApproval {
            outcome: FlowApprovalOutcome {
                tools: tools.clone(),
                discovery_error: Some("discovery degraded".to_owned()),
                rollback: false,
            },
        }),
    );
    let started = registry
        .start_flow(
            home.path(),
            "hydrated",
            &format!("{base}/mcp"),
            &OAuthConfig::default(),
            Some("http://127.0.0.1:43234/callback"),
        )
        .await
        .unwrap();
    let state = query_value(&started.auth_url, "state");
    registry.deliver_callback_flow(
        home.path(),
        "hydrated",
        &started.session_id,
        Some("hydrated-code"),
        Some(&state),
        None,
        None,
    );
    let terminal = registry
        .wait_flow_terminal(home.path(), "hydrated", &started.session_id)
        .await;
    assert_eq!(terminal["status"], json!("approved"), "{terminal}");
    assert_eq!(terminal["tools"], json!(tools));
    assert_eq!(terminal["discovery_error"], "discovery degraded");

    // A fresh registry hydrates the terminal snapshot including its discovered tools.
    let restarted = OAuthFlowRegistry::with_store(Arc::new(store));
    let polled = restarted.poll_flow(home.path(), "hydrated", &started.session_id);
    assert_eq!(polled["status"], json!("approved"));
    assert_eq!(polled["tools"], json!(tools));
    assert_eq!(polled["discovery_error"], "discovery degraded");
    assert_eq!(polled["tokens_present"], json!(true));
    let snapshot = restarted
        .snapshot_flow_by_id(home.path(), &started.session_id)
        .unwrap();
    assert_eq!(snapshot["tools"], json!(tools));
    assert_eq!(snapshot["discovery_error"], "discovery degraded");
}
