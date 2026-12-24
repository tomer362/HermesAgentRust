#![forbid(unsafe_code)]

//! Headless browser OAuth via pasted redirect URL: a loopback fake authorization server, real CLI
//! subprocess reading the printed authorization URL and writing the redirect back on stdin.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hermes_tools::mcp::pkce_s256;
use serde_json::{Value, json};
use tempfile::TempDir;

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
    let mut out = Vec::new();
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

#[derive(Clone, Default)]
struct PasteCliState {
    base: Arc<Mutex<String>>,
    challenge: Arc<Mutex<Option<String>>>,
}

async fn metadata(State(state): State<PasteCliState>) -> Json<Value> {
    let base = state.base.lock().unwrap().clone();
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"]
    }))
}

async fn register(Json(body): Json<Value>) -> Json<Value> {
    Json(json!({
        "client_id": "paste-cli-client",
        "redirect_uris": body["redirect_uris"],
        "grant_types": body["grant_types"],
        "response_types": body["response_types"],
        "token_endpoint_auth_method": "none"
    }))
}

async fn token(State(state): State<PasteCliState>, body: String) -> Response {
    let form = parse_form(&body);
    if form.get("grant_type").map(String::as_str) != Some("authorization_code")
        || form.get("code").map(String::as_str) != Some("cli-paste-code")
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
            .into_response();
    }
    let verifier = form.get("code_verifier").cloned().unwrap_or_default();
    let expected = state.challenge.lock().unwrap().clone();
    if expected.as_deref() != Some(pkce_s256(&verifier).as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
            .into_response();
    }
    Json(json!({
        "access_token": "cli-paste-access",
        "token_type": "Bearer",
        "refresh_token": "cli-paste-refresh",
        "expires_in": 3600
    }))
    .into_response()
}

async fn mcp(Json(message): Json<Value>) -> Json<Value> {
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    match message.get("method").and_then(Value::as_str).unwrap_or("") {
        "initialize" => Json(json!({
            "jsonrpc": "2.0", "id": id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "paste-cli-fake"}
            }
        })),
        "tools/list" => Json(json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"tools": [{"name": "echo", "description": "Echo"}]}
        })),
        _ => Json(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
    }
}

fn spawn_server() -> (String, PasteCliState) {
    let state = PasteCliState::default();
    let app = Router::new()
        .route("/.well-known/oauth-authorization-server", get(metadata))
        .route("/register", post(register))
        .route("/token", post(token))
        .route("/authorize", get(|| async { "authorize" }))
        .route("/mcp", post(mcp))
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

#[test]
fn cli_browser_login_accepts_pasted_redirect_url_when_headless() {
    let (base, state) = spawn_server();
    let temporary = TempDir::new().unwrap();
    let home = temporary.path().join("home");
    let profile = home.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    let config = format!(
        "model:\n  default: safe-model\nmcp_servers:\n  dev:\n    url: {base}/mcp\n    auth: oauth\n    connect_timeout: 5\n    oauth:\n      timeout: 5\n"
    );
    std::fs::write(profile.join("config.yaml"), config).unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&home)
        .arg("--profile")
        .arg("coder")
        .args(["mcp", "login", "dev"])
        .env("HERMES_MCP_NO_BROWSER", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut collected = String::new();
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            collected.push_str(&line);
            collected.push('\n');
            let _ = sender.send(line);
        }
        collected
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut collected = String::new();
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            collected.push_str(&line);
            collected.push('\n');
        }
        collected
    });

    // Wait for the printed authorization URL (bounded so a regression cannot hang CI).
    let mut authorization_url = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match receiver.recv_timeout(remaining.min(Duration::from_millis(500))) {
            Ok(line) => {
                let trimmed = line.trim();
                if (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
                    && trimmed.contains("/authorize?")
                {
                    authorization_url = Some(trimmed.to_owned());
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let authorization_url = authorization_url.expect("CLI did not print an authorization URL");
    let parsed = reqwest::Url::parse(&authorization_url).unwrap();
    let query: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
    *state.challenge.lock().unwrap() = query.get("code_challenge").cloned();
    let paste_state = query.get("state").cloned().unwrap();
    let redirect_uri = query.get("redirect_uri").cloned().unwrap();
    let pasted = format!("{redirect_uri}?code=cli-paste-code&state={paste_state}");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{pasted}\n").as_bytes())
        .unwrap();
    child.stdin.as_mut().unwrap().flush().unwrap();

    let status = child.wait().unwrap();
    let collected = reader.join().unwrap();
    let errors = stderr_reader.join().unwrap();
    let combined = format!("{collected}\n{errors}");
    assert!(status.success(), "{combined}");
    assert!(combined.contains("Authenticated"), "{combined}");
    let tokens_path = profile.join("mcp-tokens").join("dev.json");
    let tokens: Value =
        serde_json::from_str(&std::fs::read_to_string(&tokens_path).unwrap()).unwrap();
    assert_eq!(tokens["access_token"], json!("cli-paste-access"));
    assert_eq!(tokens["hermes_issuer"], json!(base));
    assert!(profile.join("mcp-tokens").join("dev.client.json").exists());
}

#[test]
fn cli_add_auth_oauth_runs_pkce_flow_with_paste_fallback() {
    let (base, state) = spawn_server();
    let temporary = TempDir::new().unwrap();
    let home = temporary.path().join("home");
    let profile = home.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: safe-model\n",
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(&home)
        .arg("--profile")
        .arg("coder")
        .args([
            "mcp",
            "add",
            "dev",
            "--url",
            &format!("{base}/mcp"),
            "--auth",
            "oauth",
            "--connect-timeout",
            "5",
        ])
        .env("HERMES_MCP_NO_BROWSER", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let (sender, receiver) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut collected = String::new();
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            collected.push_str(&line);
            collected.push('\n');
            let _ = sender.send(line);
        }
        collected
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut collected = String::new();
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else { break };
            collected.push_str(&line);
            collected.push('\n');
        }
        collected
    });

    let mut authorization_url = None;
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        match receiver.recv_timeout(remaining.min(Duration::from_millis(500))) {
            Ok(line) => {
                let trimmed = line.trim();
                if (trimmed.starts_with("http://") || trimmed.starts_with("https://"))
                    && trimmed.contains("/authorize?")
                {
                    authorization_url = Some(trimmed.to_owned());
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let authorization_url = authorization_url.expect("CLI did not print an authorization URL");
    let parsed = reqwest::Url::parse(&authorization_url).unwrap();
    let query: HashMap<String, String> = parsed.query_pairs().into_owned().collect();
    *state.challenge.lock().unwrap() = query.get("code_challenge").cloned();
    let paste_state = query.get("state").cloned().unwrap();
    let redirect_uri = query.get("redirect_uri").cloned().unwrap();
    let pasted = format!("{redirect_uri}?code=cli-paste-code&state={paste_state}");
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(format!("{pasted}\n").as_bytes())
        .unwrap();
    child.stdin.as_mut().unwrap().flush().unwrap();
    // Close stdin so the post-login tool-selection prompt accepts its default (enable all).
    drop(child.stdin.take());

    let status = child.wait().unwrap();
    let collected = reader.join().unwrap();
    let errors = stderr_reader.join().unwrap();
    let combined = format!("{collected}\n{errors}");
    assert!(status.success(), "{combined}");
    assert!(combined.contains("Authenticated"), "{combined}");
    assert!(combined.contains("Saved 'dev'"), "{combined}");

    let config: Value = hermes_config::document::parse_document(
        &std::fs::read_to_string(profile.join("config.yaml")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        *hermes_config::document::get_path(&config, "mcp_servers.dev.auth")
            .unwrap()
            .unwrap(),
        json!("oauth")
    );
    assert_eq!(
        *hermes_config::document::get_path(&config, "mcp_servers.dev.enabled")
            .unwrap()
            .unwrap(),
        json!(true)
    );
    let tokens: Value = serde_json::from_str(
        &std::fs::read_to_string(profile.join("mcp-tokens").join("dev.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(tokens["access_token"], json!("cli-paste-access"));
}
