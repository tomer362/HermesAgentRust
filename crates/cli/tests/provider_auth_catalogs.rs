#![forbid(unsafe_code)]

//! Provider OAuth logins (xAI, MiniMax, Qwen CLI import, OpenRouter), live model catalogs and
//! the model/fallback pickers, all against loopback servers.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Arc, Mutex};

use axum::extract::{Form, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};
use tempfile::tempdir;

fn clean_command(state: &Path, args: &[&str], env: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
    command.env_clear().arg("--state-dir").arg(state).args(args);
    for (key, value) in env {
        command.env(key, value);
    }
    #[cfg(windows)]
    for name in ["SystemRoot", "WINDIR", "TEMP", "TMP", "USERPROFILE"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

async fn hermes(state: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let state: PathBuf = state.to_owned();
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let env: Vec<(String, String)> = env
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    tokio::task::spawn_blocking(move || {
        let env_refs: Vec<(&str, &str)> = env
            .iter()
            .map(|(key, value)| (key.as_str(), value.as_str()))
            .collect();
        let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
        let mut command = clean_command(&state, &arg_refs, &env_refs);
        command.output().unwrap()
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

#[derive(Clone, Default)]
struct XaiState {
    refreshes: Arc<Mutex<Vec<String>>>,
}

async fn serve_xai() -> (String, Arc<Mutex<Vec<String>>>) {
    let refreshes = Arc::new(Mutex::new(Vec::new()));
    let state = XaiState {
        refreshes: refreshes.clone(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let discovery_base = base.clone();
    let app = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || {
                let base = discovery_base.clone();
                async move {
                    Json(json!({
                        "authorization_endpoint": format!("{base}/authorize"),
                        "token_endpoint": format!("{base}/oauth/token"),
                        "device_authorization_endpoint": format!("{base}/oauth2/device/code")
                    }))
                }
            }),
        )
        .route(
            "/oauth2/device/code",
            post(|| async {
                Json(json!({
                    "device_code": "dev-1",
                    "user_code": "ABCD-EFGH",
                    "verification_uri": "https://x.ai/device",
                    "verification_uri_complete": "https://x.ai/device?code=ABCD-EFGH",
                    "expires_in": 30,
                    "interval": 1
                }))
            }),
        )
        .route(
            "/responses",
            post(|| async {
                Json(json!({
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "xai hello"}]
                    }]
                }))
            }),
        )
        .route(
            "/oauth/token",
            post(
                |State(state): State<XaiState>, Form(form): Form<Vec<(String, String)>>| async move {
                    let field = |name: &str| {
                        form.iter()
                            .find(|(key, _)| key == name)
                            .map(|(_, value)| value.clone())
                            .unwrap_or_default()
                    };
                    if field("grant_type") == "refresh_token" {
                        state.refreshes.lock().unwrap().push(field("refresh_token"));
                        return Json(json!({
                            "access_token": "at-refreshed",
                            "refresh_token": "rt-refreshed",
                            "token_type": "Bearer",
                            "expires_in": 3600
                        }));
                    }
                    assert_eq!(field("device_code"), "dev-1");
                    Json(json!({
                        "access_token": "at-login",
                        "refresh_token": "rt-login",
                        "token_type": "Bearer",
                        "expires_in": 3600
                    }))
                },
            ),
        )
        .with_state(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, refreshes)
}

#[tokio::test]
async fn xai_oauth_login_status_refresh_and_logout() {
    let (base, refreshes) = serve_xai().await;
    let state = tempdir().unwrap();
    let env = [
        (
            "HERMES_XAI_OAUTH_DISCOVERY_URL",
            format!("{base}/.well-known/openid-configuration"),
        ),
        ("HERMES_XAI_BASE_URL", format!("{base}/v1")),
    ];
    let env_refs: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let added = ok(&hermes(
        state.path(),
        &[
            "auth",
            "add",
            "xai-oauth",
            "--label",
            "xai-acct",
            "--timeout",
            "5",
        ],
        &env_refs,
    )
    .await);
    assert!(
        added.contains("Added xai-oauth OAuth credential #1: \"xai-acct\""),
        "{added}"
    );
    assert!(added.contains("To continue:"), "{added}");
    let rows = pool_rows(state.path(), "xai-oauth");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["auth_type"], "oauth");
    assert_eq!(rows[0]["source"], "manual:device_code");
    assert_eq!(rows[0]["access_token"], "at-login");
    assert_eq!(rows[0]["refresh_token"], "rt-login");
    assert_eq!(rows[0]["base_url"], format!("{base}/v1"));
    assert_eq!(rows[0]["provider"], "xai-oauth");
    let auth_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(state.path().join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(
        auth_doc["providers"]["xai-oauth"]["tokens"]["access_token"],
        "at-login"
    );
    assert_eq!(auth_doc["active_provider"], "xai-oauth");

    let status = ok(&hermes(state.path(), &["auth", "status", "xai-oauth"], &[]).await);
    assert!(status.contains("xai-oauth: logged in"), "{status}");
    assert!(
        status.contains("  client_id: b1a00492-073a-47ea-816f-4c329264a828"),
        "{status}"
    );
    assert!(
        status.contains(&format!("  api_base_url: {base}/v1")),
        "{status}"
    );

    let refreshed = ok(&hermes(state.path(), &["auth", "refresh", "xai-oauth"], &env_refs).await);
    assert!(
        refreshed.contains("Refreshed xai-oauth credential #1 (xai-acct); status: ok"),
        "{refreshed}"
    );
    assert_eq!(*refreshes.lock().unwrap(), ["rt-login"]);
    let rows = pool_rows(state.path(), "xai-oauth");
    assert_eq!(rows[0]["access_token"], "at-refreshed");
    assert_eq!(rows[0]["refresh_token"], "rt-refreshed");
    let auth_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(state.path().join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(
        auth_doc["providers"]["xai-oauth"]["tokens"]["access_token"],
        "at-refreshed"
    );
    assert_eq!(
        auth_doc["providers"]["xai-oauth"]["tokens"]["refresh_token"],
        "rt-refreshed"
    );

    std::fs::write(
        state.path().join("config.yaml"),
        format!(
            "model:\n  provider: xai-oauth\n  default: grok-4\n  base_url: {base}\n  api_mode: codex_responses\n"
        ),
    )
    .unwrap();
    let chat = hermes(state.path(), &["chat", "-q", "Hi", "--json"], &env_refs).await;
    let stdout = ok(&chat);
    assert!(stdout.contains("xai hello"), "{stdout}");

    let logged_out = ok(&hermes(state.path(), &["auth", "logout", "xai-oauth"], &[]).await);
    assert!(
        logged_out.contains("Logged out of xAI Grok OAuth"),
        "{logged_out}"
    );
    assert!(pool_rows(state.path(), "xai-oauth").is_empty());
    let auth_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(state.path().join("auth.json")).unwrap())
            .unwrap();
    assert!(auth_doc["providers"].get("xai-oauth").is_none());
}

#[tokio::test]
async fn openrouter_oauth_loopback_pkce_adds_api_key_credential() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut buffer = vec![0u8; 8192];
        let size = stream.read(&mut buffer).unwrap();
        let request = String::from_utf8_lossy(&buffer[..size]).into_owned();
        let (head, body) = request.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("POST /keys"), "{head}");
        let payload: Value = serde_json::from_str(body).unwrap();
        assert_eq!(payload["code"], "oc-1");
        assert_eq!(payload["code_challenge_method"], "S256");
        assert!(!payload["code_verifier"].as_str().unwrap().is_empty());
        let body = json!({"key": "sk-or-v1-test-key"}).to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
    });
    let keys_url = format!("http://{address}/keys");
    let state = tempdir().unwrap();
    let env = [
        (
            "HERMES_OPENROUTER_OAUTH_AUTH_URL",
            "http://127.0.0.1:1/auth",
        ),
        ("HERMES_OPENROUTER_OAUTH_KEYS_URL", keys_url.as_str()),
    ];
    let mut child = clean_command(
        state.path(),
        &[
            "auth",
            "add",
            "openrouter",
            "--type",
            "oauth",
            "--label",
            "or-acct",
            "--no-browser",
        ],
        &env,
    )
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut authorize_url = None;
    let mut line = String::new();
    while stdout.read_line(&mut line).unwrap() > 0 {
        let trimmed = line.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            authorize_url = Some(trimmed.to_owned());
            break;
        }
        line.clear();
    }
    let authorize_url = authorize_url.expect("authorize URL was printed");
    let parsed = reqwest::Url::parse(&authorize_url).unwrap();
    let mut callback = None;
    let mut challenge = None;
    for (key, value) in parsed.query_pairs() {
        match key.as_ref() {
            "callback_url" => callback = Some(value.into_owned()),
            "code_challenge" => challenge = Some(value.into_owned()),
            _ => {}
        }
    }
    let callback = callback.expect("callback_url query parameter");
    assert!(challenge.is_some_and(|value| !value.is_empty()));
    assert!(callback.contains("/callback/"));
    // Deliver the browser callback with an authorization code.
    let response = reqwest::get(format!("{callback}?code=oc-1")).await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let mut stderr_reader = child.stderr.take().unwrap();
    let stderr_task = std::thread::spawn(move || {
        let mut text = String::new();
        stderr_reader.read_to_string(&mut text).unwrap();
        text
    });
    let mut rest = String::new();
    stdout.read_to_string(&mut rest).unwrap();
    drop(stdout);
    let status = child.wait().unwrap();
    let stderr = stderr_task.join().unwrap();
    assert!(status.success(), "stdout: {rest}\nstderr: {stderr}");
    let text = rest;
    assert!(
        text.contains("Added openrouter OAuth credential #1: \"or-acct\""),
        "{text}"
    );
    let rows = pool_rows(state.path(), "openrouter");
    assert_eq!(rows[0]["auth_type"], "api_key");
    assert_eq!(rows[0]["source"], "manual:openrouter_pkce");
    assert_eq!(rows[0]["access_token"], "sk-or-v1-test-key");
    assert_eq!(rows[0]["base_url"], "https://openrouter.ai/api/v1");
    server.join().unwrap();
}

#[derive(Clone, Default)]
struct MinimaxState {
    polls: Arc<Mutex<usize>>,
    refreshes: Arc<Mutex<Vec<String>>>,
}

async fn serve_minimax() -> (String, MinimaxState) {
    let state = MinimaxState::default();
    let app = Router::new()
        .route(
            "/oauth/code",
            post(|Form(form): Form<Vec<(String, String)>>| async move {
                let field = |name: &str| {
                    form.iter()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| value.clone())
                        .unwrap_or_default()
                };
                assert_eq!(field("client_id"), "78257093-7e40-4613-99e0-527b14b39113");
                assert_eq!(field("scope"), "group_id profile model.completion");
                assert_eq!(field("code_challenge_method"), "S256");
                Json(json!({
                    "user_code": "UC-1",
                    "verification_uri": "https://minimax.test/verify",
                    "expired_in": 30,
                    "state": field("state")
                }))
            }),
        )
        .route(
            "/oauth/token",
            post(
                |State(state): State<MinimaxState>, Form(form): Form<Vec<(String, String)>>| async move {
                    let field = |name: &str| {
                        form.iter()
                            .find(|(key, _)| key == name)
                            .map(|(_, value)| value.clone())
                            .unwrap_or_default()
                    };
                    if field("grant_type") == "refresh_token" {
                        state.refreshes.lock().unwrap().push(field("refresh_token"));
                        return Json(json!({
                            "status": "success",
                            "access_token": "at-refreshed",
                            "refresh_token": "rt-refreshed",
                            "expired_in": 3600
                        }));
                    }
                    let mut polls = state.polls.lock().unwrap();
                    *polls += 1;
                    if *polls == 1 {
                        return Json(json!({"status": "pending"}));
                    }
                    Json(json!({
                        "status": "success",
                        "access_token": "at-login",
                        "refresh_token": "rt-login",
                        "expired_in": 3600,
                        "token_type": "Bearer"
                    }))
                },
            ),
        )
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), state)
}

#[tokio::test]
async fn minimax_oauth_login_refreshes_and_serves_anthropic_chat() {
    let (base, state) = serve_minimax().await;
    let work = tempdir().unwrap();
    let portal = base.clone();
    let inference = format!("{base}/anthropic");
    let env = [
        ("HERMES_MINIMAX_OAUTH_PORTAL_URL", portal.as_str()),
        ("HERMES_MINIMAX_OAUTH_INFERENCE_URL", inference.as_str()),
        ("HERMES_MINIMAX_OAUTH_POLL_SECONDS", "0.01"),
    ];
    let added = ok(&hermes(
        work.path(),
        &["auth", "add", "minimax-oauth", "--label", "minimax-acct"],
        &env,
    )
    .await);
    assert!(added.contains("MiniMax OAuth login successful"), "{added}");
    assert!(
        added.contains("Added minimax-oauth OAuth credential #1: \"minimax-acct\""),
        "{added}"
    );
    assert_eq!(*state.polls.lock().unwrap(), 2);
    let rows = pool_rows(work.path(), "minimax-oauth");
    assert_eq!(rows[0]["auth_type"], "oauth");
    assert_eq!(rows[0]["source"], "manual:minimax_oauth");
    assert_eq!(rows[0]["base_url"], inference);
    assert_eq!(rows[0]["access_token"], "at-login");
    assert_eq!(rows[0]["refresh_token"], "rt-login");
    let auth_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(work.path().join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(
        auth_doc["providers"]["minimax-oauth"]["access_token"],
        "at-login"
    );
    assert_eq!(
        auth_doc["providers"]["minimax-oauth"]["inference_base_url"],
        inference
    );

    let status = ok(&hermes(work.path(), &["auth", "status", "minimax-oauth"], &[]).await);
    assert!(status.contains("minimax-oauth: logged in"), "{status}");
    assert!(
        status.contains("  client_id: 78257093-7e40-4613-99e0-527b14b39113"),
        "{status}"
    );

    let refreshed = ok(&hermes(work.path(), &["auth", "refresh", "minimax-oauth"], &env).await);
    assert!(
        refreshed.contains("Refreshed minimax-oauth credential #1 (minimax-acct); status: ok"),
        "{refreshed}"
    );
    assert_eq!(*state.refreshes.lock().unwrap(), ["rt-login"]);
    let rows = pool_rows(work.path(), "minimax-oauth");
    assert_eq!(rows[0]["access_token"], "at-refreshed");
    assert_eq!(rows[0]["refresh_token"], "rt-refreshed");
    let auth_doc: Value =
        serde_json::from_str(&std::fs::read_to_string(work.path().join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(
        auth_doc["providers"]["minimax-oauth"]["access_token"],
        "at-refreshed"
    );
    assert_eq!(
        auth_doc["providers"]["minimax-oauth"]["refresh_token"],
        "rt-refreshed"
    );
}

#[tokio::test]
async fn qwen_cli_credentials_import_refresh_and_discontinued_error() {
    let token_app = Router::new().route(
        "/token",
        post(|body: String| async move {
            assert!(body.contains("refresh_token=rt-old"), "{body}");
            Json(json!({
                "access_token": "at-new",
                "refresh_token": "rt-new",
                "expires_in": 3600,
                "resource_url": "portal.qwen.ai"
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, token_app).await.unwrap() });
    let work = tempdir().unwrap();
    let auth_file = work.path().join("qwen-oauth.json");
    let expiry = chrono::Utc::now().timestamp_millis() + 3_600_000;
    std::fs::write(
        &auth_file,
        json!({
            "access_token": "at-old",
            "refresh_token": "rt-old",
            "expiry_date": expiry,
            "token_type": "Bearer",
            "resource_url": "portal.qwen.ai"
        })
        .to_string(),
    )
    .unwrap();
    let base = format!("http://{address}/v1");
    let token_url = format!("http://{address}/token");
    let env = [
        ("HERMES_QWEN_CLI_AUTH_PATH", auth_file.to_str().unwrap()),
        ("HERMES_QWEN_BASE_URL", base.as_str()),
        ("HERMES_QWEN_OAUTH_TOKEN_URL", token_url.as_str()),
    ];
    let added = ok(&hermes(
        work.path(),
        &["auth", "add", "qwen-oauth", "--label", "qwen-acct"],
        &env,
    )
    .await);
    assert!(
        added.contains("Added qwen-oauth OAuth credential #1: \"qwen-acct\""),
        "{added}"
    );
    let rows = pool_rows(work.path(), "qwen-oauth");
    assert_eq!(rows[0]["source"], "manual:qwen_cli");
    assert_eq!(rows[0]["base_url"], base);
    assert_eq!(rows[0]["access_token"], "at-old");

    let refreshed = ok(&hermes(work.path(), &["auth", "refresh", "qwen-oauth"], &env).await);
    assert!(
        refreshed.contains("Refreshed qwen-oauth credential #1 (qwen-acct); status: ok"),
        "{refreshed}"
    );
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(&auth_file).unwrap()).unwrap();
    assert_eq!(saved["access_token"], "at-new");
    assert_eq!(saved["refresh_token"], "rt-new");
    assert_eq!(
        pool_rows(work.path(), "qwen-oauth")[0]["access_token"],
        "at-new"
    );

    let missing = work.path().join("missing.json");
    let missing_env = [("HERMES_QWEN_CLI_AUTH_PATH", missing.to_str().unwrap())];
    let failed = hermes(
        work.path(),
        &["auth", "add", "qwen-oauth", "--label", "nope"],
        &missing_env,
    )
    .await;
    assert!(!failed.status.success());
    let stderr = String::from_utf8_lossy(&failed.stderr);
    assert!(stderr.contains("discontinued"), "{stderr}");
}

async fn serve_catalog(models: Arc<Mutex<Vec<String>>>) -> String {
    let app = Router::new().route(
        "/v1/models",
        get(move |headers: axum::http::HeaderMap| {
            let models = models.clone();
            async move {
                assert_eq!(
                    headers
                        .get("authorization")
                        .and_then(|value| value.to_str().ok()),
                    Some("Bearer sk-live-test")
                );
                let ids = models.lock().unwrap().clone();
                Json(json!({
                    "data": ids
                        .into_iter()
                        .map(|id| json!({"id": id}))
                        .collect::<Vec<_>>()
                }))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

#[tokio::test]
async fn model_json_and_picker_use_live_catalog_and_cache_until_refresh() {
    let models = Arc::new(Mutex::new(vec![
        "live-one".to_owned(),
        "live-two".to_owned(),
    ]));
    let base = serve_catalog(models.clone()).await;
    let state = tempdir().unwrap();
    let profile = state.path().join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: old-model\n  provider: deepseek\n",
    )
    .unwrap();
    let base_url = format!("{base}/v1");
    let env = [
        ("DEEPSEEK_API_KEY", "sk-live-test"),
        ("DEEPSEEK_BASE_URL", base_url.as_str()),
    ];

    let listed = ok(&hermes(
        state.path(),
        &["--profile", "coder", "model", "--json"],
        &env,
    )
    .await);
    let data: Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(data["model"], "old-model");
    assert_eq!(data["provider"], "deepseek");
    let row = data["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "deepseek")
        .unwrap();
    let listed_models = row["models"].as_array().unwrap();
    assert!(
        listed_models.iter().any(|model| model == "live-one"),
        "{row}"
    );
    assert!(
        listed_models.iter().any(|model| model == "live-two"),
        "{row}"
    );
    assert_eq!(row["authenticated"], true);
    assert_eq!(row["is_current"], true);
    let cache: Value = serde_json::from_str(
        &std::fs::read_to_string(profile.join("provider_models_cache.json")).unwrap(),
    )
    .unwrap();
    let cached_models = cache["deepseek"]["models"].as_array().unwrap();
    assert!(cached_models.iter().any(|model| model == "live-one"));

    // Cached result is served without a probe; --refresh clears and re-fetches.
    models.lock().unwrap().extend(["live-three".to_owned()]);
    let cached = ok(&hermes(
        state.path(),
        &["--profile", "coder", "model", "--json"],
        &env,
    )
    .await);
    let cached: Value = serde_json::from_str(&cached).unwrap();
    let row = cached["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "deepseek")
        .unwrap();
    assert!(
        !row["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "live-three"),
        "cached: {cached}"
    );
    let refreshed = ok(&hermes(
        state.path(),
        &["--profile", "coder", "model", "--refresh", "--json"],
        &env,
    )
    .await);
    let refreshed: Value = serde_json::from_str(&refreshed).unwrap();
    let row = refreshed["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["slug"] == "deepseek")
        .unwrap();
    assert!(
        row["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m == "live-three"),
        "{refreshed}"
    );

    // Interactive picker: current provider row is first, then first live model.
    let mut child = clean_command(state.path(), &["--profile", "coder", "model"], &env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"1\n1\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let text = ok(&output);
    assert!(text.contains("Select a provider:"), "{text}");
    assert!(text.contains("1. DeepSeek (deepseek)"), "{text}");
    assert!(text.contains("live-one"), "{text}");
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("default: deepseek-flash"), "{config}");
    assert!(config.contains("provider: deepseek"), "{config}");
    assert!(
        config.contains(&format!("base_url: {base_url}")),
        "{config}"
    );
}

#[tokio::test]
async fn fallback_add_appends_selection_without_changing_the_primary_route() {
    let models = Arc::new(Mutex::new(vec!["live-one".to_owned()]));
    let base = serve_catalog(models).await;
    let state = tempdir().unwrap();
    let profile = state.path().join("profiles").join("coder");
    std::fs::create_dir_all(&profile).unwrap();
    std::fs::write(
        profile.join("config.yaml"),
        "model:\n  default: primary-model\n  provider: deepseek\n",
    )
    .unwrap();
    let base_url = format!("{base}/v1");
    let env = [
        ("DEEPSEEK_API_KEY", "sk-live-test"),
        ("DEEPSEEK_BASE_URL", base_url.as_str()),
    ];
    let mut child = clean_command(
        state.path(),
        &["--profile", "coder", "fallback", "add"],
        &env,
    )
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
    child.stdin.take().unwrap().write_all(b"1\n1\n").unwrap();
    let output = child.wait_with_output().unwrap();
    let text = ok(&output);
    assert!(
        text.contains("Added fallback: deepseek-flash  (via deepseek)"),
        "{text}"
    );
    let config = std::fs::read_to_string(profile.join("config.yaml")).unwrap();
    assert!(config.contains("default: primary-model"), "{config}");
    assert!(config.contains("provider: deepseek"), "{config}");
    assert!(config.contains("fallback_providers:"), "{config}");
    assert!(config.contains("model: deepseek-flash"), "{config}");

    let checked = ok(&hermes(
        state.path(),
        &["--profile", "coder", "fallback", "check", "--json"],
        &env,
    )
    .await);
    let data: Value = serde_json::from_str(&checked).unwrap();
    assert_eq!(data["results"][0]["provider"], "deepseek");
    assert_eq!(data["results"][0]["ready"], true);
}
