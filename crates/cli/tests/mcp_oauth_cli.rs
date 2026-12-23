use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tempfile::TempDir;

#[derive(Clone)]
struct CliAuthState {
    base: Arc<Mutex<String>>,
    polls: Arc<AtomicUsize>,
    token_counter: Arc<AtomicUsize>,
}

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

async fn device(State(state): State<CliAuthState>) -> Json<Value> {
    let base = state.base.lock().unwrap().clone();
    Json(json!({
        "device_code": "cli-device-code",
        "user_code": "TEST-CODE",
        "verification_uri": format!("{base}/device"),
        "interval": 0.05,
        "expires_in": 5
    }))
}

async fn token(State(state): State<CliAuthState>, body: String) -> Response {
    let form = parse_form(&body);
    if form.get("grant_type").map(String::as_str)
        == Some("urn:ietf:params:oauth:grant-type:device_code")
    {
        let poll = state.polls.fetch_add(1, Ordering::SeqCst);
        if poll == 0 {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "authorization_pending"})),
            )
                .into_response();
        }
        let count = state.token_counter.fetch_add(1, Ordering::SeqCst) + 1;
        return Json(json!({
            "access_token": format!("cli-access-{count}"),
            "token_type": "Bearer",
            "refresh_token": format!("cli-refresh-{count}"),
            "expires_in": 3600
        }))
        .into_response();
    }
    if form.get("grant_type").map(String::as_str) == Some("refresh_token") {
        let count = state.token_counter.fetch_add(1, Ordering::SeqCst) + 1;
        return Json(json!({
            "access_token": format!("cli-access-{count}"),
            "token_type": "Bearer",
            "refresh_token": format!("cli-refresh-{count}"),
            "expires_in": 3600
        }))
        .into_response();
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "unsupported_grant_type"})),
    )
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
                "serverInfo": {"name": "cli-oauth-fake"}
            }
        })),
        "tools/list" => Json(json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"tools": [{"name": "echo", "description": "Echo"}]}
        })),
        "ping" => Json(json!({"jsonrpc": "2.0", "id": id, "result": {}})),
        _ => Json(json!({
            "jsonrpc": "2.0", "id": id,
            "result": {}
        })),
    }
}

fn spawn_auth_server() -> String {
    let state = CliAuthState {
        base: Arc::new(Mutex::new(String::new())),
        polls: Arc::new(AtomicUsize::new(0)),
        token_counter: Arc::new(AtomicUsize::new(0)),
    };
    let app = Router::new()
        .route("/device", get(device).post(device))
        .route("/token", post(token))
        .route("/mcp", post(mcp))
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

fn cli(state: &Path, arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hermes"))
        .arg("--state-dir")
        .arg(state)
        .arg("--profile")
        .arg("coder")
        .args(arguments)
        .output()
        .unwrap()
}

fn seed(state: &Path, config: &str) -> std::path::PathBuf {
    let profile = state.join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(profile.join("config.yaml"), config).unwrap();
    profile
}

#[test]
fn cli_device_login_reauth_and_logout_persist_and_clear_state() {
    let base = spawn_auth_server();
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    let profile = seed(
        &state,
        &format!(
            "model:\n  default: safe-model\nmcp_servers:\n  dev:\n    url: {base}/mcp\n    auth: oauth\n    connect_timeout: 5\n    oauth:\n      client_id: cli-client\n      device_authorization_endpoint: {base}/device\n      token_endpoint: {base}/token\n      timeout: 5\n"
        ),
    );
    let login = cli(&state, &["mcp", "login", "dev", "--flow", "device"]);
    assert!(
        login.status.success(),
        "{}",
        format!(
            "{}{}",
            String::from_utf8_lossy(&login.stdout),
            String::from_utf8_lossy(&login.stderr)
        )
    );
    let stdout = String::from_utf8_lossy(&login.stdout);
    assert!(stdout.contains("TEST-CODE"), "{stdout}");
    assert!(stdout.contains("Authenticated"), "{stdout}");
    let tokens_path = profile.join("mcp-tokens").join("dev.json");
    assert!(tokens_path.exists());
    let tokens: Value =
        serde_json::from_str(&std::fs::read_to_string(&tokens_path).unwrap()).unwrap();
    assert_eq!(tokens["access_token"], json!("cli-access-1"));
    assert!(profile.join("mcp-tokens").join("dev.client.json").exists());

    let reauth = cli(&state, &["mcp", "reauth", "dev", "--flow", "device"]);
    assert!(
        reauth.status.success(),
        "{}",
        format!(
            "{}{}",
            String::from_utf8_lossy(&reauth.stdout),
            String::from_utf8_lossy(&reauth.stderr)
        )
    );
    let tokens: Value =
        serde_json::from_str(&std::fs::read_to_string(&tokens_path).unwrap()).unwrap();
    assert_eq!(tokens["access_token"], json!("cli-access-2"));

    let reauth_all = cli(&state, &["mcp", "reauth", "--all", "--flow", "device"]);
    assert!(
        reauth_all.status.success(),
        "{}",
        format!(
            "{}{}",
            String::from_utf8_lossy(&reauth_all.stdout),
            String::from_utf8_lossy(&reauth_all.stderr)
        )
    );
    let reauth_all_stdout = String::from_utf8_lossy(&reauth_all.stdout);
    assert!(
        reauth_all_stdout.contains("Re-authenticated 1/1 server(s)"),
        "{reauth_all_stdout}"
    );

    let logout = cli(&state, &["mcp", "logout", "dev"]);
    assert!(
        logout.status.success(),
        "{}",
        String::from_utf8_lossy(&logout.stderr)
    );
    assert!(!tokens_path.exists());
    assert!(!profile.join("mcp-tokens").join("dev.client.json").exists());
    let logout_text = String::from_utf8_lossy(&logout.stdout);
    assert!(
        logout_text.contains("Removed OAuth tokens"),
        "{logout_text}"
    );

    let unknown = cli(&state, &["mcp", "login", "missing"]);
    assert!(!unknown.status.success());
    let unknown_text = String::from_utf8_lossy(&unknown.stdout);
    assert!(
        unknown_text.contains("not found in config"),
        "{unknown_text}"
    );
}

#[test]
fn cli_logout_all_handles_no_state() {
    let temporary = TempDir::new().unwrap();
    let state = temporary.path().join("home");
    seed(&state, "model:\n  default: safe-model\n");
    let logout = cli(&state, &["mcp", "logout", "--all"]);
    assert!(logout.status.success());
    let text = String::from_utf8_lossy(&logout.stdout);
    assert!(text.contains("No stored OAuth state"), "{text}");
}
