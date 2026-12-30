use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{Value, json};

use super::*;

/// One scripted answer: status, headers, body.
type Reply = (u16, Vec<(&'static str, &'static str)>, String);

/// Token-endpoint answers, served in order (the last one repeats).
#[derive(Clone)]
struct Script(Arc<Mutex<Vec<Reply>>>);

async fn answer(State(script): State<Script>) -> Response {
    let mut replies = script.0.lock().unwrap();
    let (status, headers, body) = if replies.len() > 1 {
        replies.remove(0)
    } else {
        replies[0].clone()
    };
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        map.insert(name, value.parse().unwrap());
    }
    (StatusCode::from_u16(status).unwrap(), map, body).into_response()
}

async fn device(Json(_): Json<Value>) -> Json<Value> {
    Json(json!({}))
}

async fn portal(replies: Vec<Reply>) -> String {
    let app = axum::Router::new()
        .route("/api/oauth/token", post(answer))
        .route("/api/oauth/device/code", post(device))
        .with_state(Script(Arc::new(Mutex::new(replies))));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

fn device_code(expires_in: u64) -> DeviceCode {
    DeviceCode {
        device_code: "d".into(),
        user_code: "U".into(),
        verification_uri: String::new(),
        verification_uri_complete: String::new(),
        expires_in,
        interval: 1,
    }
}

fn json_reply(status: u16, body: Value) -> Reply {
    (
        status,
        vec![("content-type", "application/json")],
        body.to_string(),
    )
}

#[tokio::test]
async fn polling_returns_the_tokens_after_pending() {
    let base = portal(vec![
        json_reply(400, json!({"error": "authorization_pending"})),
        json_reply(200, json!({"access_token": "a", "refresh_token": "r"})),
    ])
    .await;
    let tokens = poll_for_token(&reqwest::Client::new(), &base, "c", &device_code(30))
        .await
        .unwrap();
    assert_eq!(tokens["access_token"], "a");
}

#[tokio::test]
async fn a_denied_login_uses_the_plain_copy() {
    let base = portal(vec![json_reply(
        400,
        json!({"error": "access_denied", "error_description": "user said no"}),
    )])
    .await;
    let error = poll_for_token(&reqwest::Client::new(), &base, "c", &device_code(30))
        .await
        .unwrap_err();
    assert_eq!(
        error.message,
        "Sign-in was declined in the browser. Run `hermes portal` to try again, or `hermes model` to pick a different provider.\n  Details: access_denied: user said no"
    );
    assert_eq!(error.code.as_deref(), Some("access_denied"));
}

#[tokio::test]
async fn an_unknown_code_leads_with_the_servers_description() {
    let base = portal(vec![json_reply(400, json!({"error": "weird"}))]).await;
    let error = poll_for_token(&reqwest::Client::new(), &base, "c", &device_code(30))
        .await
        .unwrap_err();
    assert_eq!(
        error.message,
        "Sign-in did not complete: Unknown authentication error. Run `hermes portal` to try again.\n  Details: weird: Unknown authentication error"
    );
}

#[tokio::test]
async fn an_outage_backs_off_until_the_code_expires() {
    let base = portal(vec![(503, vec![("retry-after", "1")], "down".into())]).await;
    let error = poll_for_token(&reqwest::Client::new(), &base, "c", &device_code(1))
        .await
        .unwrap_err();
    assert_eq!(error.code.as_deref(), Some("device_code_timeout"));
    assert!(
        error
            .message
            .starts_with("Timed out waiting for device authorization.")
    );
    assert!(
        error
            .message
            .ends_with(&format!("Portal login: {base}/login"))
    );
}

#[tokio::test]
async fn a_success_without_an_access_token_is_rejected() {
    let base = portal(vec![json_reply(200, json!({"refresh_token": "r"}))]).await;
    let error = poll_for_token(&reqwest::Client::new(), &base, "c", &device_code(30))
        .await
        .unwrap_err();
    assert_eq!(error.message, "Token response did not include access_token");
}

#[tokio::test]
async fn refresh_failures_are_classified() {
    let client = reqwest::Client::new();
    let cases = [
        (json_reply(400, json!({"error": "invalid_grant"})), true),
        ((401, vec![], String::new()), true),
        ((503, vec![], String::new()), false),
        (
            (
                429,
                vec![("x-vercel-mitigated", "challenge")],
                String::new(),
            ),
            false,
        ),
        (json_reply(404, json!({"message": "gone"})), false),
    ];
    for (reply, terminal) in cases {
        let base = portal(vec![reply.clone()]).await;
        let error = refresh_access_token(&client, &base, "c", "r")
            .await
            .unwrap_err();
        assert_eq!(error.terminal, terminal, "{reply:?}: {}", error.message);
    }
    let base = portal(vec![(503, vec![], String::new())]).await;
    let error = refresh_access_token(&client, &base, "c", "r")
        .await
        .unwrap_err();
    assert_eq!(
        error.message,
        "Nous Portal is temporarily unavailable (HTTP 503)."
    );
}

#[test]
fn tokens_apply_to_a_credential() {
    let mut credential = Credential::api_key("n".into(), String::new(), None);
    credential.refresh_token = Some("old".into());
    credential.last_status = Some("exhausted".into());
    let tokens = json!({
        "access_token": "new", "expires_in": 3600,
        "inference_base_url": "https://other.example/v1/", "scope": "inference:invoke"
    });
    apply_tokens(&mut credential, tokens.as_object().unwrap());
    assert_eq!(credential.access_token, "new");
    assert_eq!(credential.runtime_key(), "new");
    assert_eq!(credential.refresh_token.as_deref(), Some("old"));
    assert_eq!(
        credential.inference_base_url.as_deref(),
        Some("https://other.example/v1")
    );
    assert!(credential.last_status.is_none());
    let now = crate::pool::now();
    assert!(!is_expiring(&credential, now));
    assert!(is_expiring(&credential, now + 3500.0));
    // A plain-http portal-supplied inference URL is ignored.
    let tokens = json!({"access_token": "x", "inference_base_url": "http://evil.example/v1"});
    apply_tokens(&mut credential, tokens.as_object().unwrap());
    assert_eq!(
        credential.inference_base_url.as_deref(),
        Some("https://other.example/v1")
    );
}

#[test]
fn tokens_apply_uses_jwt_issued_lifetime_for_expiry() {
    use base64::Engine as _;
    let now = chrono::Utc::now().timestamp();
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let claims = json!({
        "scope": "inference:invoke",
        "iat": now - 10,
        "exp": now + 890
    });
    let access = format!(
        "{}.{}.sig",
        engine.encode(r#"{"alg":"RS256"}"#),
        engine.encode(claims.to_string())
    );
    let mut credential = Credential::api_key("n".into(), String::new(), None);
    let tokens = json!({"access_token": access, "expires_in": 3600});
    apply_tokens(&mut credential, tokens.as_object().unwrap());
    let expires_at =
        crate::pool::parse_timestamp(&Value::String(credential.expires_at.clone().unwrap()))
            .unwrap();
    assert!(
        expires_at >= (now + 880) as f64 && expires_at <= (now + 920) as f64,
        "{expires_at} vs {now}"
    );
    assert_eq!(
        credential.extra.get("agent_key_expires_at"),
        Some(&Value::String(credential.expires_at.clone().unwrap()))
    );
    assert!(
        credential
            .extra
            .get("agent_key_obtained_at")
            .and_then(Value::as_str)
            .is_some()
    );
}

#[test]
fn only_portal_backed_oauth_entries_refresh() {
    let mut credential = Credential::api_key("n".into(), "k".into(), None);
    assert!(refresh_portal(&credential).is_none());
    credential.auth_type = AUTH_TYPE_OAUTH.into();
    credential.refresh_token = Some("r".into());
    assert!(refresh_portal(&credential).is_none());
    credential
        .extra
        .insert("portal_base_url".into(), json!("https://portal.test/"));
    assert_eq!(
        refresh_portal(&credential).as_deref(),
        Some("https://portal.test")
    );
}
