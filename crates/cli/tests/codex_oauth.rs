#![forbid(unsafe_code)]

//! Codex OAuth login/refresh through the CLI and pooled token use.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use axum::extract::Form;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use tempfile::tempdir;

#[derive(Default)]
struct Fake {
    refreshes: Mutex<Vec<String>>,
}

async fn token(
    axum::extract::State(fake): axum::extract::State<Arc<Fake>>,
    Form(form): Form<Vec<(String, String)>>,
) -> Json<Value> {
    let field = |name: &str| {
        form.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .unwrap_or_default()
    };
    match field("grant_type").as_str() {
        "authorization_code" => {
            assert_eq!(field("code"), "ac-1");
            assert_eq!(field("code_verifier"), "cv-1");
            assert_eq!(field("client_id"), "app_EMoamEEZ73f0CkXaXp7hrann");
            Json(json!({"access_token": "at-login", "refresh_token": "rt-login"}))
        }
        "refresh_token" => {
            let presented = field("refresh_token");
            assert_eq!(presented, "rt-login");
            fake.refreshes.lock().unwrap().push(presented);
            Json(json!({"access_token": "at-refreshed", "refresh_token": "rt-refreshed"}))
        }
        other => panic!("unexpected grant {other}"),
    }
}

async fn serve(fake: Arc<Fake>) -> (String, String) {
    let app = Router::new()
        .route(
            "/api/accounts/deviceauth/usercode",
            post(|| async {
                Json(json!({
                    "user_code": "ABCD-EFGH",
                    "device_auth_id": "da-1",
                    "interval": "1",
                }))
            }),
        )
        .route(
            "/api/accounts/deviceauth/token",
            post(|| async { Json(json!({"authorization_code": "ac-1", "code_verifier": "cv-1"})) }),
        )
        .route("/oauth/token", post(token))
        .with_state(fake);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (
        format!("http://{address}"),
        format!("http://{address}/oauth/token"),
    )
}

async fn hermes(state: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let state: PathBuf = state.to_owned();
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let env: Vec<(String, String)> = env
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    tokio::task::spawn_blocking(move || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
        command.env_clear().arg("--state-dir").arg(&state);
        for (key, value) in env {
            command.env(key, value);
        }
        #[cfg(windows)]
        for name in ["SystemRoot", "WINDIR"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
        command.args(&args).output().unwrap()
    })
    .await
    .unwrap()
}

fn ok(output: &Output) -> String {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn pool_rows(state: &Path, provider: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(state.join("auth.json")).unwrap();
    let document: Value = serde_json::from_str(&text).unwrap();
    document["credential_pool"][provider]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn codex_device_login_refreshes_and_serves_chat() {
    let fake = Arc::new(Fake::default());
    let (issuer, token_url) = serve(fake.clone()).await;
    let state = tempdir().unwrap();
    let env = [
        ("HERMES_CODEX_ISSUER", issuer.as_str()),
        ("HERMES_CODEX_TOKEN_URL", token_url.as_str()),
    ];
    let added = ok(&hermes(
        state.path(),
        &["auth", "add", "openai-codex", "--label", "codex-acct"],
        &env,
    )
    .await);
    assert!(
        added.contains("Added openai-codex OAuth credential #1: \"codex-acct\""),
        "{added}"
    );
    assert!(
        added.contains("To continue, follow these steps:"),
        "{added}"
    );
    let rows = pool_rows(state.path(), "openai-codex");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["auth_type"], "oauth");
    assert_eq!(rows[0]["source"], "manual:device_code");
    assert_eq!(rows[0]["access_token"], "at-login");
    assert_eq!(rows[0]["refresh_token"], "rt-login");
    assert_eq!(rows[0]["base_url"], "https://chatgpt.com/backend-api/codex");
    assert_eq!(rows[0]["auth_mode"], "chatgpt");
    assert_eq!(rows[0]["provider"], "openai-codex");

    let refreshed = ok(&hermes(state.path(), &["auth", "refresh", "openai-codex"], &env).await);
    assert_eq!(
        refreshed,
        "Refreshed openai-codex credential #1 (codex-acct); status: ok\n"
    );
    assert_eq!(*fake.refreshes.lock().unwrap(), ["rt-login"]);
    let rows = pool_rows(state.path(), "openai-codex");
    assert_eq!(rows[0]["access_token"], "at-refreshed");
    assert_eq!(rows[0]["refresh_token"], "rt-refreshed");

    // A chat route that configures openai-codex leases the refreshed pool credential.
    let seen_auth = Arc::new(Mutex::new(Vec::<String>::new()));
    let captured = seen_auth.clone();
    let app = Router::new().route(
        "/v1/responses",
        post(move |headers: axum::http::HeaderMap, Json(_body): Json<Value>| {
            let captured = captured.clone();
            async move {
                captured.lock().unwrap().push(
                    headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("")
                        .to_owned(),
                );
                Json(json!({
                    "status": "completed",
                    "output": [{"type":"message","role":"assistant","content":[{"type":"output_text","text":"codex hello"}]}],
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    std::fs::write(
        state.path().join("config.yaml"),
        format!(
            "model:\n  provider: openai-codex\n  default: gpt-5.4\n  base_url: http://{address}/v1\n  api_mode: codex_responses\n"
        ),
    )
    .unwrap();
    let chat = hermes(state.path(), &["chat", "-q", "Hi", "--json"], &[]).await;
    let stdout = ok(&chat);
    assert!(stdout.contains("codex hello"), "{stdout}");
    assert_eq!(
        *seen_auth.lock().unwrap(),
        ["Bearer at-refreshed".to_owned()]
    );
}
