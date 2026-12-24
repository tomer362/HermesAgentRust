#![forbid(unsafe_code)]

//! Persistent OAuth refresh fence, peer token reload and quarantine behavior against a
//! deterministic loopback token endpoint.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use hermes_tools::mcp::{OAuthConfig, OAuthToken, TokenStorage, access_token};
use serde_json::json;

fn parse_form(body: &str) -> HashMap<String, String> {
    body.split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            Some((key.to_owned(), value.to_owned()))
        })
        .collect()
}

#[derive(Clone)]
struct TokenState {
    mode: Arc<Mutex<&'static str>>,
    refresh_calls: Arc<AtomicUsize>,
    last_refresh_token: Arc<Mutex<Option<String>>>,
}

async fn token(State(state): State<TokenState>, body: String) -> Response {
    let form = parse_form(&body);
    if form.get("grant_type").map(String::as_str) != Some("refresh_token") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "unsupported_grant_type"})),
        )
            .into_response();
    }
    state.refresh_calls.fetch_add(1, Ordering::SeqCst);
    *state.last_refresh_token.lock().unwrap() = form.get("refresh_token").cloned();
    match *state.mode.lock().unwrap() {
        "invalid_grant" => (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "invalid_grant",
                "error_description": "refresh token revoked secret-detail"
            })),
        )
            .into_response(),
        "invalid_client" => (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid_client"})),
        )
            .into_response(),
        _ => Json(json!({
            "access_token": "refreshed-access",
            "token_type": "Bearer",
            "refresh_token": "rotated-refresh",
            "expires_in": 3600
        }))
        .into_response(),
    }
}

fn spawn_token_server(mode: &'static str) -> (String, TokenState) {
    let state = TokenState {
        mode: Arc::new(Mutex::new(mode)),
        refresh_calls: Arc::new(AtomicUsize::new(0)),
        last_refresh_token: Arc::new(Mutex::new(None)),
    };
    let app = Router::new()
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
            sender
                .send(format!("http://{}", listener.local_addr().unwrap()))
                .unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    let base = receiver.recv().unwrap();
    (base, state)
}

fn expired_token(access: &str, refresh: &str, issuer: &str) -> OAuthToken {
    OAuthToken {
        access_token: access.to_owned(),
        refresh_token: Some(refresh.to_owned()),
        expires_in: Some(-60),
        hermes_issuer: Some(issuer.to_owned()),
        ..Default::default()
    }
}

fn save_metadata(storage: &TokenStorage, base: &str) {
    storage
        .save_metadata(&json!({
            "issuer": base,
            "token_endpoint": format!("{base}/token")
        }))
        .unwrap();
}

#[tokio::test]
async fn terminal_refresh_failure_quarantines_tokens_persistently_and_login_clears_it() {
    let (base, state) = spawn_token_server("invalid_grant");
    let home = tempfile::tempdir().unwrap();
    let storage = TokenStorage::new("quarantine-srv", Some(home.path()));
    save_metadata(&storage, &base);
    storage
        .save_tokens(&expired_token(
            "old-secret-access",
            "old-secret-refresh",
            &base,
        ))
        .unwrap();
    let client = reqwest::Client::new();
    let oauth = OAuthConfig::default();
    let error = access_token(
        &storage,
        &format!("{base}/mcp"),
        &oauth,
        &client,
        Duration::from_secs(5),
        false,
    )
    .await
    .unwrap_err();
    assert!(error.contains("quarantined"), "{error}");
    assert!(error.contains("invalid_grant"), "{error}");
    assert!(!error.contains("old-secret-access"), "{error}");
    assert!(!error.contains("old-secret-refresh"), "{error}");
    assert!(!error.contains("secret-detail"), "{error}");
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *state.last_refresh_token.lock().unwrap(),
        Some("old-secret-refresh".to_owned())
    );

    assert!(!storage.tokens_path().exists());
    assert!(storage.quarantine_path().is_file());
    assert!(storage.is_quarantined());
    let record = storage.load_quarantine().unwrap();
    assert!(
        record["reason"].as_str().unwrap().contains("invalid_grant"),
        "{record}"
    );
    assert_eq!(record["token"]["access_token"], json!("old-secret-access"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(storage.quarantine_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
    }
    assert!(!storage.refresh_fence_path().exists());

    // A second call is fail-closed without hitting the token endpoint again.
    let error = access_token(
        &storage,
        &format!("{base}/mcp"),
        &oauth,
        &client,
        Duration::from_secs(5),
        false,
    )
    .await
    .unwrap_err();
    assert!(error.contains("quarantined"), "{error}");
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);

    // A new successful grant clears the quarantine marker.
    storage
        .save_tokens(&OAuthToken {
            access_token: "fresh-access".to_owned(),
            refresh_token: Some("fresh-refresh".to_owned()),
            expires_in: Some(3600),
            ..Default::default()
        })
        .unwrap();
    assert!(!storage.is_quarantined());
    assert!(!storage.quarantine_path().exists());

    // Explicit remove/logout also removes a lingering quarantine record.
    assert!(storage.quarantine_tokens("manual").unwrap());
    assert!(storage.quarantine_path().exists());
    assert!(!storage.quarantine_tokens("manual").unwrap());
    storage.remove(false);
    assert!(!storage.quarantine_path().exists());
}

#[tokio::test]
async fn invalid_client_poisons_dcr_registration_and_quarantines_tokens() {
    let (base, state) = spawn_token_server("invalid_client");
    let home = tempfile::tempdir().unwrap();
    let storage = TokenStorage::new("dcr-srv", Some(home.path()));
    save_metadata(&storage, &base);
    storage
        .save_client_info(&json!({"client_id": "dcr-client", "client_secret": "dcr-secret"}))
        .unwrap();
    storage
        .save_tokens(&expired_token("old-access", "old-refresh", &base))
        .unwrap();
    let client = reqwest::Client::new();
    let error = access_token(
        &storage,
        &format!("{base}/mcp"),
        &OAuthConfig::default(),
        &client,
        Duration::from_secs(5),
        false,
    )
    .await
    .unwrap_err();
    assert!(error.contains("quarantined"), "{error}");
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);
    assert!(!storage.client_info_path().exists());
    assert!(!storage.metadata_path().exists());
    assert!(storage.is_quarantined());
    assert!(!storage.tokens_path().exists());
    assert!(!storage.refresh_fence_path().exists());
}

#[tokio::test]
async fn refresh_fence_blocks_concurrent_refresh_reloads_peer_tokens_and_recovers_stale_locks() {
    let (base, state) = spawn_token_server("ok");
    let home = tempfile::tempdir().unwrap();
    let storage = TokenStorage::new("fenced-srv", Some(home.path()));
    save_metadata(&storage, &base);
    storage
        .save_tokens(&expired_token("old-access", "old-refresh", &base))
        .unwrap();
    let client = reqwest::Client::new();
    let oauth = OAuthConfig::default();
    let server_url = format!("{base}/mcp");

    // A live fence owned by another process prevents a second refresh request.
    std::fs::write(
        storage.refresh_fence_path(),
        format!("4242\n{}", hermes_tools::mcp::oauth::now_unix()),
    )
    .unwrap();
    let error = access_token(
        &storage,
        &server_url,
        &oauth,
        &client,
        Duration::from_secs(5),
        false,
    )
    .await
    .unwrap_err();
    assert!(error.contains("already in progress"), "{error}");
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 0);
    assert!(storage.refresh_fence_path().exists());

    // While the fence is held, a peer-rotated token on disk is adopted without a network call.
    storage
        .save_tokens(&OAuthToken {
            access_token: "peer-access".to_owned(),
            refresh_token: Some("peer-refresh".to_owned()),
            expires_in: Some(3600),
            hermes_issuer: Some(base.clone()),
            ..Default::default()
        })
        .unwrap();
    let token = access_token(
        &storage,
        &server_url,
        &oauth,
        &client,
        Duration::from_secs(5),
        false,
    )
    .await
    .unwrap();
    assert_eq!(token, "peer-access");
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 0);
    assert!(storage.refresh_fence_path().exists());

    // A stale fence is reclaimed, refreshed, persisted and released.
    storage
        .save_tokens(&expired_token("old-access", "old-refresh", &base))
        .unwrap();
    std::fs::write(storage.refresh_fence_path(), "0\n0\n").unwrap();
    let token = access_token(
        &storage,
        &server_url,
        &oauth,
        &client,
        Duration::from_secs(5),
        false,
    )
    .await
    .unwrap();
    assert_eq!(token, "refreshed-access");
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);
    assert!(!storage.refresh_fence_path().exists());
    let saved = storage.load_tokens().unwrap();
    assert_eq!(saved.access_token, "refreshed-access");
    assert_eq!(saved.refresh_token.as_deref(), Some("rotated-refresh"));
    assert_eq!(saved.hermes_issuer.as_deref(), Some(base.as_str()));
}
