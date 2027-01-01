#![forbid(unsafe_code)]

//! Loopback tests for interactive MCP OAuth: RFC 7591 DCR, PKCE S256 authorization-code flow
//! over the loopback callback listener, persisted client/token/metadata, refresh using stored
//! registration, state-mismatch rollback and RFC 8628 device authorization.

use std::collections::HashMap;
use std::net::TcpStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hermes_tools::mcp::{
    AuthorizationPrompt, DevicePollSeam, DevicePrompt, LoginFlow, OAuthConfig, TokenStorage,
    access_token, login_authorization_code, login_device, login_device_with_seam, pkce_s256,
};
use serde_json::{Value, json};

fn parse_form(body: &str) -> HashMap<String, String> {
    body.split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            Some((percent_decode(key), percent_decode(value)))
        })
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    index += 3;
                } else {
                    out.push(bytes[index]);
                    index += 1;
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn http_get(url: &str) -> Result<String, String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
    let host = parsed.host_str().unwrap_or("127.0.0.1");
    let port = parsed.port().ok_or_else(|| "missing port".to_owned())?;
    let mut stream = TcpStream::connect((host, port)).map_err(|error| error.to_string())?;
    let path = if let Some(query) = parsed.query() {
        format!("{}?{query}", parsed.path())
    } else {
        parsed.path().to_owned()
    };
    use std::io::{Read, Write};
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
    )
    .map_err(|error| error.to_string())?;
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .map_err(|error| error.to_string())?;
    Ok(response)
}

#[derive(Clone)]
struct AuthState {
    base: Arc<Mutex<String>>,
    challenge: Arc<Mutex<Option<String>>>,
    authorize_state: Arc<Mutex<Option<String>>>,
    code: Arc<Mutex<Option<String>>>,
    access_token: Arc<Mutex<String>>,
    refresh_token: Arc<Mutex<String>>,
    registration_calls: Arc<AtomicUsize>,
    token_calls: Arc<AtomicUsize>,
    refresh_calls: Arc<AtomicUsize>,
    device_polls: Arc<AtomicUsize>,
    device_denied: bool,
    require_secret: bool,
}

impl Default for AuthState {
    fn default() -> Self {
        Self {
            base: Arc::new(Mutex::new(String::new())),
            challenge: Arc::new(Mutex::new(None)),
            authorize_state: Arc::new(Mutex::new(None)),
            code: Arc::new(Mutex::new(None)),
            access_token: Arc::new(Mutex::new("access-1".to_owned())),
            refresh_token: Arc::new(Mutex::new("refresh-1".to_owned())),
            registration_calls: Arc::new(AtomicUsize::new(0)),
            token_calls: Arc::new(AtomicUsize::new(0)),
            refresh_calls: Arc::new(AtomicUsize::new(0)),
            device_polls: Arc::new(AtomicUsize::new(0)),
            device_denied: false,
            require_secret: true,
        }
    }
}

async fn metadata(State(state): State<AuthState>) -> Json<Value> {
    let base = state.base.lock().unwrap().clone();
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "device_authorization_endpoint": format!("{base}/device"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token", "urn:ietf:params:oauth:grant-type:device_code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["client_secret_post", "none"]
    }))
}

async fn register(State(state): State<AuthState>, Json(body): Json<Value>) -> Json<Value> {
    state.registration_calls.fetch_add(1, Ordering::SeqCst);
    assert!(
        body["redirect_uris"]
            .as_array()
            .is_some_and(|uris| !uris.is_empty()),
        "{body}"
    );
    Json(json!({
        "client_id": "dcr-client",
        "client_secret": if state.require_secret { json!("dcr-secret") } else { Value::Null },
        "redirect_uris": body["redirect_uris"],
        "grant_types": body["grant_types"]
    }))
}

async fn token(State(state): State<AuthState>, _headers: HeaderMap, body: String) -> Response {
    let form = parse_form(&body);
    let grant = form.get("grant_type").map(String::as_str).unwrap_or("");
    let client_id = form.get("client_id").map(String::as_str).unwrap_or("");
    let client_secret = form.get("client_secret").map(String::as_str).unwrap_or("");
    if state.require_secret && client_id == "dcr-client" && client_secret != "dcr-secret" {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid_client"})),
        )
            .into_response();
    }
    let access = Arc::clone(&state.access_token);
    let refresh = Arc::clone(&state.refresh_token);
    match grant {
        "authorization_code" => {
            state.token_calls.fetch_add(1, Ordering::SeqCst);
            let expected_code = state.code.lock().unwrap().clone();
            if form.get("code").map(String::as_str) != expected_code.as_deref() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "invalid_grant"})),
                )
                    .into_response();
            }
            let expected_challenge = state.challenge.lock().unwrap().clone();
            let verifier = form.get("code_verifier").cloned().unwrap_or_default();
            if expected_challenge.as_deref() != Some(pkce_s256(&verifier).as_str()) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "invalid_grant", "error_description": "pkce mismatch"})),
                )
                    .into_response();
            }
            let state_form = form.get("state");
            assert!(state_form.is_none());
            *refresh.lock().unwrap() = "refresh-1".to_owned();
            *access.lock().unwrap() = "access-1".to_owned();
            Json(json!({
                "access_token": "access-1",
                "token_type": "Bearer",
                "refresh_token": "refresh-1",
                "expires_in": 3600,
                "scope": "read"
            }))
            .into_response()
        }
        "refresh_token" => {
            state.refresh_calls.fetch_add(1, Ordering::SeqCst);
            if form.get("refresh_token").map(String::as_str) != Some("refresh-1") {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "invalid_grant"})),
                )
                    .into_response();
            }
            *refresh.lock().unwrap() = "refresh-2".to_owned();
            *access.lock().unwrap() = "access-2".to_owned();
            Json(json!({
                "access_token": "access-2",
                "token_type": "Bearer",
                "refresh_token": "refresh-2",
                "expires_in": 3600
            }))
            .into_response()
        }
        "urn:ietf:params:oauth:grant-type:device_code" => {
            let poll = state.device_polls.fetch_add(1, Ordering::SeqCst);
            if state.device_denied {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "access_denied", "error_description": "fixture-device-secret"})),
                )
                    .into_response();
            }
            if poll == 0 {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "authorization_pending"})),
                )
                    .into_response();
            }
            Json(json!({
                "access_token": "device-access",
                "token_type": "Bearer",
                "refresh_token": "device-refresh",
                "expires_in": 3600
            }))
            .into_response()
        }
        _ => (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "unsupported_grant_type"})),
        )
            .into_response(),
    }
}

async fn device(State(state): State<AuthState>) -> Json<Value> {
    let base = state.base.lock().unwrap().clone();
    Json(json!({
        "device_code": "device-code",
        "user_code": "TEST-CODE",
        "verification_uri": format!("{base}/device"),
        "interval": 0.05,
        "expires_in": 5
    }))
}

async fn spawn_auth_server(device_denied: bool) -> (String, AuthState) {
    let state = AuthState {
        device_denied,
        ..Default::default()
    };
    let app = Router::new()
        .route("/.well-known/oauth-authorization-server", get(metadata))
        .route("/authorize", get(|| async { "authorize" }))
        .route("/register", post(register))
        .route("/token", post(token))
        .route("/device", get(device).post(device))
        .with_state(state.clone());
    let (sender, receiver) = std::sync::mpsc::channel();
    let thread_state = state.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            *thread_state.base.lock().unwrap() = base.clone();
            sender.send(base).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    let base = receiver.recv().unwrap();
    (base, state)
}

fn drive_browser_redirect(
    authorization_url: &str,
    tamper_state: bool,
) -> std::thread::JoinHandle<()> {
    let url = reqwest::Url::parse(authorization_url).unwrap();
    let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
    let state = query.get("state").cloned().unwrap();
    let redirect_uri = query.get("redirect_uri").cloned().unwrap();
    let sent_state = if tamper_state {
        "tampered-state".to_owned()
    } else {
        state
    };
    std::thread::spawn(move || {
        let callback = format!("{redirect_uri}?code=test-code&state={}", sent_state);
        let _ = http_get(&callback);
    })
}

#[tokio::test]
async fn browser_login_loopback_pkce_dcr_persists_and_refreshes() {
    let (base, state) = spawn_auth_server(false).await;
    let home = tempfile::tempdir().unwrap();
    let storage = TokenStorage::new("browser-srv", Some(home.path()));
    let oauth = OAuthConfig {
        scope: Some("read".to_owned()),
        timeout: Some(Duration::from_secs(10)),
        ..Default::default()
    };
    let captured = Arc::new(Mutex::new(None::<AuthorizationPrompt>));
    let captured_hook = Arc::clone(&captured);
    let state_for_hook = state.clone();
    let prompt = Arc::new(move |prompt: &AuthorizationPrompt| {
        let url = reqwest::Url::parse(&prompt.authorization_url).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(query.get("response_type").map(String::as_str), Some("code"));
        assert_eq!(
            query.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        assert!(query.contains_key("code_challenge"));
        assert_eq!(
            query.get("client_id").map(String::as_str),
            Some("dcr-client")
        );
        assert_eq!(query.get("scope").map(String::as_str), Some("read"));
        assert!(prompt.redirect_uri.starts_with("http://127.0.0.1:"));
        *state_for_hook.challenge.lock().unwrap() = query.get("code_challenge").cloned();
        *state_for_hook.authorize_state.lock().unwrap() = query.get("state").cloned();
        *state_for_hook.code.lock().unwrap() = Some("test-code".to_owned());
        *captured_hook.lock().unwrap() = Some(prompt.clone());
        drive_browser_redirect(&prompt.authorization_url, false);
        Ok(())
    });
    let outcome = login_authorization_code(
        "browser-srv",
        &format!("{base}/mcp"),
        &oauth,
        &storage,
        Some(prompt),
    )
    .await
    .unwrap();
    assert_eq!(outcome.flow, LoginFlow::Browser);
    assert_eq!(outcome.token.access_token, "access-1");
    assert_eq!(outcome.token.refresh_token.as_deref(), Some("refresh-1"));
    assert_eq!(state.registration_calls.load(Ordering::SeqCst), 1);
    assert_eq!(state.token_calls.load(Ordering::SeqCst), 1);

    let stored = storage.load_tokens().unwrap();
    assert_eq!(stored.access_token, "access-1");
    assert!(stored.expires_at.is_some());
    let client_info = storage.load_client_info().unwrap();
    assert_eq!(client_info["client_id"], json!("dcr-client"));
    assert_eq!(
        client_info["token_endpoint_auth_method"],
        json!("client_secret_post")
    );
    let meta = storage.load_metadata().unwrap();
    assert_eq!(meta["token_endpoint"], json!(format!("{base}/token")));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(storage.tokens_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let client_mode = std::fs::metadata(storage.client_info_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(client_mode, 0o600);
    }

    // Refresh uses the persisted metadata token endpoint + persisted client registration.
    storage
        .save_tokens(&hermes_tools::mcp::OAuthToken {
            access_token: "access-1".to_owned(),
            refresh_token: Some("refresh-1".to_owned()),
            expires_in: Some(-1),
            ..Default::default()
        })
        .unwrap();
    let http = reqwest::Client::new();
    let refreshed = access_token(
        &storage,
        &format!("{base}/mcp"),
        &OAuthConfig::default(),
        &http,
        Duration::from_secs(5),
        false,
    )
    .await
    .unwrap();
    assert_eq!(refreshed, "access-2");
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        storage.load_tokens().unwrap().refresh_token.as_deref(),
        Some("refresh-2")
    );
}

#[tokio::test]
async fn browser_login_state_mismatch_fails_closed_and_restores_old_tokens() {
    let (base, state) = spawn_auth_server(false).await;
    let home = tempfile::tempdir().unwrap();
    let storage = TokenStorage::new("mismatch-srv", Some(home.path()));
    storage
        .save_tokens(&hermes_tools::mcp::OAuthToken {
            access_token: "old-access".to_owned(),
            refresh_token: Some("old-refresh".to_owned()),
            expires_in: Some(3600),
            ..Default::default()
        })
        .unwrap();
    let oauth = OAuthConfig {
        timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    };
    let prompt = Arc::new(|prompt: &AuthorizationPrompt| {
        drive_browser_redirect(&prompt.authorization_url, true);
        Ok(())
    });
    let error = login_authorization_code(
        "mismatch-srv",
        &format!("{base}/mcp"),
        &oauth,
        &storage,
        Some(prompt),
    )
    .await
    .unwrap_err();
    assert!(error.contains("state mismatch"), "{error}");
    assert_eq!(state.token_calls.load(Ordering::SeqCst), 0);
    assert_eq!(storage.load_tokens().unwrap().access_token, "old-access");
}

struct FakeDeviceSeam {
    elapsed: Mutex<Duration>,
    sleeps: Mutex<Vec<Duration>>,
}

#[async_trait]
impl DevicePollSeam for FakeDeviceSeam {
    fn elapsed(&self) -> Duration {
        *self.elapsed.lock().unwrap()
    }

    async fn sleep(&self, duration: Duration) {
        self.sleeps.lock().unwrap().push(duration);
        *self.elapsed.lock().unwrap() += duration;
    }
}

#[tokio::test]
async fn device_login_uses_injected_poll_seam_without_real_sleeps() {
    let (base, state) = spawn_auth_server(false).await;
    let home = tempfile::tempdir().unwrap();
    let storage = TokenStorage::new("seam-srv", Some(home.path()));
    let oauth = OAuthConfig {
        timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    };
    let seam = Arc::new(FakeDeviceSeam {
        elapsed: Mutex::new(Duration::ZERO),
        sleeps: Mutex::new(Vec::new()),
    });
    let outcome = login_device_with_seam(
        "seam-srv",
        &format!("{base}/mcp"),
        &oauth,
        &storage,
        Some(Arc::new(|_: &DevicePrompt| {})),
        seam.clone(),
    )
    .await
    .unwrap();
    assert_eq!(outcome.flow, LoginFlow::Device);
    assert_eq!(outcome.token.access_token, "device-access");
    // The fixture answers one `authorization_pending` before the grant: two virtual polls.
    let sleeps = seam.sleeps.lock().unwrap().clone();
    assert_eq!(sleeps.len(), 2, "{sleeps:?}");
    assert!(
        sleeps
            .iter()
            .all(|duration| *duration <= Duration::from_secs(1))
    );
    assert!(*seam.elapsed.lock().unwrap() >= Duration::from_millis(100));
    assert_eq!(state.device_polls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn device_login_polls_persists_and_failed_grant_preserves_old_state() {
    let (base, state) = spawn_auth_server(false).await;
    let home = tempfile::tempdir().unwrap();
    let storage = TokenStorage::new("device-srv", Some(home.path()));
    let oauth = OAuthConfig {
        timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    };
    let prompt_seen = Arc::new(Mutex::new(None::<DevicePrompt>));
    let prompt_seen_hook = Arc::clone(&prompt_seen);
    let prompt = Arc::new(move |prompt: &DevicePrompt| {
        *prompt_seen_hook.lock().unwrap() = Some(prompt.clone());
    });
    let outcome = login_device(
        "device-srv",
        &format!("{base}/mcp"),
        &oauth,
        &storage,
        Some(prompt),
    )
    .await
    .unwrap();
    assert_eq!(outcome.flow, LoginFlow::Device);
    assert_eq!(outcome.token.access_token, "device-access");
    let seen = prompt_seen.lock().unwrap().clone().unwrap();
    assert_eq!(seen.user_code, "TEST-CODE");
    assert!(seen.verification_uri.ends_with("/device"));
    assert!(state.device_polls.load(Ordering::SeqCst) >= 2);
    assert_eq!(storage.load_tokens().unwrap().access_token, "device-access");
    assert_eq!(
        storage.load_client_info().unwrap()["client_id"],
        json!("dcr-client")
    );

    // Denied grant fails safely, does not leak error_description, and preserves old tokens.
    let (denied_base, denied_state) = spawn_auth_server(true).await;
    let old_home = tempfile::tempdir().unwrap();
    let denied_storage = TokenStorage::new("denied-srv", Some(old_home.path()));
    denied_storage
        .save_tokens(&hermes_tools::mcp::OAuthToken {
            access_token: "keep-me".to_owned(),
            refresh_token: Some("keep-refresh".to_owned()),
            expires_in: Some(3600),
            ..Default::default()
        })
        .unwrap();
    let oauth = OAuthConfig {
        timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    };
    let error = login_device(
        "denied-srv",
        &format!("{denied_base}/mcp"),
        &oauth,
        &denied_storage,
        Some(Arc::new(|_: &DevicePrompt| {})),
    )
    .await
    .unwrap_err();
    assert!(error.contains("access_denied"), "{error}");
    assert!(!error.contains("fixture-device-secret"), "{error}");
    assert_eq!(
        denied_storage.load_tokens().unwrap().access_token,
        "keep-me"
    );
    assert!(denied_state.device_polls.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn explicit_injectable_endpoints_skip_metadata_discovery() {
    // A server that only implements registration/token/device endpoints and no well-known
    // metadata still works when endpoints are injected via oauth config.
    let (base, state) = spawn_auth_server(false).await;
    let app = Router::new()
        .route("/register", post(register))
        .route("/token", post(token))
        .with_state(state.clone());
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let injected = format!("http://{}", listener.local_addr().unwrap());
            sender.send(injected).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    let injected = receiver.recv().unwrap();
    let _ = base;
    let home = tempfile::tempdir().unwrap();
    let storage = TokenStorage::new("explicit-srv", Some(home.path()));
    let oauth = OAuthConfig {
        client_id: Some("dcr-client".to_owned()),
        client_secret: Some("dcr-secret".to_owned()),
        authorization_endpoint: Some(format!("{injected}/authorize")),
        token_endpoint: Some(format!("{injected}/token")),
        registration_endpoint: Some(format!("{injected}/register")),
        timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    };
    let state_for_hook = state.clone();
    let prompt = Arc::new(move |prompt: &AuthorizationPrompt| {
        let url = reqwest::Url::parse(&prompt.authorization_url).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        *state_for_hook.challenge.lock().unwrap() = query.get("code_challenge").cloned();
        *state_for_hook.code.lock().unwrap() = Some("test-code".to_owned());
        drive_browser_redirect(&prompt.authorization_url, false);
        Ok(())
    });
    let outcome = login_authorization_code(
        "explicit-srv",
        "http://127.0.0.1:1/mcp",
        &oauth,
        &storage,
        Some(prompt),
    )
    .await
    .unwrap();
    assert_eq!(outcome.token.access_token, "access-1");
    // Pre-registered client skips DCR.
    assert_eq!(state.registration_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        storage.load_metadata().unwrap()["token_endpoint"],
        json!(format!("{injected}/token"))
    );
}
