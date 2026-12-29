#![forbid(unsafe_code)]

//! `hermes auth` and credential-pool rotation end to end, against a loopback model server and a
//! loopback Nous portal.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::{Form, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};
use tempfile::tempdir;

#[derive(Default)]
struct Fake {
    /// `Authorization` of every model request, in order.
    model_keys: Mutex<Vec<String>>,
    /// Keys the model server rate-limits.
    limited: Mutex<Vec<String>>,
    /// Token-endpoint polls answered so far.
    polls: Mutex<usize>,
    /// Refresh tokens presented to the token endpoint.
    refreshes: Mutex<Vec<String>>,
    /// `expires_in` the portal grants on login.
    login_ttl: Mutex<u64>,
}

async fn completions(State(fake): State<Arc<Fake>>, headers: HeaderMap) -> Response {
    let key = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    fake.model_keys.lock().unwrap().push(key.clone());
    if fake.limited.lock().unwrap().contains(&key) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({"error": {"message": "rate limited"}})),
        )
            .into_response();
    }
    Json(json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"pooled hello"}}]}))
        .into_response()
}

async fn device_code(Form(form): Form<Vec<(String, String)>>) -> Json<Value> {
    assert!(form.contains(&("client_id".to_owned(), "hermes-cli".to_owned())));
    assert!(form.contains(&("scope".to_owned(), "inference:invoke".to_owned())));
    Json(json!({
        "device_code": "dev-123", "user_code": "ABCD-EFGH",
        "verification_uri": "https://portal.test/device",
        "verification_uri_complete": "https://portal.test/device?code=ABCD-EFGH",
        "expires_in": 30, "interval": 5,
    }))
}

async fn token(
    State(fake): State<Arc<Fake>>,
    headers: HeaderMap,
    Form(form): Form<Vec<(String, String)>>,
) -> Response {
    let grant = form
        .iter()
        .find(|(key, _)| key == "grant_type")
        .map(|(_, value)| value.clone())
        .unwrap_or_default();
    if grant == "refresh_token" {
        let presented = headers
            .get("x-nous-refresh-token")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let mut refreshes = fake.refreshes.lock().unwrap();
        refreshes.push(presented.clone());
        if presented == "revoked" {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant"})),
            )
                .into_response();
        }
        let n = refreshes.len();
        return Json(json!({
            "access_token": format!("access-refreshed-{n}"),
            "refresh_token": format!("refresh-{n}"),
            "expires_in": 3600, "token_type": "Bearer",
        }))
        .into_response();
    }
    assert_eq!(grant, "urn:ietf:params:oauth:grant-type:device_code");
    let mut polls = fake.polls.lock().unwrap();
    *polls += 1;
    if *polls == 1 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "authorization_pending"})),
        )
            .into_response();
    }
    Json(json!({
        "access_token": "access-login", "refresh_token": "refresh-login",
        "expires_in": *fake.login_ttl.lock().unwrap(), "token_type": "Bearer",
    }))
    .into_response()
}

async fn serve(fake: Arc<Fake>) -> String {
    let app = axum::Router::new()
        .route("/v1/chat/completions", post(completions))
        .route("/api/oauth/device/code", post(device_code))
        .route("/api/oauth/token", post(token))
        .with_state(fake);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

async fn hermes(state: &Path, args: &[&str]) -> Output {
    let state: PathBuf = state.to_owned();
    let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_hermes"));
        command
            .env_clear()
            .arg("--state-dir")
            .arg(&state)
            .args(&args);
        // Winsock cannot initialise without SystemRoot (os error 10106).
        #[cfg(windows)]
        for name in ["SystemRoot", "WINDIR"] {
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

fn pool_rows(state: &Path, provider: &str) -> Vec<Value> {
    let text = std::fs::read_to_string(state.join("auth.json")).unwrap();
    let document: Value = serde_json::from_str(&text).unwrap();
    document["credential_pool"][provider]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[tokio::test]
async fn auth_commands_manage_a_custom_providers_pool() {
    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join("config.yaml"),
        "custom_providers:\n  - name: My Box\n    base_url: http://127.0.0.1:9/v1\n",
    )
    .unwrap();
    std::fs::write(
        state.path().join("auth.json"),
        "{\"providers\": {\"keep\": {\"x\": 1}}}\n",
    )
    .unwrap();
    let added = ok(&hermes(
        state.path(),
        &["auth", "add", "my box", "--api-key", "key-a"],
    )
    .await);
    assert_eq!(added, "Added custom:my-box credential #1: \"api-key-1\"\n");
    let added = ok(&hermes(
        state.path(),
        &[
            "auth",
            "add",
            "My Box",
            "--api-key",
            "key-b",
            "--label",
            "spare",
        ],
    )
    .await);
    assert_eq!(added, "Added custom:my-box credential #2: \"spare\"\n");

    let listed = ok(&hermes(state.path(), &["auth", "list"]).await);
    let rows = pool_rows(state.path(), "custom:my-box");
    let (first, second) = (
        rows[0]["id"].as_str().unwrap(),
        rows[1]["id"].as_str().unwrap(),
    );
    assert_eq!(
        listed,
        format!(
            "custom:my-box (2 credentials):\n  #1  api-key-1            api_key id={first} priority=0 manual ←\n  #2  spare                api_key id={second} priority=1 manual\n\n"
        )
    );
    // Other auth.json content survives, and the file is owner-only.
    let document: Value =
        serde_json::from_str(&std::fs::read_to_string(state.path().join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(document["providers"]["keep"]["x"], 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(state.path().join("auth.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    let missing = hermes(state.path(), &["auth", "remove", "my box", "7"]).await;
    assert!(!missing.status.success());
    assert!(
        String::from_utf8_lossy(&missing.stderr)
            .contains("No credential #7. Provider: custom:my-box."),
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );
    let removed = ok(&hermes(state.path(), &["auth", "remove", "my box", "SPARE"]).await);
    assert_eq!(removed, "Removed custom:my-box credential #2 (spare)\n");
    let reset = ok(&hermes(state.path(), &["auth", "reset", "my box"]).await);
    assert_eq!(reset, "Reset status on 0 custom:my-box credentials\n");

    let unknown = hermes(state.path(), &["auth", "add", "nowhere", "--api-key", "k"]).await;
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("Unknown provider 'nowhere'."));
}

#[tokio::test]
async fn a_rate_limited_key_rotates_to_the_next_pooled_credential() {
    let fake = Arc::new(Fake::default());
    let base = serve(fake.clone()).await;
    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join("config.yaml"),
        format!(
            "model:\n  provider: box\n  default: m\ncustom_providers:\n  - name: box\n    base_url: {base}/v1\n    api_key: configured-key\n"
        ),
    )
    .unwrap();
    ok(&hermes(state.path(), &["auth", "add", "box", "--api-key", "key-a"]).await);
    ok(&hermes(state.path(), &["auth", "add", "box", "--api-key", "key-b"]).await);
    fake.limited.lock().unwrap().push("Bearer key-a".to_owned());

    let output = hermes(state.path(), &["chat", "-q", "Hi"]).await;
    let stdout = ok(&output);
    assert!(stdout.contains("pooled hello"), "{stdout}");
    assert_eq!(
        *fake.model_keys.lock().unwrap(),
        ["Bearer key-a", "Bearer key-b"]
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("credential pool: custom:box credential api-key-1 exhausted (HTTP 429); switching to api-key-2"),
        "{stderr}"
    );

    let rows = pool_rows(state.path(), "custom:box");
    assert_eq!(rows[0]["last_status"], "exhausted");
    assert_eq!(rows[0]["last_error_code"], 429);
    assert_eq!(rows[0]["request_count"], 1);
    assert_eq!(rows[1]["request_count"], 1);
    let listed = ok(&hermes(state.path(), &["auth", "list", "box"]).await);
    assert!(listed.contains(" manual rate-limited (429) ("), "{listed}");
    assert!(
        listed.lines().nth(2).unwrap().ends_with("manual ←"),
        "{listed}"
    );

    // The cooldown holds across runs: the next chat goes straight to the healthy key.
    ok(&hermes(state.path(), &["chat", "-q", "Again"]).await);
    assert_eq!(
        fake.model_keys.lock().unwrap().last().unwrap(),
        "Bearer key-b"
    );

    // `auth reset` returns the limited key to rotation.
    let reset = ok(&hermes(state.path(), &["auth", "reset", "box", "1"]).await);
    assert_eq!(
        reset,
        "Reset status on custom:box credential #1 (api-key-1)\n"
    );
    assert!(pool_rows(state.path(), "custom:box")[0]["last_status"].is_null());

    // With every key limited the request fails with the provider's status.
    fake.limited.lock().unwrap().push("Bearer key-b".to_owned());
    let failed = hermes(state.path(), &["chat", "-q", "Once more"]).await;
    assert!(!failed.status.success());
    assert!(
        String::from_utf8_lossy(&failed.stderr).contains("model HTTP status 429"),
        "{}",
        String::from_utf8_lossy(&failed.stderr)
    );
}

#[tokio::test]
async fn env_key_seeds_the_pool_and_remove_suppresses_reseeding() {
    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join(".env"),
        "OPENROUTER_API_KEY=sk-env-seed\n",
    )
    .unwrap();
    let listed = ok(&hermes(state.path(), &["auth", "list", "openrouter"]).await);
    assert!(
        listed.contains("OPENROUTER_API_KEY") && listed.contains("env:OPENROUTER_API_KEY"),
        "{listed}"
    );
    let rows = pool_rows(state.path(), "openrouter");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["source"], "env:OPENROUTER_API_KEY");
    assert_eq!(rows[0]["access_token"], "sk-env-seed");
    let document: Value =
        serde_json::from_str(&std::fs::read_to_string(state.path().join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(
        document["suppressed_sources"],
        Value::Null,
        "not suppressed yet"
    );

    let removed = ok(&hermes(state.path(), &["auth", "remove", "openrouter", "1"]).await);
    assert!(
        removed.contains("Removed openrouter credential #1 (OPENROUTER_API_KEY)"),
        "{removed}"
    );
    let dotenv = std::fs::read_to_string(state.path().join(".env")).unwrap();
    assert!(
        !dotenv.contains("OPENROUTER_API_KEY=sk-env-seed"),
        "{dotenv}"
    );
    // Re-exporting/re-writing the variable does not resurrect the removed source.
    std::fs::write(
        state.path().join(".env"),
        "OPENROUTER_API_KEY=sk-env-seed\n",
    )
    .unwrap();
    let listed = ok(&hermes(state.path(), &["auth", "list", "openrouter"]).await);
    assert!(listed.trim().is_empty(), "{listed}");
    let document: Value =
        serde_json::from_str(&std::fs::read_to_string(state.path().join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(
        document["suppressed_sources"]["openrouter"][0],
        "env:OPENROUTER_API_KEY"
    );

    // `auth add` re-enables seeded sources and adds the manual credential.
    ok(&hermes(
        state.path(),
        &["auth", "add", "openrouter", "--api-key", "manual-key"],
    )
    .await);
    let listed = ok(&hermes(state.path(), &["auth", "list", "openrouter"]).await);
    assert!(
        listed.contains("manual-key") || listed.contains("api-key-1"),
        "{listed}"
    );
}

#[tokio::test]
async fn nous_device_code_login_pools_a_refreshing_oauth_credential() {
    let fake = Arc::new(Fake::default());
    *fake.login_ttl.lock().unwrap() = 60;
    let base = serve(fake.clone()).await;
    let state = tempdir().unwrap();
    std::fs::write(
        state.path().join("config.yaml"),
        format!("model:\n  provider: nous\n  base_url: {base}/v1\n  default: hermes-model\n"),
    )
    .unwrap();

    let login = ok(&hermes(
        state.path(),
        &[
            "auth",
            "add",
            "nous",
            "--portal-url",
            &base,
            "--inference-url",
            "https://inference.test/v1",
        ],
    )
    .await);
    assert_eq!(
        login,
        format!(
            "Starting Hermes login via Nous Portal...\nPortal: {base}\n\nTo continue:\n  1. Open: https://portal.test/device?code=ABCD-EFGH\n  2. If prompted, enter code: ABCD-EFGH\nWaiting for approval (polling every 1s)...\nSaved nous OAuth device-code credentials: \"nous-oauth-1\"\n"
        )
    );
    assert_eq!(*fake.polls.lock().unwrap(), 2);
    let rows = pool_rows(state.path(), "nous");
    assert_eq!(rows[0]["auth_type"], "oauth");
    assert_eq!(rows[0]["source"], "device_code");
    assert_eq!(rows[0]["access_token"], "access-login");
    assert_eq!(rows[0]["refresh_token"], "refresh-login");
    assert_eq!(rows[0]["inference_base_url"], "https://inference.test/v1");
    assert_eq!(rows[0]["portal_base_url"], base);

    // The login granted a token that expires inside the refresh skew: the chat refreshes it
    // first and sends the new one.
    let stdout = ok(&hermes(state.path(), &["chat", "-q", "Hi"]).await);
    assert!(stdout.contains("pooled hello"), "{stdout}");
    assert_eq!(*fake.refreshes.lock().unwrap(), ["refresh-login"]);
    assert_eq!(
        *fake.model_keys.lock().unwrap(),
        ["Bearer access-refreshed-1"]
    );
    let rows = pool_rows(state.path(), "nous");
    assert_eq!(rows[0]["access_token"], "access-refreshed-1");
    assert_eq!(rows[0]["refresh_token"], "refresh-1");

    // `auth refresh` renews on demand.
    let refreshed = ok(&hermes(state.path(), &["auth", "refresh", "nous"]).await);
    assert_eq!(
        refreshed,
        "Refreshed nous credential #1 (nous-oauth-1); status: ok\n"
    );
    assert_eq!(
        pool_rows(state.path(), "nous")[0]["refresh_token"],
        "refresh-2"
    );

    // A refused refresh token signs the credential out of rotation.
    let mut document: Value =
        serde_json::from_str(&std::fs::read_to_string(state.path().join("auth.json")).unwrap())
            .unwrap();
    document["credential_pool"]["nous"][0]["refresh_token"] = json!("revoked");
    std::fs::write(state.path().join("auth.json"), document.to_string()).unwrap();
    let refused = hermes(state.path(), &["auth", "refresh", "nous"]).await;
    assert!(!refused.status.success());
    let listed = ok(&hermes(state.path(), &["auth", "list", "nous"]).await);
    assert!(
        listed.contains("device_code signed out invalid_grant (left rotation; sign in again)"),
        "{listed}"
    );
}
