#![forbid(unsafe_code)]

//! Provider auth completion flows against loopback servers: Nous singleton/shared-store login,
//! import, refresh, status, logout and stored-token routing; Codex CLI token import, refresh
//! self-heal and workspace guard; Anthropic Claude Code ambient status.

use std::path::Path;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use tempfile::tempdir;

#[derive(Default)]
struct Portal {
    device_requests: Mutex<Vec<Vec<(String, String)>>>,
    polls: Mutex<usize>,
    refreshes: Mutex<Vec<String>>,
    reject_refresh: AtomicBool,
    model_keys: Mutex<Vec<String>>,
}

fn field(form: &[(String, String)], name: &str) -> String {
    form.iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
        .unwrap_or_default()
}

async fn device_code(
    State(portal): State<Arc<Portal>>,
    Form(form): Form<Vec<(String, String)>>,
) -> Json<Value> {
    portal.device_requests.lock().unwrap().push(form);
    Json(json!({
        "device_code": "dev-123",
        "user_code": "ABCD-EFGH",
        "verification_uri": "https://portal.test/device",
        "verification_uri_complete": "https://portal.test/device?code=ABCD-EFGH",
        "expires_in": 30,
        "interval": 1,
    }))
}

async fn token(
    State(portal): State<Arc<Portal>>,
    headers: HeaderMap,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    let grant = field(&form, "grant_type");
    if grant == "refresh_token" {
        let presented = headers
            .get("x-nous-refresh-token")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let mut refreshes = portal.refreshes.lock().unwrap();
        refreshes.push(presented);
        if portal.reject_refresh.load(Ordering::SeqCst) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "revoked"})),
            )
                .into_response();
        }
        let count = refreshes.len();
        return Json(json!({
            "access_token": format!("access-refreshed-{count}"),
            "refresh_token": format!("refresh-{count}"),
            "expires_in": 3600,
            "token_type": "Bearer",
            "refresh_token_expires_in": 7200,
        }))
        .into_response();
    }
    let mut polls = portal.polls.lock().unwrap();
    *polls += 1;
    if *polls == 1 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "authorization_pending"})),
        )
            .into_response();
    }
    Json(json!({
        "access_token": "access-login",
        "refresh_token": "refresh-login",
        "expires_in": 3600,
        "token_type": "Bearer",
        "refresh_token_expires_in": 7200,
    }))
    .into_response()
}

async fn completions(State(portal): State<Arc<Portal>>, headers: HeaderMap) -> Json<Value> {
    portal.model_keys.lock().unwrap().push(
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned(),
    );
    Json(json!({
        "choices": [{
            "finish_reason": "stop",
            "message": {"role": "assistant", "content": "nous hello"}
        }]
    }))
}

async fn serve_portal() -> (String, Arc<Portal>) {
    let portal = Arc::new(Portal::default());
    let app = Router::new()
        .route("/api/oauth/device/code", post(device_code))
        .route("/api/oauth/token", post(token))
        .route("/v1/chat/completions", post(completions))
        .with_state(portal.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), portal)
}

async fn serve_codex_issuer() -> (String, Arc<Mutex<Vec<String>>>) {
    let refreshes = Arc::new(Mutex::new(Vec::new()));
    let seen = refreshes.clone();
    let app = Router::new().route(
        "/oauth/token",
        post(move |Form(form): Form<Vec<(String, String)>>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(field(&form, "refresh_token"));
                (
                    StatusCode::BAD_REQUEST,
                    Json(json!({"error": "invalid_grant"})),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}/oauth/token"), refreshes)
}

async fn hermes(state: &Path, args: &[&str], env: &[(&str, &str)]) -> Output {
    let state = state.to_path_buf();
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    let env: Vec<(String, String)> = env
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    tokio::task::spawn_blocking(move || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
        command
            .env_clear()
            .arg("--state-dir")
            .arg(&state)
            .args(&args)
            .stdin(std::process::Stdio::null());
        for (key, value) in env {
            command.env(key, value);
        }
        #[cfg(windows)]
        for name in ["SystemRoot", "WINDIR", "TEMP", "TMP", "USERPROFILE"] {
            if let Some(value) = std::env::var_os(name) {
                command.env(name, value);
            }
        }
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

fn auth_doc(state: &Path) -> Value {
    serde_json::from_str(&std::fs::read_to_string(state.join("auth.json")).unwrap()).unwrap()
}

fn pool_rows(state: &Path, provider: &str) -> Vec<Value> {
    auth_doc(state)["credential_pool"][provider]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn nous_login_persists_singleton_and_shared_store_refreshes_and_logs_out() {
    let (base, portal) = serve_portal().await;
    let work = tempdir().unwrap();
    std::fs::write(
        work.path().join("config.yaml"),
        "model:\n  provider: nous\n  default: hermes-model\n",
    )
    .unwrap();
    let inference = format!("{base}/v1");
    let added = ok(&hermes(
        work.path(),
        &[
            "auth",
            "add",
            "nous",
            "--portal-url",
            &base,
            "--inference-url",
            &inference,
            "--client-id",
            "custom-client",
            "--scope",
            "inference:invoke custom",
            "--label",
            "nous-acct",
        ],
        &[],
    )
    .await);
    assert!(
        added.contains("Saved nous OAuth device-code credentials: \"nous-acct\""),
        "{added}"
    );
    let sent = portal.device_requests.lock().unwrap().clone();
    assert_eq!(field(&sent[0], "client_id"), "custom-client");
    assert_eq!(field(&sent[0], "scope"), "inference:invoke custom");
    assert_eq!(*portal.polls.lock().unwrap(), 2);

    let rows = pool_rows(work.path(), "nous");
    assert_eq!(rows[0]["source"], "device_code");
    assert_eq!(rows[0]["access_token"], "access-login");
    assert_eq!(rows[0]["refresh_token"], "refresh-login");
    assert_eq!(rows[0]["inference_base_url"], inference);
    assert_eq!(rows[0]["portal_base_url"], base);
    let document = auth_doc(work.path());
    let singleton = &document["providers"]["nous"];
    assert_eq!(singleton["access_token"], "access-login");
    assert_eq!(singleton["refresh_token"], "refresh-login");
    assert_eq!(singleton["portal_base_url"], base);
    assert_eq!(singleton["inference_base_url"], inference);
    assert_eq!(singleton["client_id"], "custom-client");
    assert_eq!(singleton["scope"], "inference:invoke custom");
    assert_eq!(singleton["label"], "nous-acct");
    assert!(singleton["grant_obtained_at"].as_str().is_some());
    assert!(singleton["refresh_expires_at"].as_str().is_some());
    assert_eq!(document["active_provider"], "nous");

    let shared_path = work.path().join("shared").join("nous_auth.json");
    let shared: Value =
        serde_json::from_str(&std::fs::read_to_string(&shared_path).unwrap()).unwrap();
    assert_eq!(shared["access_token"], "access-login");
    assert_eq!(shared["refresh_token"], "refresh-login");
    assert_eq!(shared["portal_base_url"], base);
    assert!(shared.get("agent_key").is_none());
    assert!(shared.get("label").is_none());

    let status = ok(&hermes(work.path(), &["auth", "status", "nous"], &[]).await);
    assert!(status.contains("nous: logged in"), "{status}");
    assert!(status.contains("  client_id: custom-client"), "{status}");
    assert!(
        status.contains("  scope: inference:invoke custom"),
        "{status}"
    );
    assert!(
        status.contains(&format!("  api_base_url: {inference}")),
        "{status}"
    );

    // A near-expiry device-code grant prints the re-login warning.
    let mut document = auth_doc(work.path());
    document["providers"]["nous"]["grant_obtained_at"] =
        json!((chrono::Utc::now() - chrono::TimeDelta::days(29)).to_rfc3339());
    document["providers"]["nous"]
        .as_object_mut()
        .unwrap()
        .remove("refresh_expires_at");
    std::fs::write(
        work.path().join("auth.json"),
        serde_json::to_string(&document).unwrap(),
    )
    .unwrap();
    let warning = ok(&hermes(work.path(), &["auth", "status", "nous"], &[]).await);
    assert!(warning.contains("grant expires:"), "{warning}");
    assert!(
        warning.contains("re-login soon with `hermes auth add nous --type oauth`"),
        "{warning}"
    );

    // Stored inference URL routes chat even without model.base_url in config.yaml.
    let chat = ok(&hermes(work.path(), &["chat", "-q", "Hi", "--json"], &[]).await);
    assert!(chat.contains("nous hello"), "{chat}");
    assert_eq!(
        *portal.model_keys.lock().unwrap(),
        ["Bearer access-login".to_owned()]
    );

    let refreshed = ok(&hermes(work.path(), &["auth", "refresh", "nous"], &[]).await);
    assert!(
        refreshed.contains("Refreshed nous credential #1 (nous-acct); status: ok"),
        "{refreshed}"
    );
    assert_eq!(*portal.refreshes.lock().unwrap(), ["refresh-login"]);
    let rows = pool_rows(work.path(), "nous");
    assert_eq!(rows[0]["access_token"], "access-refreshed-1");
    assert_eq!(rows[0]["refresh_token"], "refresh-1");
    let document = auth_doc(work.path());
    assert_eq!(
        document["providers"]["nous"]["access_token"],
        "access-refreshed-1"
    );
    assert_eq!(document["providers"]["nous"]["refresh_token"], "refresh-1");
    let shared: Value =
        serde_json::from_str(&std::fs::read_to_string(&shared_path).unwrap()).unwrap();
    assert_eq!(shared["access_token"], "access-refreshed-1");
    assert_eq!(shared["refresh_token"], "refresh-1");

    // A terminal refresh refusal quarantines the singleton/shared store and marks the pool row
    // dead; logout then clears everything.
    portal.reject_refresh.store(true, Ordering::SeqCst);
    let refused = hermes(work.path(), &["auth", "refresh", "nous"], &[]).await;
    assert!(!refused.status.success());
    assert!(!shared_path.exists());
    let document = auth_doc(work.path());
    assert!(document["providers"]["nous"].get("access_token").is_none());
    assert!(document["providers"]["nous"]["last_auth_error"].is_object());
    assert_eq!(pool_rows(work.path(), "nous")[0]["last_status"], "dead");

    let logged_out = ok(&hermes(work.path(), &["auth", "logout", "nous"], &[]).await);
    assert!(
        logged_out.contains("Logged out of Nous Portal"),
        "{logged_out}"
    );
    assert!(pool_rows(work.path(), "nous").is_empty());
    assert!(auth_doc(work.path())["providers"].get("nous").is_none());
    assert!(!shared_path.exists());
}

#[tokio::test]
async fn nous_auth_add_imports_shared_grant_and_falls_back_when_expiring() {
    let (base, portal) = serve_portal().await;
    let work = tempdir().unwrap();
    let shared_path = work.path().join("shared").join("nous_auth.json");
    std::fs::create_dir_all(shared_path.parent().unwrap()).unwrap();
    let now = chrono::Utc::now();
    std::fs::write(
        &shared_path,
        json!({
            "access_token": "shared-old-at",
            "refresh_token": "shared-rt",
            "token_type": "Bearer",
            "scope": "inference:invoke",
            "client_id": "shared-client",
            "portal_base_url": base,
            "inference_base_url": format!("{base}/v1"),
            "obtained_at": now.to_rfc3339(),
            "expires_at": (now + chrono::TimeDelta::hours(1)).to_rfc3339(),
            "grant_obtained_at": now.to_rfc3339(),
        })
        .to_string(),
    )
    .unwrap();
    let imported = ok(&hermes(
        work.path(),
        &[
            "auth",
            "add",
            "nous",
            "--label",
            "imported",
            "--timeout",
            "5",
        ],
        &[],
    )
    .await);
    assert!(
        imported.contains(&format!(
            "Found existing Nous OAuth credentials at {}",
            shared_path.display()
        )),
        "{imported}"
    );
    assert!(
        imported.contains("Import these credentials? [Y/n]:"),
        "{imported}"
    );
    assert!(
        imported.contains("Rehydrating Nous session from shared credentials..."),
        "{imported}"
    );
    assert!(
        imported.contains("Imported nous OAuth credentials: \"imported\""),
        "{imported}"
    );
    assert!(portal.device_requests.lock().unwrap().is_empty());
    assert_eq!(*portal.refreshes.lock().unwrap(), ["shared-rt"]);
    let rows = pool_rows(work.path(), "nous");
    assert_eq!(rows[0]["access_token"], "access-refreshed-1");
    assert_eq!(rows[0]["refresh_token"], "refresh-1");
    assert_eq!(rows[0]["label"], "imported");
    let document = auth_doc(work.path());
    assert_eq!(
        document["providers"]["nous"]["inference_base_url"],
        format!("{base}/v1")
    );
    assert_eq!(document["providers"]["nous"]["client_id"], "shared-client");
    let shared: Value =
        serde_json::from_str(&std::fs::read_to_string(&shared_path).unwrap()).unwrap();
    assert_eq!(shared["refresh_token"], "refresh-1");
    assert!(shared.get("agent_key").is_none());

    // A shared grant inside the expiry warning window is not imported: device-code login runs.
    std::fs::write(
        &shared_path,
        json!({
            "access_token": "shared-old-at",
            "refresh_token": "shared-rt",
            "portal_base_url": base,
            "inference_base_url": format!("{base}/v1"),
            "grant_obtained_at": (now - chrono::TimeDelta::days(30)).to_rfc3339(),
            "expires_at": (now + chrono::TimeDelta::hours(1)).to_rfc3339(),
        })
        .to_string(),
    )
    .unwrap();
    let fresh = ok(&hermes(
        work.path(),
        &[
            "auth",
            "add",
            "nous",
            "--portal-url",
            &base,
            "--inference-url",
            &format!("{base}/v1"),
            "--timeout",
            "5",
        ],
        &[],
    )
    .await);
    assert!(
        fresh.contains("Saved nous OAuth device-code credentials: \"nous-oauth-2\""),
        "{fresh}"
    );
    assert_eq!(portal.device_requests.lock().unwrap().len(), 1);
}

fn base64url(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let value = chunk
            .iter()
            .enumerate()
            .fold(0u32, |acc, (i, b)| acc | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..=chunk.len() {
            if i == 4 {
                break;
            }
            out.push(ALPHABET[((value >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    out
}

fn codex_jwt_exp(account: &str, user: &str, exp: i64) -> String {
    let header = base64url(br#"{"alg":"none"}"#);
    let payload = base64url(
        json!({
            "sub": user,
            "exp": exp,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": account,
                "chatgpt_user_id": user,
            }
        })
        .to_string()
        .as_bytes(),
    );
    format!("{header}.{payload}.sig")
}

fn codex_jwt(account: &str, user: &str) -> String {
    codex_jwt_exp(account, user, chrono::Utc::now().timestamp() + 3600)
}

fn write_codex_cli_auth(home: &Path, access: &str, refresh: &str) {
    std::fs::create_dir_all(home).unwrap();
    std::fs::write(
        home.join("auth.json"),
        json!({"tokens": {"access_token": access, "refresh_token": refresh}}).to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn codex_cli_import_self_heals_refresh_and_refuses_another_workspace() {
    let (token_url, refreshes) = serve_codex_issuer().await;
    let work = tempdir().unwrap();
    let codex_home = work.path().join("codex-home");
    let initial = codex_jwt("acct-a", "user-a");
    write_codex_cli_auth(&codex_home, &initial, "rt-cli");
    let env = [
        ("CODEX_HOME", codex_home.to_str().unwrap()),
        ("HERMES_CODEX_TOKEN_URL", token_url.as_str()),
    ];
    let imported = ok(&hermes(
        work.path(),
        &[
            "auth",
            "add",
            "openai-codex",
            "--from-cli",
            "--label",
            "codex-cli",
        ],
        &env,
    )
    .await);
    assert!(
        imported.contains("Imported Codex CLI credentials from"),
        "{imported}"
    );
    assert!(
        imported.contains("Added openai-codex OAuth credential #1: \"codex-cli\""),
        "{imported}"
    );
    let rows = pool_rows(work.path(), "openai-codex");
    assert_eq!(rows[0]["source"], "manual:codex_cli");
    assert_eq!(rows[0]["access_token"], initial);
    assert_eq!(rows[0]["refresh_token"], "rt-cli");
    let document = auth_doc(work.path());
    assert_eq!(
        document["providers"]["openai-codex"]["tokens"]["access_token"],
        initial
    );
    assert_eq!(
        document["providers"]["openai-codex"]["tokens"]["refresh_token"],
        "rt-cli"
    );
    assert_eq!(document["active_provider"], "openai-codex");
    let status = ok(&hermes(work.path(), &["auth", "status", "openai-codex"], &env).await);
    assert!(status.contains("openai-codex: logged in"), "{status}");

    // Self-heal: a terminal refresh refusal adopts an unexpired Codex CLI login in the same
    // workspace and updates both the pool row and the singleton.
    let fresh = codex_jwt("acct-a", "user-a");
    write_codex_cli_auth(&codex_home, &fresh, "rt-fresh");
    let healed = ok(&hermes(work.path(), &["auth", "refresh", "openai-codex"], &env).await);
    assert!(
        healed.contains("Refreshed openai-codex credential #1 (codex-cli); status: ok"),
        "{healed}"
    );
    assert_eq!(*refreshes.lock().unwrap(), ["rt-cli"]);
    let rows = pool_rows(work.path(), "openai-codex");
    assert_eq!(rows[0]["access_token"], fresh);
    assert_eq!(rows[0]["refresh_token"], "rt-fresh");
    let document = auth_doc(work.path());
    assert_eq!(
        document["providers"]["openai-codex"]["tokens"]["access_token"],
        fresh
    );
    assert_eq!(
        document["providers"]["openai-codex"]["tokens"]["refresh_token"],
        "rt-fresh"
    );

    // Another ChatGPT workspace must not silently replace this credential.
    let other = codex_jwt("acct-b", "user-b");
    write_codex_cli_auth(&codex_home, &other, "rt-other");
    let refused = hermes(work.path(), &["auth", "refresh", "openai-codex"], &env).await;
    assert!(!refused.status.success());
    let rows = pool_rows(work.path(), "openai-codex");
    assert_eq!(rows[0]["access_token"], fresh);
    assert_eq!(rows[0]["last_status"], "dead");
}

#[tokio::test]
async fn codex_stored_singleton_route_refreshes_and_serves_chat() {
    let refreshes = Arc::new(Mutex::new(Vec::new()));
    let seen_auth = Arc::new(Mutex::new(Vec::new()));
    let counter = refreshes.clone();
    let auth_seen = seen_auth.clone();
    let app = Router::new()
        .route(
            "/oauth/token",
            post(move |Form(form): Form<Vec<(String, String)>>| {
                let counter = counter.clone();
                async move {
                    counter.lock().unwrap().push(field(&form, "refresh_token"));
                    Json(json!({
                        "access_token": "fresh-at",
                        "refresh_token": "rt-new",
                    }))
                }
            }),
        )
        .route(
            "/v1/responses",
            post(move |headers: HeaderMap, Json(_body): Json<Value>| {
                let auth_seen = auth_seen.clone();
                async move {
                    auth_seen.lock().unwrap().push(
                        headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("")
                            .to_owned(),
                    );
                    Json(json!({
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": "stored codex hello"}]
                        }]
                    }))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://{address}");
    let work = tempdir().unwrap();
    let expired = codex_jwt_exp("acct", "user", chrono::Utc::now().timestamp() - 3600);
    std::fs::write(
        work.path().join("auth.json"),
        json!({
            "providers": {
                "openai-codex": {
                    "tokens": {"access_token": expired, "refresh_token": "rt-old"},
                    "last_refresh": "2026-01-01T00:00:00Z",
                    "auth_mode": "chatgpt",
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        work.path().join("config.yaml"),
        format!(
            "model:\n  provider: openai-codex\n  default: gpt-5.4\n  base_url: {base}/v1\n  api_mode: codex_responses\n"
        ),
    )
    .unwrap();
    let token_url = format!("{base}/oauth/token");
    let chat = ok(&hermes(
        work.path(),
        &["chat", "-q", "Hi", "--json"],
        &[("HERMES_CODEX_TOKEN_URL", token_url.as_str())],
    )
    .await);
    assert!(chat.contains("stored codex hello"), "{chat}");
    assert_eq!(*refreshes.lock().unwrap(), ["rt-old"]);
    assert_eq!(*seen_auth.lock().unwrap(), ["Bearer fresh-at".to_owned()]);
    let document = auth_doc(work.path());
    assert_eq!(
        document["providers"]["openai-codex"]["tokens"]["access_token"],
        "fresh-at"
    );
    assert_eq!(
        document["providers"]["openai-codex"]["tokens"]["refresh_token"],
        "rt-new"
    );
}

#[tokio::test]
async fn anthropic_status_recognizes_claude_code_credentials() {
    let work = tempdir().unwrap();
    let claude = work.path().join("claude");
    std::fs::create_dir_all(&claude).unwrap();
    std::fs::write(
        claude.join(".credentials.json"),
        json!({
            "claudeAiOauth": {
                "accessToken": "sk-ant-oat01-ambient",
                "refreshToken": "sk-ant-ort01-ambient",
                "expiresAt": chrono::Utc::now().timestamp_millis() + 3_600_000,
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        work.path().join("auth.json"),
        json!({"providers": {"other": {"keep": true}}}).to_string(),
    )
    .unwrap();
    let status = ok(&hermes(
        work.path(),
        &["auth", "status", "anthropic"],
        &[("CLAUDE_CONFIG_DIR", claude.to_str().unwrap())],
    )
    .await);
    assert!(status.contains("anthropic: logged in"), "{status}");
    let document = auth_doc(work.path());
    assert_eq!(document["providers"]["other"]["keep"], true);
}
