//! Loopback tests for the dashboard-mediated MCP OAuth routes: start (PKCE/DCR via dashboard
//! callback URI), public state-validated callback, poll, cancel, and error mapping.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio_tungstenite::tungstenite::Message;

use super::tests::{
    ScriptedRunner, TOKEN, dashboard, no_redirect_client, spawn_gateway, test_root, test_state,
    ws_url,
};

#[derive(Clone, Default)]
struct AuthState {
    challenge: Arc<Mutex<Option<String>>>,
    registration_calls: Arc<AtomicUsize>,
    token_calls: Arc<AtomicUsize>,
}

fn parse_form(body: &str) -> HashMap<String, String> {
    body.split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            Some((key.to_owned(), value.to_owned()))
        })
        .collect()
}

async fn register(State(state): State<AuthState>, Json(body): Json<Value>) -> Json<Value> {
    state.registration_calls.fetch_add(1, Ordering::SeqCst);
    Json(json!({
        "client_id": "dash-client",
        "redirect_uris": body["redirect_uris"],
        "grant_types": body["grant_types"],
        "response_types": body["response_types"],
        "token_endpoint_auth_method": "none"
    }))
}

async fn token(State(state): State<AuthState>, body: String) -> Response {
    let form = parse_form(&body);
    if form.get("grant_type").map(String::as_str) != Some("authorization_code") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "unsupported_grant_type"})),
        )
            .into_response();
    }
    if form.get("code").map(String::as_str) != Some("dash-code") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
            .into_response();
    }
    let verifier = form.get("code_verifier").cloned().unwrap_or_default();
    let expected = state.challenge.lock().unwrap().clone();
    if verifier.is_empty()
        || expected.as_deref() != Some(hermes_tools::mcp::pkce_s256(&verifier).as_str())
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant", "error_description": "pkce mismatch"})),
        )
            .into_response();
    }
    state.token_calls.fetch_add(1, Ordering::SeqCst);
    Json(json!({
        "access_token": "access-dash-code",
        "token_type": "Bearer",
        "refresh_token": "refresh-dash-code",
        "expires_in": 3600
    }))
    .into_response()
}

async fn spawn_auth() -> (String, AuthState) {
    let state = AuthState::default();
    let app = Router::new()
        .route("/register", post(register))
        .route("/token", post(token))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (base, state)
}

fn admin_client() -> reqwest::Client {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        reqwest::header::AUTHORIZATION,
        reqwest::header::HeaderValue::from_str(&format!("Bearer {TOKEN}")).unwrap(),
    );
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .default_headers(headers)
        .build()
        .unwrap()
}

fn query_value(url: &str, key: &str) -> String {
    reqwest::Url::parse(url)
        .unwrap()
        .query_pairs()
        .find_map(|(name, value)| (name == key).then(|| value.into_owned()))
        .unwrap_or_else(|| panic!("missing {key} in {url}"))
}

fn write_oauth_config(root: &std::path::Path, base: &str) {
    let body = format!(
        "model:\n  default: tester-model\nmcp_servers:\n  remote:\n    url: {base}/mcp\n    auth: oauth\n    oauth:\n      authorization_endpoint: {base}/authorize\n      token_endpoint: {base}/token\n      registration_endpoint: {base}/register\n      timeout: 5\n  stdio:\n    command: npx\n  header:\n    url: https://mcp.example.test/mcp\n    headers:\n      Authorization: Bearer ${{HEADER_TOKEN}}\n"
    );
    std::fs::write(root.join("config.yaml"), body).unwrap();
}

async fn start_flow(client: &reqwest::Client, base: &str) -> Value {
    let response = client
        .post(format!("{base}/api/mcp/servers/remote/auth"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    response.json().await.unwrap()
}

async fn poll_status(client: &reqwest::Client, base: &str, flow_id: &str, want: &str) -> Value {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let response = client
            .get(format!("{base}/api/mcp/oauth/flows/{flow_id}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let payload: Value = response.json().await.unwrap();
        if payload["status"] == want {
            return payload;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {want}: {payload}"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn dashboard_mcp_oauth_start_callback_poll_cancel_and_errors() {
    let (auth_base, auth_state) = spawn_auth().await;
    let (_dir, root) = test_root();
    write_oauth_config(&root, &auth_base);
    let gateway = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(gateway).await;
    let client = admin_client();
    let anonymous = no_redirect_client();

    // Gate + validation errors before a flow exists.
    let unauthorized = anonymous
        .post(format!("{base}/api/mcp/servers/remote/auth"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let missing_flow = client
        .get(format!("{base}/api/mcp/oauth/flows/nope"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing_flow.status(), StatusCode::NOT_FOUND);
    let cancel_missing = client
        .delete(format!("{base}/api/mcp/oauth/flows/nope"))
        .send()
        .await
        .unwrap();
    assert_eq!(cancel_missing.status(), StatusCode::OK);
    let cancel_missing: Value = cancel_missing.json().await.unwrap();
    assert_eq!(cancel_missing, json!({"ok": true, "status": "expired"}));
    let unknown = client
        .post(format!("{base}/api/mcp/servers/ghost/auth"))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let stdio = client
        .post(format!("{base}/api/mcp/servers/stdio/auth"))
        .send()
        .await
        .unwrap();
    assert_eq!(stdio.status(), StatusCode::BAD_REQUEST);
    let stdio: Value = stdio.json().await.unwrap();
    assert!(
        stdio["detail"].as_str().unwrap().contains("stdio"),
        "{stdio}"
    );
    let header = client
        .post(format!("{base}/api/mcp/servers/header/auth"))
        .send()
        .await
        .unwrap();
    assert_eq!(header.status(), StatusCode::BAD_REQUEST);
    let header: Value = header.json().await.unwrap();
    assert!(
        header["detail"]
            .as_str()
            .unwrap()
            .contains("header/API-key"),
        "{header}"
    );

    // Start: authorization URL carries PKCE + the dashboard callback redirect URI.
    let started = start_flow(&client, &base).await;
    let flow_id = started["flow_id"].as_str().unwrap().to_owned();
    assert_eq!(started["server_name"], "remote");
    assert_eq!(started["status"], "authorization_required");
    let auth_url = started["authorization_url"].as_str().unwrap().to_owned();
    let state = query_value(&auth_url, "state");
    let redirect_uri = query_value(&auth_url, "redirect_uri");
    assert_eq!(
        redirect_uri,
        format!("{base}/api/mcp/oauth/callback/remote"),
        "{redirect_uri}"
    );
    assert_eq!(query_value(&auth_url, "code_challenge_method"), "S256");
    assert_eq!(query_value(&auth_url, "client_id"), "dash-client");
    *auth_state.challenge.lock().unwrap() = Some(query_value(&auth_url, "code_challenge"));

    // Duplicate start while pending is refused; status reports the pending flow.
    let conflict = client
        .post(format!("{base}/api/mcp/servers/remote/auth"))
        .send()
        .await
        .unwrap();
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    let pending = poll_status(&client, &base, &flow_id, "authorization_required").await;
    assert_eq!(pending["authorization_url"], json!(auth_url));
    assert_eq!(pending["tools"], json!([]));

    // Wrong state is rejected without consuming the flow.
    let wrong = anonymous
        .get(format!(
            "{base}/api/mcp/oauth/callback/remote?code=dash-code&state=wrong"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    assert!(
        wrong
            .text()
            .await
            .unwrap()
            .contains("OAuth callback rejected")
    );
    assert_eq!(
        poll_status(&client, &base, &flow_id, "authorization_required").await["flow_id"],
        json!(flow_id)
    );

    // Public callback validates state, exchanges PKCE code and persists tokens.
    let callback = anonymous
        .get(format!(
            "{base}/api/mcp/oauth/callback/remote?code=dash-code&state={state}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(callback.status(), StatusCode::OK);
    assert!(
        callback
            .text()
            .await
            .unwrap()
            .contains("Authorization received")
    );
    let approved = poll_status(&client, &base, &flow_id, "approved").await;
    assert_eq!(approved["flow_id"], json!(flow_id));
    assert_eq!(auth_state.registration_calls.load(Ordering::SeqCst), 1);
    assert_eq!(auth_state.token_calls.load(Ordering::SeqCst), 1);
    let tokens: Value = serde_json::from_str(
        &std::fs::read_to_string(root.join("mcp-tokens").join("remote.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(tokens["access_token"], json!("access-dash-code"));

    // Replaying the callback after approval is an expired flow (no pending flow left).
    let replay = anonymous
        .get(format!(
            "{base}/api/mcp/oauth/callback/remote?code=dash-code&state={state}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(replay.status(), StatusCode::NOT_FOUND);

    // A second flow with an OAuth error returns "Authorization failed" and an error snapshot.
    let second = start_flow(&client, &base).await;
    let second_id = second["flow_id"].as_str().unwrap().to_owned();
    let second_state = query_value(second["authorization_url"].as_str().unwrap(), "state");
    *auth_state.challenge.lock().unwrap() = Some(query_value(
        second["authorization_url"].as_str().unwrap(),
        "code_challenge",
    ));
    let failed = anonymous
        .get(format!(
            "{base}/api/mcp/oauth/callback/remote?error=access_denied&state={second_state}"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(failed.status(), StatusCode::BAD_REQUEST);
    assert!(
        failed
            .text()
            .await
            .unwrap()
            .contains("Authorization failed")
    );
    let errored = poll_status(&client, &base, &second_id, "error").await;
    assert!(
        errored["error"]
            .as_str()
            .is_some_and(|text| text.contains("access_denied")),
        "{errored}"
    );

    // Cancel a third pending flow; subsequent callback is expired.
    let third = start_flow(&client, &base).await;
    let third_id = third["flow_id"].as_str().unwrap().to_owned();
    let cancelled = client
        .delete(format!("{base}/api/mcp/oauth/flows/{third_id}"))
        .send()
        .await
        .unwrap();
    assert_eq!(cancelled.status(), StatusCode::OK);
    let cancelled: Value = cancelled.json().await.unwrap();
    assert_eq!(cancelled["ok"], true);
    assert_eq!(cancelled["status"], "error");
    assert_eq!(
        poll_status(&client, &base, &third_id, "error").await["flow_id"],
        json!(third_id)
    );
    let expired = anonymous
        .get(format!(
            "{base}/api/mcp/oauth/callback/remote?code=dash-code&state=after-cancel"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(expired.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn public_cimd_document_is_hosted_without_dashboard_auth() {
    let (_dir, root) = test_root();
    let gateway = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(gateway).await;
    let anonymous = no_redirect_client();
    let response = anonymous
        .get(format!("{base}/oauth/client-metadata.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json")
    );
    let body: Value = response.json().await.unwrap();
    let document = hermes_tools::mcp::CimdDocument::from_json(&body).unwrap();
    assert_eq!(document, hermes_tools::mcp::CimdDocument::hermes_default());
    assert_eq!(
        body["client_id"],
        json!(hermes_tools::mcp::CIMD_CLIENT_METADATA_URL)
    );
    assert!(body.get("client_secret").is_none());
    let missing = anonymous
        .get(format!("{base}/oauth/other.json"))
        .send()
        .await
        .unwrap();
    assert_ne!(missing.status(), StatusCode::OK);
}

#[tokio::test]
async fn public_cimd_document_serves_saved_profile_document_with_default_fallback() {
    let (_dir, root) = test_root();
    let custom = hermes_tools::mcp::CimdDocument::for_client_id(
        "https://selfhosted.example.test/oauth/client-metadata.json",
        &hermes_tools::mcp::CIMD_REDIRECT_HOSTS,
        &hermes_tools::mcp::CIMD_PORTS,
    )
    .unwrap();
    hermes_tools::mcp::publish_profile_document(&root, &custom).unwrap();
    let gateway = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(gateway).await;
    let anonymous = no_redirect_client();
    let response = anonymous
        .get(format!("{base}/oauth/client-metadata.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    let document = hermes_tools::mcp::CimdDocument::from_json(&body).unwrap();
    assert_eq!(document, custom);
    assert_eq!(
        body["client_id"],
        json!("https://selfhosted.example.test/oauth/client-metadata.json")
    );

    // A corrupt saved document is ignored and the built-in default is served again.
    std::fs::write(hermes_tools::mcp::profile_cimd_path(&root), b"{corrupt").unwrap();
    let response = anonymous
        .get(format!("{base}/oauth/client-metadata.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        hermes_tools::mcp::CimdDocument::from_json(&body).unwrap(),
        hermes_tools::mcp::CimdDocument::hermes_default()
    );
}

#[tokio::test]
async fn dashboard_config_edits_rebind_and_disable_saved_cimd_document() {
    let (_dir, root) = test_root();
    let gateway = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(gateway).await;
    let admin = admin_client();
    let anonymous = no_redirect_client();
    let yaml = |url: &str| {
        format!(
            "model:\n  default: tester-model\nmcp_servers:\n  remote:\n    url: https://mcp.example.test/mcp\n    auth: oauth\n    oauth:\n      client_metadata_url: {url}\n"
        )
    };
    let first = "https://first.example.test/oauth/client-metadata.json";
    let second = "https://second.example.test/oauth/client-metadata.json";
    let put = |yaml_text: String| {
        let admin = admin_client();
        let url = format!("{base}/api/config/raw");
        async move {
            admin
                .put(url)
                .json(&json!({"yaml_text": yaml_text}))
                .send()
                .await
                .unwrap()
        }
    };

    let response = put(yaml(first)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        hermes_tools::mcp::load_profile_document(&root)
            .unwrap()
            .client_id,
        first
    );
    let response = anonymous
        .get(format!("{base}/oauth/client-metadata.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["client_id"], json!(first));

    let response = put(yaml(second)).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        hermes_tools::mcp::load_profile_document(&root)
            .unwrap()
            .client_id,
        second
    );
    let body: Value = anonymous
        .get(format!("{base}/oauth/client-metadata.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["client_id"], json!(second));

    // A direct config edit made outside the dashboard is picked up live by the public route.
    let third = "https://third.example.test/oauth/client-metadata.json";
    std::fs::write(root.join("config.yaml"), yaml(third)).unwrap();
    let body: Value = anonymous
        .get(format!("{base}/oauth/client-metadata.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(body["client_id"], json!(third));

    // Disabling CIMD via a dashboard config edit clears the saved document (default served).
    let disabled = "model:\n  default: tester-model\nmcp_servers:\n  remote:\n    url: https://mcp.example.test/mcp\n    auth: oauth\n    oauth:\n      cimd: false\n";
    let response = put(disabled.to_owned()).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!hermes_tools::mcp::profile_cimd_path(&root).exists());
    let body: Value = anonymous
        .get(format!("{base}/oauth/client-metadata.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        hermes_tools::mcp::CimdDocument::from_json(&body).unwrap(),
        hermes_tools::mcp::CimdDocument::hermes_default()
    );
    let response = admin
        .get(format!("{base}/api/config/raw"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

fn snapshot_event(
    profile: Option<&std::path::Path>,
    server: &str,
    generation: u64,
) -> hermes_tools::mcp::SnapshotEvent {
    hermes_tools::mcp::SnapshotEvent {
        profile: profile.map(std::path::Path::to_path_buf),
        server_name: server.to_owned(),
        change: hermes_tools::mcp::SnapshotChange::Connected,
        snapshot: hermes_tools::mcp::SupervisedServerSnapshot {
            name: server.to_owned(),
            state: hermes_tools::mcp::SupervisorState::Connected,
            generation,
            tools: Vec::new(),
            resources: Vec::new(),
            prompts: Vec::new(),
            error: None,
            reconnect_attempts: 0,
            consecutive_failures: 0,
            circuit_open_until: None,
            session_proven: false,
            park_reason: None,
            parked_probe_failures: 0,
        },
    }
}

async fn wait_for_hub_subscriber(hub: &hermes_tools::mcp::SnapshotHub) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while hub.subscriber_count() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for snapshot stream subscription"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn dashboard_mcp_snapshot_list_requires_auth_and_filters_profile() {
    let (_dir, root) = test_root();
    let (_other_dir, other_root) = test_root();
    let dashboard = dashboard(None);
    let hub = Arc::new(hermes_tools::mcp::SnapshotHub::new());
    dashboard.set_mcp_snapshot_hub(hub.clone());
    let gateway = test_state(&root, dashboard, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(gateway).await;

    hub.publish(snapshot_event(Some(&root), "tester-srv", 3));
    hub.publish(snapshot_event(Some(&other_root), "other-srv", 9));
    hub.publish(snapshot_event(None, "unscoped-srv", 1));

    let anonymous = no_redirect_client();
    let response = anonymous
        .get(format!("{base}/api/mcp/snapshots"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let response = admin_client()
        .get(format!("{base}/api/mcp/snapshots"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["profile"], json!("tester"));
    let snapshots = body["snapshots"].as_array().unwrap();
    let servers: Vec<&str> = snapshots
        .iter()
        .filter_map(|row| row["server"].as_str())
        .collect();
    assert!(servers.contains(&"tester-srv"), "{body}");
    assert!(servers.contains(&"unscoped-srv"), "{body}");
    assert!(!servers.contains(&"other-srv"), "{body}");
    let own = snapshots
        .iter()
        .find(|row| row["server"] == json!("tester-srv"))
        .unwrap();
    assert_eq!(own["change"], json!("connected"));
    assert_eq!(own["state"], json!("connected"));
    assert_eq!(own["generation"], json!(3));
}

#[tokio::test]
async fn dashboard_mcp_snapshot_sse_stream_forwards_profile_frames() {
    let (_dir, root) = test_root();
    let (_other_dir, other_root) = test_root();
    let dashboard = dashboard(None);
    let hub = Arc::new(hermes_tools::mcp::SnapshotHub::new());
    dashboard.set_mcp_snapshot_hub(hub.clone());
    let gateway = test_state(&root, dashboard, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(gateway).await;

    let mut response = admin_client()
        .get(format!("{base}/api/mcp/snapshots/stream"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );
    wait_for_hub_subscriber(&hub).await;

    hub.publish(snapshot_event(Some(&other_root), "other-srv", 8));
    hub.publish(snapshot_event(Some(&root), "tester-srv", 4));

    let mut seen = String::new();
    while !seen.contains("tester-srv") {
        let chunk = tokio::time::timeout(Duration::from_secs(5), response.chunk())
            .await
            .expect("timed out waiting for snapshot SSE frame")
            .unwrap()
            .expect("snapshot SSE stream ended early");
        seen.push_str(&String::from_utf8_lossy(&chunk));
    }
    assert!(seen.starts_with("event: mcp.snapshot\ndata: "), "{seen}");
    assert!(!seen.contains("other-srv"), "{seen}");
    let data = seen
        .trim_start_matches("event: mcp.snapshot\ndata: ")
        .trim();
    let payload: Value = serde_json::from_str(data).unwrap();
    assert_eq!(payload["type"], json!("mcp.snapshot"));
    assert_eq!(payload["event"]["server"], json!("tester-srv"));
    assert_eq!(payload["event"]["generation"], json!(4));
}

#[tokio::test]
async fn dashboard_mcp_snapshot_websocket_stream_forwards_profile_frames() {
    let (_dir, root) = test_root();
    let (_other_dir, other_root) = test_root();
    let dashboard = dashboard(None);
    let hub = Arc::new(hermes_tools::mcp::SnapshotHub::new());
    dashboard.set_mcp_snapshot_hub(hub.clone());
    let gateway = test_state(&root, dashboard, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(gateway).await;

    let (mut socket, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/mcp/snapshots/ws?token={TOKEN}"),
    ))
    .await
    .unwrap();
    wait_for_hub_subscriber(&hub).await;

    hub.publish(snapshot_event(Some(&other_root), "other-srv", 8));
    hub.publish(snapshot_event(None, "unscoped-srv", 2));
    hub.publish(snapshot_event(Some(&root), "tester-srv", 5));

    let mut received = Vec::new();
    while !received
        .iter()
        .any(|text: &String| text.contains("tester-srv"))
    {
        let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
            .await
            .expect("timed out waiting for snapshot WebSocket frame")
            .expect("snapshot WebSocket closed early")
            .unwrap();
        let Message::Text(text) = message else {
            panic!("expected text frame, got {message:?}");
        };
        received.push(text.to_string());
    }
    let joined = received.join("\n");
    assert!(!joined.contains("other-srv"), "{joined}");
    assert!(joined.contains("unscoped-srv"), "{joined}");
    let frame: Value = received
        .iter()
        .filter_map(|text| serde_json::from_str::<Value>(text).ok())
        .find(|value| value["event"]["server"] == json!("tester-srv"))
        .unwrap();
    assert_eq!(frame["type"], json!("mcp.snapshot"));
    assert_eq!(frame["event"]["generation"], json!(5));
    socket.close(None).await.unwrap();
}

#[tokio::test]
async fn dashboard_mcp_snapshot_websocket_rejects_unauthenticated_and_named_ticket_works() {
    let (_dir, root) = test_root();
    let dashboard = dashboard(None);
    let hub = Arc::new(hermes_tools::mcp::SnapshotHub::new());
    dashboard.set_mcp_snapshot_hub(hub.clone());
    let gateway = test_state(&root, dashboard, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(gateway).await;

    assert!(
        tokio_tungstenite::connect_async(ws_url(&base, "/api/mcp/snapshots/ws"))
            .await
            .is_err()
    );
    let response = admin_client()
        .post(format!("{base}/api/auth/ws-ticket"))
        .json(&json!({"socket": "snapshots"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let ticket: Value = response.json().await.unwrap();
    let ticket = ticket["ticket"].as_str().expect("ws ticket field");
    let (mut socket, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/mcp/snapshots/ws?ticket={ticket}"),
    ))
    .await
    .unwrap();
    wait_for_hub_subscriber(&hub).await;
    hub.publish(snapshot_event(Some(&root), "ticket-srv", 1));
    let message = tokio::time::timeout(Duration::from_secs(5), socket.next())
        .await
        .expect("timed out waiting for ticketed snapshot frame")
        .expect("snapshot socket closed")
        .unwrap();
    let Message::Text(text) = message else {
        panic!("expected text frame, got {message:?}");
    };
    let frame: Value = serde_json::from_str(text.as_str()).unwrap();
    assert_eq!(frame["event"]["server"], json!("ticket-srv"));
    socket.close(None).await.unwrap();
}
