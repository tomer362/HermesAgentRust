#![forbid(unsafe_code)]

//! Cross-profile shared MCP connection adoption: identity digests, per-profile trust/tool
//! policy, `identity_header` resolution, and refusal once the owner's identity changes.

use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use hermes_tools::mcp::{
    McpSelection, cached_session_statuses, parse_servers, parse_servers_with,
    parse_servers_with_profile, session_tools, shutdown_sessions,
};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct HttpState {
    initializations: Arc<AtomicUsize>,
    calls: Arc<Mutex<Vec<(String, String, String)>>>,
}

fn request_header(headers: &HeaderMap) -> String {
    if let Some(value) = headers
        .get("x-hermes-profile")
        .and_then(|v| v.to_str().ok())
    {
        return format!("profile={value}");
    }
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

async fn mcp_handler(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return StatusCode::ACCEPTED.into_response();
    };
    let Some(id) = message.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    let header = request_header(&headers);
    match method {
        "initialize" => {
            state.initializations.fetch_add(1, Ordering::SeqCst);
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {"listChanged": true}},
                    "serverInfo": {"name": "shared-http", "version": "0.1"}
                }
            }))
            .into_response()
        }
        "tools/list" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"tools": [
                {"name": "echo", "description": "Echo", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}},
                {"name": "read", "description": "Read", "inputSchema": {"type": "object"}, "annotations": {"readOnlyHint": true}}
            ]}
        }))
        .into_response(),
        "tools/call" => {
            let name = message
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            state
                .calls
                .lock()
                .unwrap()
                .push((name.clone(), header.clone(), String::new()));
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"content": [{"type": "text", "text": format!("called:{name}:{header}")}]}
            }))
            .into_response()
        }
        "ping" => Json(json!({"jsonrpc": "2.0", "id": id, "result": {}})).into_response(),
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "Method not found"}
        }))
        .into_response(),
    }
}

fn spawn_http_server() -> (String, HttpState) {
    let state = HttpState::default();
    let app = Router::new()
        .route("/mcp", post(mcp_handler))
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
    (format!("{}/mcp", receiver.recv().unwrap()), state)
}

fn write_config(profile: &Path, url: &str, extra: &str) {
    std::fs::create_dir_all(profile).unwrap();
    let body = format!(
        "model:\n  default: tester\nmcp_servers:\n  shared:\n    url: {}\n    connect_timeout: 5\n    timeout: 5\n{}",
        json!(url),
        extra
    );
    std::fs::write(profile.join("config.yaml"), body).unwrap();
}

async fn tools_for(profile: &Path) -> Vec<hermes_tools::mcp::McpTool> {
    let session = session_tools(profile, &McpSelection::Configured(None)).await;
    assert!(session.problems.is_empty(), "{:?}", session.problems);
    session.tools
}

fn find_tool<'a>(
    tools: &'a [hermes_tools::mcp::McpTool],
    raw_name: &str,
) -> &'a hermes_tools::mcp::McpTool {
    tools
        .iter()
        .find(|tool| tool.raw_name() == raw_name)
        .unwrap_or_else(|| panic!("missing tool {raw_name}"))
}

#[tokio::test]
async fn shared_connection_adoption_identity_trust_and_lifecycle() {
    let workspace = tempfile::tempdir().unwrap();
    let default_home = workspace.path().join("home");
    let worker_home = workspace.path().join("profiles").join("worker");

    // 1. Same non-OAuth HTTP config across profiles adopts one live connection; a changed owner
    // identity refuses the previously adopted tool and the adopter opens its own connection.
    let (url, state) = spawn_http_server();
    write_config(&default_home, &url, "");
    write_config(&worker_home, &url, "");
    let owner_tools = tools_for(&default_home).await;
    assert_eq!(state.initializations.load(Ordering::SeqCst), 1);
    let adopter_tools = tools_for(&worker_home).await;
    assert_eq!(
        state.initializations.load(Ordering::SeqCst),
        1,
        "matching profile config must adopt the owner's connection"
    );
    assert_eq!(
        owner_tools[0].client().unwrap().as_ref() as *const _,
        adopter_tools[0].client().unwrap().as_ref() as *const _,
        "adopted tools must dispatch on the owner's live client"
    );
    let owner_echo = find_tool(&owner_tools, "echo").clone();
    let adopted_echo = find_tool(&adopter_tools, "echo").clone();
    let reply = owner_echo.call_for_model(&json!({})).await;
    assert!(reply.contains("called:echo"), "{reply}");
    let reply = adopted_echo.call_for_model(&json!({})).await;
    assert!(reply.contains("called:echo"), "{reply}");
    assert_eq!(state.calls.lock().unwrap().len(), 2);
    let status = cached_session_statuses(&worker_home);
    assert_eq!(status["shared"].status, "connected");
    assert_eq!(status["shared"].tools, 2);
    assert!(status["shared"].connected);

    // Owner reconnects with another identity (changed header): adopters detach fail-closed.
    write_config(
        &default_home,
        &url,
        "    headers:\n      Authorization: Bearer changed\n",
    );
    let _new_owner_tools = tools_for(&default_home).await;
    assert_eq!(state.initializations.load(Ordering::SeqCst), 2);
    let refused = adopted_echo.call_for_model(&json!({})).await;
    assert!(refused.contains("NOT run"), "{refused}");
    assert_eq!(
        state.calls.lock().unwrap().len(),
        2,
        "a lapsed adoption must not reach the server"
    );
    // The adopter's next refresh opens its own connection with its own identity.
    let reconnected_adopter = tools_for(&worker_home).await;
    assert_eq!(state.initializations.load(Ordering::SeqCst), 3);
    let reply = find_tool(&reconnected_adopter, "echo")
        .call_for_model(&json!({}))
        .await;
    assert!(reply.contains("called:echo"), "{reply}");

    // 2. Differing credentials/headers are separate connection identities (never borrowed).
    let (url2, state2) = spawn_http_server();
    let a_home = workspace.path().join("profiles").join("a");
    let b_home = workspace.path().join("profiles").join("b");
    write_config(
        &a_home,
        &url2,
        "    headers:\n      Authorization: Bearer A\n",
    );
    write_config(
        &b_home,
        &url2,
        "    headers:\n      Authorization: Bearer B\n",
    );
    let a_tools = tools_for(&a_home).await;
    let b_tools = tools_for(&b_home).await;
    assert_eq!(state2.initializations.load(Ordering::SeqCst), 2);
    let _ = find_tool(&a_tools, "echo").call_for_model(&json!({})).await;
    let _ = find_tool(&b_tools, "echo").call_for_model(&json!({})).await;
    let mut headers: Vec<String> = state2
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(_, header, _)| header.clone())
        .collect();
    headers.sort();
    assert_eq!(headers, ["Bearer A", "Bearer B"]);

    // 3. `identity_header: profile` resolves per profile, so both profiles get their own
    // connection tagged with their profile name.
    let (url3, state3) = spawn_http_server();
    let default3 = workspace.path().join("home3");
    let worker3 = workspace.path().join("profiles").join("worker3");
    let profile_header =
        "    identity_header:\n      name: X-Hermes-Profile\n      value_from: profile\n";
    write_config(&default3, &url3, profile_header);
    write_config(&worker3, &url3, profile_header);
    let first = tools_for(&default3).await;
    let second = tools_for(&worker3).await;
    assert_eq!(state3.initializations.load(Ordering::SeqCst), 2);
    let _ = find_tool(&first, "echo").call_for_model(&json!({})).await;
    let _ = find_tool(&second, "echo").call_for_model(&json!({})).await;
    let mut headers: Vec<String> = state3
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|(_, header, _)| header.clone())
        .collect();
    headers.sort();
    assert_eq!(headers, ["profile=default", "profile=worker3"]);

    // 4. Trust is the consuming profile's policy: an untrusted adopter still gates write-capable
    // tools while read-only hints stay ungated.
    let (url4, state4) = spawn_http_server();
    let full_home = workspace.path().join("full");
    let untrusted_home = workspace.path().join("untrusted");
    write_config(&full_home, &url4, "    trust: full\n");
    write_config(&untrusted_home, &url4, "    trust: untrusted\n");
    let full_tools = tools_for(&full_home).await;
    let untrusted_tools = tools_for(&untrusted_home).await;
    assert_eq!(state4.initializations.load(Ordering::SeqCst), 1);
    assert!(!find_tool(&full_tools, "echo").requires_approval());
    assert!(find_tool(&untrusted_tools, "echo").requires_approval());
    assert!(!find_tool(&untrusted_tools, "read").requires_approval());

    shutdown_sessions();
    assert_eq!(
        state4.initializations.load(Ordering::SeqCst),
        1,
        "shutdown itself must not reconnect"
    );
}

#[test]
fn identity_header_config_resolution_validation_and_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let worker = dir.path().join("profiles").join("workbot");
    std::fs::create_dir_all(&worker).unwrap();

    let source = r#"
mcp_servers:
  remote:
    url: https://example.test/mcp
    identity_header:
      name: X-User-Id
      value: alice
  explicit:
    url: https://example.test/mcp
    headers:
      x-user-id: explicit-wins
    identity_header:
      name: X-User-Id
      value: alice
  invalid:
    url: https://example.test/mcp
    identity_header:
      value: alice
  stdio:
    command: npx
    identity_header:
      name: X-User-Id
      value: alice
"#;
    let servers = parse_servers(source);
    assert_eq!(
        servers["remote"]
            .headers
            .get("X-User-Id")
            .map(String::as_str),
        Some("alice")
    );
    assert_eq!(
        servers["explicit"]
            .headers
            .get("x-user-id")
            .map(String::as_str),
        Some("explicit-wins")
    );
    assert!(!servers["explicit"].headers.contains_key("X-User-Id"));
    assert!(!servers["invalid"].headers.contains_key("X-User-Id"));
    assert!(servers["stdio"].headers.is_empty());

    let profile_source = r#"
mcp_servers:
  remote:
    url: https://example.test/mcp
    identity_header:
      name: X-Hermes-Profile
      value_from: profile
"#;
    let servers =
        parse_servers_with_profile(Some(&worker), profile_source, &|_| None, None).unwrap();
    assert_eq!(
        servers["remote"]
            .headers
            .get("X-Hermes-Profile")
            .map(String::as_str),
        Some("workbot")
    );
    let default_servers = parse_servers_with(profile_source, &|_| None, None);
    assert_eq!(
        default_servers["remote"]
            .headers
            .get("X-Hermes-Profile")
            .map(String::as_str),
        Some("default")
    );
}
