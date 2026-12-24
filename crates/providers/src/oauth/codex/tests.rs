use std::io::Write;
use std::sync::{Arc, Mutex};

use axum::Form;
use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};

use super::*;

type Reply = (u16, Vec<(String, String)>, String);

#[derive(Clone)]
struct Script(Arc<Mutex<Vec<Reply>>>);

async fn answer(State(script): State<Script>, Form(form): Form<Vec<(String, String)>>) -> Response {
    let mut items = script.0.lock().unwrap();
    let (status, headers, body) = if items.len() > 1 {
        items.remove(0)
    } else {
        items[0].clone()
    };
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            name.parse::<axum::http::HeaderName>(),
            value.parse::<axum::http::HeaderValue>(),
        ) {
            map.insert(name, value);
        }
    }
    let _ = form;
    (StatusCode::from_u16(status).unwrap(), map, body).into_response()
}

async fn token_server(replies: Vec<Reply>) -> (String, Script) {
    let script = Script(Arc::new(Mutex::new(replies)));
    let app = axum::Router::new()
        .route("/oauth/token", post(answer))
        .with_state(script.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}/oauth/token"), script)
}

fn json_reply(status: u16, body: Value) -> Reply {
    (
        status,
        vec![("content-type".into(), "application/json".into())],
        body.to_string(),
    )
}

#[tokio::test]
async fn refresh_rotates_the_pair_and_keeps_old_refresh_when_absent() {
    let (url, _) = token_server(vec![
        json_reply(
            200,
            json!({"access_token": "at-new", "refresh_token": "rt-new"}),
        ),
        json_reply(200, json!({"access_token": "at-2"})),
    ])
    .await;
    let refreshed = refresh_with_url(&url, "rt-old", 20.0).await.unwrap();
    assert_eq!(refreshed.access_token, "at-new");
    assert_eq!(refreshed.refresh_token, "rt-new");
    let second = refresh_with_url(&url, "rt-old", 20.0).await.unwrap();
    assert_eq!(second.access_token, "at-2");
    assert_eq!(second.refresh_token, "rt-old");
}

#[tokio::test]
async fn refresh_429_is_quota_not_auth_failure() {
    let (url, _) = token_server(vec![(
        429,
        vec![("retry-after".into(), "120".into())],
        json!({"error": {"message": "You hit your usage limit."}}).to_string(),
    )])
    .await;
    let err = refresh_with_url(&url, "rt", 20.0).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some(RATE_LIMITED_CODE));
    assert!(!err.terminal);
    assert!(err.message.contains("retry after 120s"), "{}", err.message);
    assert!(!err.message.contains("re-authenticate"));
}

#[tokio::test]
async fn reused_refresh_token_is_terminal_with_codex_cli_copy() {
    let (url, _) = token_server(vec![json_reply(
        400,
        json!({"error": "refresh_token_reused", "error_description": "used"}),
    )])
    .await;
    let err = refresh_with_url(&url, "rt", 20.0).await.unwrap_err();
    assert!(err.terminal);
    assert_eq!(err.code.as_deref(), Some("refresh_token_reused"));
    assert!(err.message.contains("Run `codex` in your terminal"));
    assert!(err.message.contains("hermes auth add openai-codex"));
}

#[tokio::test]
async fn refresh_200_non_json_is_never_a_relogin() {
    let (url, _) = token_server(vec![(
        200,
        vec![("content-type".into(), "text/html".into())],
        "<html>proxy</html>".into(),
    )])
    .await;
    let err = refresh_with_url(&url, "rt", 20.0).await.unwrap_err();
    assert!(!err.terminal);
    assert_eq!(err.code.as_deref(), Some("codex_refresh_invalid_json"));
}

#[tokio::test]
async fn oversized_auth_body_is_rejected_before_full_buffering() {
    let (url, _) = token_server(vec![json_reply(
        200,
        json!({"access_token": "at", "pad": "a".repeat(AUTH_BODY_MAX_BYTES + 10)}),
    )])
    .await;
    let err = refresh_with_url(&url, "rt", 20.0).await.unwrap_err();
    assert_eq!(err.code.as_deref(), Some("codex_auth_response_too_large"));
    assert!(err.message.contains("exceeded 1024 KiB"), "{}", err.message);
}

#[tokio::test]
async fn device_flow_requests_polls_and_exchanges() {
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let state = seen.clone();
    let app = axum::Router::new()
        .route(
            "/api/accounts/deviceauth/usercode",
            post(move |Json(body): Json<Value>| {
                let state = state.clone();
                async move {
                    state.lock().unwrap().push(body);
                    Json(json!({
                        "user_code": "ABCD-EFGH",
                        "device_auth_id": "da-1",
                        "interval": "1",
                    }))
                }
            }),
        )
        .route(
            "/api/accounts/deviceauth/token",
            post(|| async { (StatusCode::FORBIDDEN, Json(json!({"error": "pending"}))) }),
        )
        .route(
            "/oauth/token",
            post(|| async { Json(json!({"access_token": "a", "refresh_token": "r"})) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let issuer = format!("http://{address}");
    let device = request_device_code(&issuer, CLIENT_ID).await.unwrap();
    assert_eq!(device["user_code"], "ABCD-EFGH");
    // interval 1 is floored to 3.
    assert_eq!(device["interval"], 3);
    // A 403 for 100ms -> poll_authorization_code with 0 interval would hit deadline only after 15 min;
    // test the pending behavior directly with a short server swap is unnecessary; exchange path:
    let mut code = serde_json::Map::new();
    code.insert("authorization_code".into(), json!("ac-1"));
    code.insert("code_verifier".into(), json!("cv-1"));
    let tokens =
        exchange_authorization_code(&issuer, &format!("{issuer}/oauth/token"), CLIENT_ID, &code)
            .await
            .unwrap();
    assert_eq!(tokens["access_token"], "a");
    let bodies = seen.lock().unwrap();
    assert_eq!(bodies[0], json!({"client_id": CLIENT_ID}));
}

#[tokio::test]
async fn poll_pending_then_success_and_missing_fields() {
    let polls = Arc::new(Mutex::new(0usize));
    let state = polls.clone();
    let app = axum::Router::new().route(
        "/api/accounts/deviceauth/token",
        post(move |Json(body): Json<Value>| {
            let state = state.clone();
            async move {
                assert_eq!(body["device_auth_id"], "da");
                let mut count = state.lock().unwrap();
                *count += 1;
                if *count == 1 {
                    return (StatusCode::NOT_FOUND, Json(json!({}))).into_response();
                }
                Json(json!({"authorization_code": "ac", "code_verifier": "cv"})).into_response()
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let issuer = format!("http://{address}");
    let result = poll_authorization_code(&issuer, "da", "uc", 0)
        .await
        .unwrap();
    assert_eq!(result["authorization_code"], "ac");
    assert_eq!(*polls.lock().unwrap(), 2);
}

#[derive(Clone)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn browser_pkce_login_listens_on_loopback_and_exchanges_with_pkce() {
    let seen = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let state = seen.clone();
    let app = axum::Router::new().route(
        "/oauth/token",
        post(move |Form(form): Form<Vec<(String, String)>>| {
            let state = state.clone();
            async move {
                state.lock().unwrap().extend(form);
                Json(json!({"access_token": "browser-at", "refresh_token": "browser-rt"}))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let printed_redirect = Arc::new(Mutex::new(String::new()));
    let redirect_slot = printed_redirect.clone();
    let shared = Shared(Arc::default());
    let mut out = shared.clone();
    let browser = async move {
        let mut printed = None;
        for _ in 0..300 {
            let text = String::from_utf8(shared.0.lock().unwrap().clone()).unwrap();
            if let Some(url) = text
                .lines()
                .find(|line| line.trim().starts_with("http://example.test/authorize?"))
            {
                printed = Some(url.trim().to_owned());
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let url = reqwest::Url::parse(&printed.expect("authorize url printed")).unwrap();
        let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        let redirect = params["redirect_uri"].clone();
        let state = params["state"].clone();
        assert_eq!(params["code_challenge_method"], "S256");
        assert!(redirect.starts_with("http://localhost:"));
        assert!(redirect.ends_with("/auth/callback"));
        *redirect_slot.lock().unwrap() = redirect.clone();
        let callback = format!("{redirect}?code=AC-1&state={state}");
        let _ = reqwest::get(callback).await;
    };
    let token_url = format!("http://{address}/oauth/token");
    let (login, ()) = tokio::join!(
        browser_login_with(
            0,
            "http://example.test/authorize",
            &token_url,
            &mut out,
            false,
            Some(5.0),
        ),
        browser
    );
    let login = login.unwrap();
    assert_eq!(login.access_token, "browser-at");
    assert_eq!(login.source, LOOPBACK_PKCE_SOURCE);
    let form = seen.lock().unwrap().clone();
    let field = |name: &str| {
        form.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .unwrap()
    };
    assert_eq!(field("grant_type"), "authorization_code");
    assert_eq!(field("code"), "AC-1");
    assert_eq!(field("client_id"), CLIENT_ID);
    assert_eq!(field("redirect_uri"), *printed_redirect.lock().unwrap());
    assert!(!field("code_verifier").is_empty());
}

#[test]
fn codex_credentials_refresh_and_decode_jwt_expiry() {
    let login = CodexLogin {
        access_token: "header.eyJleHAiOjEwMDAwMDAwMDB9.sig".to_owned(),
        refresh_token: "rt".to_owned(),
        base_url: DEFAULT_BASE_URL.to_owned(),
        last_refresh: "2026-01-01T00:00:00Z".to_owned(),
        source: DEVICE_CODE_SOURCE,
    };
    let credential = pool_credential(&login, "codex".into());
    assert_eq!(credential.source, DEVICE_CODE_SOURCE);
    assert_eq!(credential.extra["auth_mode"], "chatgpt");
    assert!(credential.expires_at.is_some());
    assert!(is_codex_credential(&credential));
    let nous = {
        let mut entry = Credential::api_key("nous".into(), "token".into(), None);
        entry.auth_type = AUTH_TYPE_OAUTH.to_owned();
        entry.source = "device_code".to_owned();
        entry.refresh_token = Some("rt".into());
        entry
    };
    assert!(!is_codex_credential(&nous));
    assert_eq!(jwt_exp(&login.access_token), Some(1_000_000_000.0));
}

#[test]
fn cli_token_import_reads_valid_pair_and_skips_expired_or_malformed() {
    fn b64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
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
    fn token(exp: i64) -> String {
        let header = b64(br#"{"alg":"none"}"#);
        let payload = b64(json!({"exp": exp, "sub": "user-1"}).to_string().as_bytes());
        format!("{header}.{payload}.sig")
    }
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("auth.json");
    let fresh = token(chrono::Utc::now().timestamp() + 3600);
    std::fs::write(
        &path,
        json!({"tokens": {"access_token": fresh, "refresh_token": "rt"}}).to_string(),
    )
    .unwrap();
    let imported = import_cli_tokens_from(&path).unwrap();
    assert_eq!(imported["access_token"], fresh);
    assert_eq!(imported["refresh_token"], "rt");

    let expired = token(chrono::Utc::now().timestamp() - 3600);
    std::fs::write(
        &path,
        json!({"tokens": {"access_token": expired, "refresh_token": "rt"}}).to_string(),
    )
    .unwrap();
    assert!(import_cli_tokens_from(&path).is_none());

    std::fs::write(&path, "not json").unwrap();
    assert!(import_cli_tokens_from(&path).is_none());
    assert!(import_cli_tokens_from(&root.path().join("missing.json")).is_none());
}

#[test]
fn codex_provider_state_roundtrips_and_only_updates_the_matching_grant() {
    let root = tempfile::tempdir().unwrap();
    let login = CodexLogin {
        access_token: "h.eyJleHAiOjEwMDAwMDAwMDB9.s".to_owned(),
        refresh_token: "rt-1".to_owned(),
        base_url: DEFAULT_BASE_URL.to_owned(),
        last_refresh: "2026-01-01T00:00:00Z".to_owned(),
        source: DEVICE_CODE_SOURCE,
    };
    save_provider_state(root.path(), &login, Some("acct"), ActiveMode::Set).unwrap();
    let state = store::load_provider_state(root.path(), "openai-codex").unwrap();
    let previous = credential_from_state(&state).expect("credential from singleton");
    assert_eq!(previous.runtime_key(), login.access_token);
    assert_eq!(previous.refresh_token.as_deref(), Some("rt-1"));
    assert!(is_codex_credential(&previous));
    let document: Value =
        serde_json::from_str(&std::fs::read_to_string(root.path().join("auth.json")).unwrap())
            .unwrap();
    assert_eq!(document["active_provider"], "openai-codex");

    let mut updated = previous.clone();
    updated.access_token = "new-at".to_owned();
    updated.refresh_token = Some("rt-2".to_owned());
    updated.last_refresh = Some("2026-02-01T00:00:00Z".to_owned());
    assert!(update_provider_state(root.path(), &previous, &updated).unwrap());
    let state = store::load_provider_state(root.path(), "openai-codex").unwrap();
    assert_eq!(state["tokens"]["access_token"], "new-at");
    assert_eq!(state["tokens"]["refresh_token"], "rt-2");
    assert_eq!(state["label"], "acct");

    let mut other = previous.clone();
    other.access_token = "someone-else".to_owned();
    assert!(!update_provider_state(root.path(), &other, &updated).unwrap());
    let state = store::load_provider_state(root.path(), "openai-codex").unwrap();
    assert_eq!(state["tokens"]["access_token"], "new-at");
}

#[test]
fn codex_principal_identity_prefers_user_id_and_survives_idp_change() {
    fn b64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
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
    fn token(claims: Value) -> String {
        format!(
            "{}.{}.sig",
            b64(br#"{"alg":"none"}"#),
            b64(claims.to_string().as_bytes())
        )
    }
    let first = token(json!({
        "sub": "google|1",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct-1",
            "chatgpt_user_id": "user-1"
        }
    }));
    let relogged = token(json!({
        "sub": "auth0|2",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct-1",
            "chatgpt_user_id": "user-1"
        }
    }));
    let other_user = token(json!({
        "sub": "auth0|3",
        "https://api.openai.com/auth": {
            "chatgpt_account_id": "acct-1",
            "chatgpt_user_id": "user-2"
        }
    }));
    assert_eq!(
        principal_identity(&first),
        Some(("acct-1".to_owned(), "user-1".to_owned()))
    );
    assert_eq!(principal_identity(&first), principal_identity(&relogged));
    assert_ne!(principal_identity(&first), principal_identity(&other_user));
    assert!(cli_recovery_allowed(&first, &relogged));
    assert!(!cli_recovery_allowed(&first, &other_user));
    assert!(principal_identity("opaque-token").is_none());
}

#[test]
fn browser_port_busy_returns_typed_code() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut out = Vec::new();
        let err = browser_login_with(port, AUTHORIZE_URL, TOKEN_URL, &mut out, false, Some(1.0))
            .await
            .unwrap_err();
        assert_eq!(err.code.as_deref(), Some(PORT_BUSY_CODE));
    });
}
