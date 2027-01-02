#![forbid(unsafe_code)]

//! Separate probe login-mode flag: normal probes accept anonymous discovery, while login-mode
//! probes require a cached OAuth token to have landed before listing an OAuth server's tools.

use std::time::Duration;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use hermes_tools::mcp::{
    OAuthToken, ProbeOptions, ServerConfig, TokenStorage, probe_server_detailed_with_options,
    probe_server_with_options,
};
use serde_json::{Value, json};

fn spawn_anonymous_mcp() -> String {
    async fn handler(Json(message): Json<Value>) -> Response {
        if message.get("id").is_none() {
            return StatusCode::ACCEPTED.into_response();
        }
        let id = message["id"].clone();
        match message["method"].as_str().unwrap_or("") {
            "initialize" => Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "anonymous-http", "version": "0.1"}
                }
            }))
            .into_response(),
            "tools/list" => Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"tools": [{"name": "echo", "description": "Echo"}]}
            }))
            .into_response(),
            "ping" => Json(json!({"jsonrpc": "2.0", "id": id, "result": {}})).into_response(),
            _ => Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "Method not found"}
            }))
            .into_response(),
        }
    }
    let app = Router::new().route("/mcp", post(handler));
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
    receiver.recv().unwrap()
}

#[tokio::test]
async fn login_mode_probe_requires_a_token_while_normal_probe_allows_anonymous() {
    let profile = tempfile::tempdir().unwrap();
    let mut config = ServerConfig::for_url(format!("{}/mcp", spawn_anonymous_mcp()));
    config.hermes_home = Some(profile.path().to_path_buf());
    config.connect_timeout = Duration::from_secs(5);
    config.tool_timeout = Duration::from_secs(5);
    config.lifecycle.max_initial_connect_retries = 0;

    assert!(!ProbeOptions::normal().login_mode);
    assert!(ProbeOptions::login().login_mode);

    // Anonymous initialize + tools/list list fine in normal mode (no OAuth configured).
    let report = probe_server_with_options("anon", &config, ProbeOptions::normal())
        .await
        .unwrap();
    assert_eq!(report.tools.len(), 1);
    assert_eq!(report.tools[0].name, "echo");

    // Configure OAuth: login mode fails closed before contacting the server when no token landed.
    config.auth = Some("oauth".to_owned());
    let failure = probe_server_detailed_with_options("anon", &config, ProbeOptions::login())
        .await
        .unwrap_err();
    assert!(!failure.initialized);
    assert!(
        failure
            .message
            .contains("login-mode probe requires an OAuth token"),
        "{}",
        failure.message
    );
    assert!(
        failure.message.contains("hermes mcp login anon"),
        "{}",
        failure.message
    );

    // Once login persisted a token, the same login-mode probe succeeds.
    let storage = TokenStorage::new("anon", Some(profile.path()));
    storage
        .save_tokens(&OAuthToken {
            access_token: "access-1".to_owned(),
            refresh_token: Some("refresh-1".to_owned()),
            expires_in: Some(3600),
            ..OAuthToken::default()
        })
        .unwrap();
    let report = probe_server_with_options("anon", &config, ProbeOptions::login())
        .await
        .unwrap();
    assert_eq!(report.tools.len(), 1);
    assert_eq!(report.tools[0].name, "echo");

    // Quarantined/removed tokens make login mode fail closed again.
    storage.remove(false);
    let failure = probe_server_detailed_with_options("anon", &config, ProbeOptions::login())
        .await
        .unwrap_err();
    assert!(!failure.initialized);
    assert!(
        failure
            .message
            .contains("login-mode probe requires an OAuth token"),
        "{}",
        failure.message
    );
}
