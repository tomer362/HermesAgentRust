//! Loopback integration tests for dashboard WebSocket tickets/chat/PTY/console and the
//! OAuth/OIDC login round trip against an injectable loopback identity provider.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::ServiceExt;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use futures_util::{SinkExt, StreamExt};
use hermes_contracts::{TokenUsage, TurnEvent};
use hermes_rpc::RpcServer;
use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
use hermes_sqlite::SqliteResponseStore;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;
use tower::Layer;

use super::super::approval::ApprovalRegistry;
use super::super::idempotency::IdempotencyCache;
use super::super::responses::ResponseLocks;
use super::super::{GatewayState, profile_prefix, router};
use super::{DashboardState, Principal, oidc};

const TOKEN: &str = "synthetic-dashboard-token-32-chars";
const CLIENT_ID: &str = "test-client";

const TEST_KEY_PKCS8_B64: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDV+PyJ6x75xxLMi2jPmxeLDLZ2uRbsZuYAob0YFB2oP0nxQ8A+2QBxvoeZUKsNNypmewv/Ru0e1bEbei/FpP8jmGpJr2miwOMyFwsqqrDObfuQxw9fBrROuLrTcDkwYP0ZoqTspfYKafs3a1hqt1s/i7sSVmLpF0STrQkX9+MLpx6YRihU6QEf2QF8PnepaA26vV/8S9cXHzJ7MwiBwmqGpD4IXsmpPT/kiQOAf8H6VZTVhol84dRFMMW2CgKaGHJUVxRoZkL+myvJruZ2xZ3i/GxlcsVFn17iCQGU2XYXkZHpvTmx1JLHM7HoYDfuyfRGqwUx8nMXPZG7GKirp6ZJAgMBAAECggEACj1VVoNMMu9SKLw2KpM1M/gKhlFytaLx+E9FJZEW3z2SHAveOBO55/eSdSWNXf9JFejnCNMb11kqFdLJ1PdBp3IsifStRTbeWIAOTn8nIWXVf1brVySSvd6swCATeIt3qUGli1ag2Nw8A6mtLEQ0h2y4Kdc8+gMdSsTh1cYM1TqWeHOQ1gK3xB8oQdC9edm10GyhPA+L76ZZZhYczG+w0fCCQLHU6ujjYH+1GuDr5PqwdGh+FSDVMGqRqMMiBGIOX/czzUbGPH3vQ6eWEVgSoniTnY8vCmS8/Q/TnyhtmWycF/+X5F7nc+Kxyg10OrZDLL9KB2nylCi5+uwMjA55xQKBgQD1352B8yGR8DZCaF/JXBAAUFUaUI2/Co9xTG8GxNVdyZzVjE9UErak9dbS+qEZNHQEEmR+QALtxDU3NYOH0+yvLfsj2QtizAteodAbAvbSfm7+pPPpvkhqRcKYibnZ2wuw2AmW9wr64fxyRZeAj7RpLCvuYSrGP20Zi4tq4DdxXQKBgQDeyQWZQRqRgKfrTQIk4IqgdESrkMhwuEeX2COUejfHKXFC9fZPLv+3Cpr1W3u0wnyeprDJ0zExyJvid+PREnHROoO16c+ZoWAsCfI0H4morX0TdlrFR3w6O8Rn3HMc/klPpLHza4ZT0OD/DKdZWE9S0k0SEI1lC0unAbIjkExd3QKBgQDERr95BnsNAmJ+Ps4Ac4K+jWJygE23bRm3S1nyYF0n4pNVkg2dwtaU9z+H6tWBxnK68WfRtQ3hetk0en7GhnISIjWyl0hUlSiaYbg8Z/BbdtzqYQnp1aH/XDMNDB0WAZvij4OQRSQ5xP9+xXk9Avr1XnKveFfqLKXOV6xzJAx+bQKBgEkzyDEpIS+6FHLOZOv1E9fRHFc7RYE0K+IK1PYOipFYXqzf4MT37nIYe/4uxyEH3qbKosBOMpXnEsGBH0wtQVS8Y1a8ssgKLG2L/xd9XWAdUUG52+2CpaEEzm5KE1DthO00cnxHUmXr9mIXqE1FJRtTmpta8PrIkV0Yw43H9i/JAoGBAL4toFFTMx0YgMgnvw/uj5Zzh/burbGEzH35QC32OT2g+HDdHw3URnArxAJCpL+G/tLRiAKGO2nRPJBEbz2/O0ODeBw3uxc9ptJNaES5cnSMelQEsmzk4gyUUTydtQJ+fTqrxudmmgzfjQePF1ZSHMq+QaF4xqJbPh+iBJRbCt79";
const TEST_JWK_N: &str = "1fj8iese-ccSzItoz5sXiwy2drkW7GbmAKG9GBQdqD9J8UPAPtkAcb6HmVCrDTcqZnsL_0btHtWxG3ovxaT_I5hqSa9posDjMhcLKqqwzm37kMcPXwa0Tri603A5MGD9GaKk7KX2Cmn7N2tYardbP4u7ElZi6RdEk60JF_fjC6cemEYoVOkBH9kBfD53qWgNur1f_EvXFx8yezMIgcJqhqQ-CF7JqT0_5IkDgH_B-lWU1YaJfOHURTDFtgoCmhhyVFcUaGZC_psrya7mdsWd4vxsZXLFRZ9e4gkBlNl2F5GR6b05sdSSxzOx6GA37sn0RqsFMfJzFz2Ruxioq6emSQ";
const TEST_JWK_E: &str = "AQAB";

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn test_state(
    root: &Path,
    dashboard: Arc<DashboardState>,
    runner: Arc<dyn TurnRunner>,
) -> GatewayState {
    GatewayState {
        api_key: Arc::from("synthetic-gateway-key-32-characters"),
        model_name: Arc::from("tester"),
        profile_root: root.to_path_buf(),
        profile_name: Some("tester".to_owned()),
        idempotency_scope: Arc::from(super::super::idempotency::scope(Some("tester"), TOKEN)),
        approvals: Arc::new(ApprovalRegistry::default()),
        runs: Arc::new(super::super::runs::RunRegistry::durable(0, root.to_path_buf()).unwrap()),
        idempotency: Arc::new(IdempotencyCache::new()),
        session_chat_idempotency: Arc::new(IdempotencyCache::new()),
        responses: Arc::new(SqliteResponseStore::open(root.to_path_buf()).unwrap()),
        response_locks: Arc::new(ResponseLocks::default()),
        processes: Arc::default(),
        reviews: Arc::default(),
        dashboard,
        metrics: Arc::new(super::super::ApiMetrics::default()),
        ws_chat: Arc::new(RpcServer::new(root.to_path_buf(), runner)),
    }
}

fn test_root() -> (TempDir, std::path::PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("profiles").join("tester");
    std::fs::create_dir_all(&root).unwrap();
    (directory, root)
}

fn dashboard(oidc_config: Option<oidc::OidcConfig>) -> Arc<DashboardState> {
    let client = oidc_config.map(|config| Arc::new(oidc::OidcClient::new(config)));
    Arc::new(DashboardState::with_token(TOKEN.to_owned(), false, client))
}

async fn spawn_gateway(state: GatewayState) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app =
        axum::middleware::from_fn_with_state(state.clone(), profile_prefix).layer(router(state));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service()).await;
    });
    (format!("http://{address}"), handle)
}

fn ws_url(http_url: &str, path_and_query: &str) -> String {
    format!(
        "ws://{}{}",
        http_url.strip_prefix("http://").unwrap_or(http_url),
        path_and_query
    )
}

fn no_redirect_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(&value[index + 1..index + 3], 16)
        {
            out.push(byte);
            index += 3;
            continue;
        }
        if bytes[index] == b'+' {
            out.push(b' ');
        } else {
            out.push(bytes[index]);
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(query: &str) -> HashMap<String, String> {
    query
        .split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            Some((percent_decode(key), percent_decode(value)))
        })
        .collect()
}

fn parse_form(body: &[u8]) -> HashMap<String, String> {
    parse_query(&String::from_utf8_lossy(body))
}

fn set_cookies(response: &reqwest::Response) -> Vec<String> {
    response
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_owned)
        .collect()
}

fn find_cookie(cookies: &[String], name: &str) -> Option<String> {
    cookies.iter().find_map(|cookie| {
        let pair = cookie.split(';').next()?.trim();
        let (key, _) = pair.split_once('=')?;
        (key == name).then(|| pair.to_owned())
    })
}

fn test_b64_decode(input: &str) -> Vec<u8> {
    let mut values = Vec::new();
    for byte in input
        .bytes()
        .filter(|byte| *byte != b'\n' && *byte != b'\r')
    {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' => continue,
            _ => continue,
        };
        values.push(value);
    }
    let mut out = Vec::new();
    let mut index = 0;
    while index + 1 < values.len() {
        let b0 = values[index];
        let b1 = values[index + 1];
        out.push((b0 << 2) | (b1 >> 4));
        if index + 2 < values.len() {
            let b2 = values[index + 2];
            out.push((b1 << 4) | (b2 >> 2));
            if index + 3 < values.len() {
                out.push((b2 << 6) | values[index + 3]);
            }
        }
        index += 4;
    }
    out
}

fn test_b64url_decode(input: &str) -> Vec<u8> {
    let standard: String = input
        .chars()
        .map(|ch| match ch {
            '-' => '+',
            '_' => '/',
            other => other,
        })
        .collect();
    test_b64_decode(&standard)
}

fn sign_id_token(issuer: &str, nonce: &str) -> String {
    let header = json!({"alg": "RS256", "kid": "test-key-1", "typ": "JWT"});
    let now = now_secs();
    let claims = json!({
        "iss": issuer,
        "aud": CLIENT_ID,
        "sub": "usr_abc",
        "email": "idtoken@example.com",
        "name": "ID Token Name",
        "nonce": nonce,
        "iat": now,
        "exp": now + 900,
    });
    let header_b64 = oidc::base64url_encode(header.to_string().as_bytes());
    let payload_b64 = oidc::base64url_encode(claims.to_string().as_bytes());
    let signing_input = format!("{header_b64}.{payload_b64}");
    let der = test_b64_decode(TEST_KEY_PKCS8_B64);
    let key_pair = RsaKeyPair::from_pkcs8(&der).unwrap();
    let rng = SystemRandom::new();
    let mut signature = vec![0u8; key_pair.public().modulus_len()];
    key_pair
        .sign(
            &RSA_PKCS1_SHA256,
            &rng,
            signing_input.as_bytes(),
            &mut signature,
        )
        .unwrap();
    format!("{signing_input}.{}", oidc::base64url_encode(&signature))
}

#[derive(Default)]
struct IdpInner {
    authorize: Option<HashMap<String, String>>,
    token_requests: Vec<HashMap<String, String>>,
    revocations: Vec<HashMap<String, String>>,
    userinfo_requests: usize,
    nonce_override: Option<String>,
}

struct FakeIdp {
    issuer: String,
    inner: Mutex<IdpInner>,
}

async fn idp_discovery(State(idp): State<Arc<FakeIdp>>) -> Json<Value> {
    let issuer = &idp.issuer;
    Json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "userinfo_endpoint": format!("{issuer}/userinfo"),
        "jwks_uri": format!("{issuer}/jwks"),
        "revocation_endpoint": format!("{issuer}/revoke"),
        "token_endpoint_auth_methods_supported": ["client_secret_basic"],
    }))
}

async fn idp_authorize(
    State(idp): State<Arc<FakeIdp>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    idp.inner.lock().unwrap().authorize = Some(params.clone());
    let redirect_uri = params.get("redirect_uri").cloned().unwrap_or_default();
    let state = params.get("state").cloned().unwrap_or_default();
    let location = format!(
        "{redirect_uri}?code=good_code&state={}",
        percent_encode(&state)
    );
    (StatusCode::FOUND, [(header::LOCATION, location)]).into_response()
}

async fn idp_token(State(idp): State<Arc<FakeIdp>>, body: Bytes) -> Response {
    let form = parse_form(&body);
    let (authorize, nonce_override) = {
        let mut inner = idp.inner.lock().unwrap();
        inner.token_requests.push(form.clone());
        (inner.authorize.clone(), inner.nonce_override.clone())
    };
    let Some(authorize) = authorize else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant", "error_description": "authorize first"})),
        )
            .into_response();
    };
    let verifier = form.get("code_verifier").cloned().unwrap_or_default();
    let expected_challenge = oidc::base64url_encode(&Sha256::digest(verifier.as_bytes()));
    if form.get("code").map(String::as_str) != Some("good_code") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant", "error_description": "bad code"})),
        )
            .into_response();
    }
    if authorize.get("code_challenge").map(String::as_str) != Some(expected_challenge.as_str()) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant", "error_description": "pkce_mismatch"})),
        )
            .into_response();
    }
    if let (Some(expected), Some(actual)) =
        (authorize.get("redirect_uri"), form.get("redirect_uri"))
        && expected != actual
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant", "error_description": "redirect_uri_mismatch"})),
        )
            .into_response();
    }
    let nonce = nonce_override
        .or_else(|| authorize.get("nonce").cloned())
        .unwrap_or_default();
    let id_token = sign_id_token(&idp.issuer, &nonce);
    Json(json!({
        "access_token": "opaque-at",
        "token_type": "Bearer",
        "refresh_token": "rt_initial",
        "expires_in": 3600,
        "id_token": id_token,
    }))
    .into_response()
}

async fn idp_userinfo(State(idp): State<Arc<FakeIdp>>, headers: HeaderMap) -> Response {
    let authorized = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        == Some("Bearer opaque-at");
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": "invalid_token"})),
        )
            .into_response();
    }
    idp.inner.lock().unwrap().userinfo_requests += 1;
    Json(json!({
        "sub": "usr_abc",
        "email": "alice@example.com",
        "name": "Alice Example",
        "org_id": "org-123",
    }))
    .into_response()
}

async fn idp_jwks() -> Json<Value> {
    Json(json!({
        "keys": [{
            "kty": "RSA",
            "use": "sig",
            "alg": "RS256",
            "kid": "test-key-1",
            "n": TEST_JWK_N,
            "e": TEST_JWK_E,
        }]
    }))
}

async fn idp_revoke(State(idp): State<Arc<FakeIdp>>, body: Bytes) -> Json<Value> {
    idp.inner
        .lock()
        .unwrap()
        .revocations
        .push(parse_form(&body));
    Json(json!({}))
}

async fn spawn_idp() -> (String, Arc<FakeIdp>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let issuer = format!("http://{address}");
    let idp = Arc::new(FakeIdp {
        issuer: issuer.clone(),
        inner: Mutex::default(),
    });
    let app = Router::new()
        .route("/.well-known/openid-configuration", get(idp_discovery))
        .route("/authorize", get(idp_authorize))
        .route("/token", post(idp_token))
        .route("/userinfo", get(idp_userinfo))
        .route("/jwks", get(idp_jwks))
        .route("/revoke", post(idp_revoke))
        .with_state(idp.clone());
    tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service()).await;
    });
    (issuer, idp)
}

struct ScriptedRunner;

#[async_trait]
impl TurnRunner for ScriptedRunner {
    fn route_info(&self) -> RouteInfo {
        RouteInfo {
            model: "scripted-model".to_owned(),
            provider: "scripted".to_owned(),
        }
    }

    async fn run(
        &self,
        _request: TurnRunRequest,
        events: mpsc::Sender<TurnEvent>,
        _cancel: CancellationToken,
    ) -> Result<TurnOutcome, TurnFailure> {
        let _ = events
            .send(TurnEvent::Text {
                delta: "Hello".to_owned(),
            })
            .await;
        tokio::time::sleep(Duration::from_millis(10)).await;
        let _ = events
            .send(TurnEvent::Text {
                delta: " world".to_owned(),
            })
            .await;
        Ok(TurnOutcome {
            response: "Hello world".to_owned(),
            usage: TokenUsage::default(),
            model: "scripted-model".to_owned(),
            provider: "scripted".to_owned(),
            transcript: None,
        })
    }
}

async fn ws_recv_json<S>(ws: &mut WebSocketStream<S>) -> Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        let message = tokio::time::timeout(Duration::from_secs(5), ws.next())
            .await
            .expect("timed out waiting for ws message")
            .expect("ws closed")
            .expect("ws message error");
        match message {
            Message::Text(text) => return serde_json::from_str(text.as_str()).unwrap(),
            Message::Binary(bytes) => return serde_json::from_slice(&bytes).unwrap(),
            Message::Close(_) => panic!("ws closed before a JSON frame"),
            _ => {}
        }
    }
}

async fn ws_send_json<S>(ws: &mut WebSocketStream<S>, value: &Value)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    ws.send(Message::Text(value.to_string().into()))
        .await
        .unwrap();
}

async fn ws_request<S>(ws: &mut WebSocketStream<S>, id: u64, method: &str, params: Value) -> Value
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    ws_send_json(
        ws,
        &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
    .await;
    loop {
        let frame = ws_recv_json(ws).await;
        if frame.get("id").and_then(Value::as_u64) == Some(id) {
            return frame;
        }
    }
}

fn oidc_config(issuer: &str) -> oidc::OidcConfig {
    oidc::OidcConfig {
        issuer: issuer.trim_end_matches('/').to_owned(),
        client_id: CLIENT_ID.to_owned(),
        client_secret: String::new(),
        scopes: "openid profile email".to_owned(),
    }
}

async fn begin_login(client: &reqwest::Client, base: &str, next: &str) -> (String, String, Value) {
    let url = format!(
        "{base}/auth/login?provider=self-hosted&next={}",
        percent_encode(next)
    );
    let response = client.get(url).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    let location = response
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let cookies = set_cookies(&response);
    let pkce = find_cookie(&cookies, "hermes_session_pkce").expect("pkce cookie");
    let query = location
        .split_once('?')
        .map(|(_, query)| query)
        .unwrap_or("");
    let params = parse_query(query);
    (location, pkce, json!(params))
}

async fn visit_authorize(client: &reqwest::Client, location: &str) -> String {
    let response = client.get(location).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    response
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
async fn oidc_pkce_login_user_mapping_and_logout() {
    let (_dir, root) = test_root();
    let (issuer, idp) = spawn_idp().await;
    let dashboard = dashboard(Some(oidc_config(&issuer)));
    let state = test_state(&root, dashboard.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();

    let (authorize_url, pkce_cookie, params) = begin_login(&client, &base, "/sessions").await;
    assert_eq!(params["response_type"], "code");
    assert_eq!(params["client_id"], CLIENT_ID);
    assert_eq!(params["code_challenge_method"], "S256");
    assert_eq!(params["scope"], "openid profile email");
    assert!(params["state"].as_str().is_some_and(|v| !v.is_empty()));
    assert!(params["nonce"].as_str().is_some_and(|v| !v.is_empty()));
    assert!(
        params["code_challenge"]
            .as_str()
            .is_some_and(|v| !v.is_empty())
    );
    assert_eq!(
        params["redirect_uri"].as_str().unwrap(),
        format!("{base}/auth/callback")
    );

    let callback_url = visit_authorize(&client, &authorize_url).await;
    assert!(callback_url.starts_with(&format!("{base}/auth/callback")));

    let callback = client
        .get(&callback_url)
        .header(header::COOKIE, &pkce_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(callback.status(), StatusCode::FOUND);
    assert_eq!(
        callback.headers().get(header::LOCATION).unwrap(),
        "/sessions"
    );
    let cookies = set_cookies(&callback);
    let session_cookie = find_cookie(&cookies, "hermes_session_at").expect("session cookie");
    assert!(
        cookies
            .iter()
            .any(|cookie| cookie.starts_with("hermes_session_pkce=;"))
    );
    {
        let inner = idp.inner.lock().unwrap();
        assert_eq!(inner.token_requests.len(), 1);
        assert!(!inner.token_requests[0]["code_verifier"].is_empty());
        assert_eq!(inner.userinfo_requests, 1);
    }

    let me = client
        .get(format!("{base}/api/auth/me"))
        .header(header::COOKIE, &session_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), StatusCode::OK);
    let me: Value = me.json().await.unwrap();
    assert_eq!(me["user_id"], "usr_abc");
    assert_eq!(me["email"], "alice@example.com");
    assert_eq!(me["display_name"], "Alice Example");
    assert_eq!(me["org_id"], "org-123");
    assert_eq!(me["provider"], "self-hosted");
    assert!(me["expires_at"].as_i64().unwrap() > now_secs());

    let providers: Value = client
        .get(format!("{base}/api/auth/providers"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        providers["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|provider| provider["name"] == "self-hosted")
    );

    let logout = client
        .post(format!("{base}/auth/logout"))
        .header(header::COOKIE, &session_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::FOUND);
    assert_eq!(logout.headers().get(header::LOCATION).unwrap(), "/login");
    let cleared = set_cookies(&logout);
    assert!(
        cleared
            .iter()
            .any(|cookie| cookie.starts_with("hermes_session_at=;"))
    );
    {
        let inner = idp.inner.lock().unwrap();
        assert_eq!(inner.revocations.len(), 1);
        assert_eq!(inner.revocations[0]["token"], "rt_initial");
        assert_eq!(inner.revocations[0]["token_type_hint"], "refresh_token");
    }
    let me_after = client
        .get(format!("{base}/api/auth/me"))
        .header(header::COOKIE, &session_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(me_after.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn oidc_rejects_state_nonce_and_pkce_mismatches() {
    let (_dir, root) = test_root();
    let (issuer, idp) = spawn_idp().await;
    let dashboard = dashboard(Some(oidc_config(&issuer)));
    let state = test_state(&root, dashboard.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();

    // State mismatch.
    let (_authorize, pkce_cookie, _params) = begin_login(&client, &base, "/").await;
    let bad_state = client
        .get(format!("{base}/auth/callback?code=good_code&state=wrong"))
        .header(header::COOKIE, &pkce_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_state.status(), StatusCode::BAD_REQUEST);
    assert!(
        set_cookies(&bad_state)
            .iter()
            .all(|cookie| !cookie.starts_with("hermes_session_at="))
    );

    // Nonce mismatch from the ID token.
    idp.inner.lock().unwrap().nonce_override = Some("wrong-nonce".to_owned());
    let (authorize_url, pkce_cookie, _params) = begin_login(&client, &base, "/").await;
    let callback_url = visit_authorize(&client, &authorize_url).await;
    let callback = client
        .get(&callback_url)
        .header(header::COOKIE, &pkce_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(callback.status(), StatusCode::BAD_REQUEST);
    let body = callback.text().await.unwrap();
    assert!(body.contains("nonce"), "{body}");
    idp.inner.lock().unwrap().nonce_override = None;

    // PKCE verifier mismatch (cookie tampered after authorize).
    let (authorize_url, pkce_cookie, params) = begin_login(&client, &base, "/").await;
    let _callback_url = visit_authorize(&client, &authorize_url).await;
    let raw = pkce_cookie.split_once('=').unwrap().1;
    let mut payload: Value = serde_json::from_slice(&test_b64url_decode(raw)).unwrap();
    payload["verifier"] = json!("wrong-verifier");
    let tampered = format!(
        "hermes_session_pkce={}",
        oidc::base64url_encode(payload.to_string().as_bytes())
    );
    let callback = client
        .get(format!(
            "{base}/auth/callback?code=good_code&state={}",
            percent_encode(params["state"].as_str().unwrap())
        ))
        .header(header::COOKIE, &tampered)
        .send()
        .await
        .unwrap();
    assert_eq!(callback.status(), StatusCode::BAD_REQUEST);
    let callback_cookies = set_cookies(&callback);
    let body = callback.text().await.unwrap();
    assert!(
        body.contains("pkce_mismatch") || body.contains("invalid_grant"),
        "{body}"
    );
    assert!(
        callback_cookies
            .iter()
            .all(|cookie| !cookie.starts_with("hermes_session_at="))
    );
}

#[tokio::test]
async fn ws_ticket_expiry_and_single_use() {
    let (_dir, root) = test_root();
    let dashboard = dashboard(None);
    let state = test_state(&root, dashboard.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;

    // Missing credentials reject the upgrade.
    assert!(
        tokio_tungstenite::connect_async(ws_url(&base, "/api/ws"))
            .await
            .is_err()
    );

    // Expired ticket rejects the upgrade.
    let expired =
        dashboard.mint_ticket_with_ttl(&Principal::token(false), Duration::from_millis(25));
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        tokio_tungstenite::connect_async(ws_url(&base, &format!("/api/ws?ticket={expired}")))
            .await
            .is_err()
    );

    // Authenticated REST mint returns a 30 s ticket that opens exactly one socket.
    let response = no_redirect_client()
        .post(format!("{base}/api/auth/ws-ticket"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["ttl_seconds"], 30);
    let ticket = body["ticket"].as_str().unwrap().to_owned();
    let (mut ws, _) =
        tokio_tungstenite::connect_async(ws_url(&base, &format!("/api/ws?ticket={ticket}")))
            .await
            .unwrap();
    let ready = ws_recv_json(&mut ws).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");
    ws.close(None).await.unwrap();
    assert!(
        tokio_tungstenite::connect_async(ws_url(&base, &format!("/api/ws?ticket={ticket}")))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn ws_chat_streams_replays_and_resumes() {
    let (_dir, root) = test_root();
    let dashboard = dashboard(None);
    let state = test_state(&root, dashboard.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;

    let ticket = dashboard.mint_ticket(&Principal::token(false));
    let (mut ws, _) =
        tokio_tungstenite::connect_async(ws_url(&base, &format!("/api/ws?ticket={ticket}")))
            .await
            .unwrap();
    let ready = ws_recv_json(&mut ws).await;
    assert_eq!(ready["params"]["type"], "gateway.ready");

    let created = ws_request(
        &mut ws,
        1,
        "session.create",
        json!({"cwd": root.to_string_lossy(), "title": "ws chat"}),
    )
    .await;
    let session_id = created["result"]["session_id"].as_str().unwrap().to_owned();

    ws_send_json(
        &mut ws,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "prompt.submit",
            "params": {"session_id": session_id, "text": "hi"},
        }),
    )
    .await;
    let mut got_response = false;
    let mut completed = false;
    let mut deltas = Vec::new();
    let mut saw_start = false;
    while !got_response || !completed {
        let frame = ws_recv_json(&mut ws).await;
        if frame.get("id").and_then(Value::as_u64) == Some(2) {
            assert_eq!(frame["result"]["status"], "streaming");
            got_response = true;
        } else if frame["method"] == "event" {
            match frame["params"]["type"].as_str().unwrap_or("") {
                "message.start" => saw_start = true,
                "message.delta" => deltas.push(
                    frame["params"]["payload"]["text"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                ),
                "message.complete" => {
                    assert_eq!(frame["params"]["payload"]["text"], "Hello world");
                    assert_eq!(frame["params"]["payload"]["status"], "complete");
                    completed = true;
                }
                _ => {}
            }
        }
    }
    assert!(saw_start);
    assert_eq!(deltas, vec!["Hello", " world"]);

    let replay = ws_request(
        &mut ws,
        3,
        "session.events.since",
        json!({"session_id": session_id, "last_seen": 0}),
    )
    .await;
    let events = replay["result"]["events"].as_array().unwrap();
    assert!(events.len() >= 4, "{events:?}");
    let latest_seq = replay["result"]["latest_seq"].as_u64().unwrap();
    assert_eq!(replay["result"]["truncated"], false);
    ws.close(None).await.unwrap();

    // A fresh socket with a fresh ticket replays the same events and resumes the session.
    let ticket = dashboard.mint_ticket(&Principal::token(false));
    let (mut ws, _) =
        tokio_tungstenite::connect_async(ws_url(&base, &format!("/api/ws?ticket={ticket}")))
            .await
            .unwrap();
    let _ready = ws_recv_json(&mut ws).await;
    let replay_after = ws_request(
        &mut ws,
        1,
        "session.events.since",
        json!({"session_id": session_id, "last_seen": 0}),
    )
    .await;
    assert_eq!(
        replay_after["result"]["events"].as_array().unwrap().len(),
        events.len()
    );
    assert_eq!(
        replay_after["result"]["latest_seq"].as_u64().unwrap(),
        latest_seq
    );
    let resumed = ws_request(
        &mut ws,
        2,
        "session.resume",
        json!({"session_id": session_id}),
    )
    .await;
    assert_eq!(resumed["result"]["session_id"], session_id);
    let rendered = resumed["result"]["messages"].to_string();
    assert!(rendered.contains("Hello world"), "{rendered}");
    ws.close(None).await.unwrap();
}

#[cfg(unix)]
async fn ws_read_pty_until<S>(ws: &mut WebSocketStream<S>, needle: &str) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut collected = String::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let next = tokio::time::timeout(remaining, ws.next())
            .await
            .expect("timed out waiting for PTY output");
        let Some(message) = next else {
            panic!("PTY socket closed early: {collected:?}");
        };
        let message = message.unwrap();
        match message {
            Message::Binary(bytes) => {
                collected.push_str(&String::from_utf8_lossy(&bytes));
            }
            Message::Text(text) => collected.push_str(text.as_str()),
            Message::Close(_) => panic!("PTY socket closed early: {collected:?}"),
            _ => {}
        }
        if collected.contains(needle) {
            return collected;
        }
    }
}

#[cfg(unix)]
fn process_alive(pid: &str) -> bool {
    std::process::Command::new("kill")
        .args(["-0", pid])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(unix)]
#[tokio::test]
async fn pty_ws_auth_io_limits_and_cancel() {
    let (_dir, root) = test_root();
    let dashboard = dashboard(None);
    let state = test_state(&root, dashboard.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;

    // No ticket: upgrade rejected.
    assert!(
        tokio_tungstenite::connect_async(ws_url(&base, "/api/pty"))
            .await
            .is_err()
    );

    // IO echo through a shell/cat PTY bridge.
    let ticket = dashboard.mint_ticket(&Principal::token(false));
    let command = percent_encode("printf 'PTY_READY\\n'; cat");
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/pty?ticket={ticket}&command={command}"),
    ))
    .await
    .unwrap();
    let output = ws_read_pty_until(&mut ws, "PTY_READY").await;
    assert!(output.contains("PTY_READY"));
    ws.send(Message::Text("HELLO_PTY\r".into())).await.unwrap();
    let echoed = ws_read_pty_until(&mut ws, "HELLO_PTY").await;
    assert!(echoed.contains("HELLO_PTY"));
    // Resize control frame is accepted without being written to the PTY.
    ws.send(Message::Text("\x1b[RESIZE:80;24]".into()))
        .await
        .unwrap();
    ws.close(None).await.unwrap();

    // Oversized input closes with a 1009 policy/size close.
    let ticket = dashboard.mint_ticket(&Principal::token(false));
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/pty?ticket={ticket}&command=cat"),
    ))
    .await
    .unwrap();
    ws.send(Message::Binary(vec![b'a'; 70 * 1024].into()))
        .await
        .unwrap();
    let mut saw_close = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline {
        let next = tokio::time::timeout(Duration::from_secs(1), ws.next()).await;
        match next {
            Ok(Some(Ok(Message::Close(Some(frame))))) => {
                assert_eq!(u16::from(frame.code), 1009);
                saw_close = true;
                break;
            }
            Ok(Some(Ok(Message::Close(None)))) => {
                saw_close = true;
                break;
            }
            Ok(Some(Ok(Message::Text(text)))) => {
                if text.as_str().contains("limit") {
                    saw_close = true;
                }
            }
            Ok(Some(Ok(Message::Binary(_)))) => {}
            _ => break,
        }
    }
    assert!(saw_close, "oversized PTY input must close the socket");

    // Disconnect kills the PTY process group.
    let ticket = dashboard.mint_ticket(&Principal::token(false));
    let command = percent_encode("echo PID:$$; sleep 30");
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/pty?ticket={ticket}&command={command}"),
    ))
    .await
    .unwrap();
    let output = ws_read_pty_until(&mut ws, "PID:").await;
    let pid = output
        .lines()
        .find_map(|line| line.trim().strip_prefix("PID:"))
        .unwrap()
        .trim()
        .to_owned();
    assert!(process_alive(&pid), "PID line output: {output:?}");
    ws.close(None).await.unwrap();
    let mut dead = false;
    for _ in 0..30 {
        if !process_alive(&pid) {
            dead = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(dead, "PTY child {pid} survived disconnect");
}

#[cfg(unix)]
#[tokio::test]
async fn console_ws_ready_commands_and_cancel() {
    let (_dir, root) = test_root();
    let dashboard = dashboard(None);
    let state = test_state(&root, dashboard.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    assert!(
        tokio_tungstenite::connect_async(ws_url(&base, "/api/console"))
            .await
            .is_err()
    );

    let ticket = dashboard.mint_ticket(&Principal::token(false));
    let (mut ws, _) =
        tokio_tungstenite::connect_async(ws_url(&base, &format!("/api/console?ticket={ticket}")))
            .await
            .unwrap();
    let ready = ws_recv_json(&mut ws).await;
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["prompt"], "hermes> ");
    ws_send_json(&mut ws, &json!({"type": "ping"})).await;
    let pong = ws_recv_json(&mut ws).await;
    assert_eq!(pong["type"], "pong");

    ws_send_json(
        &mut ws,
        &json!({"type": "input", "line": "printf CONSOLE_OK"}),
    )
    .await;
    let mut output = String::new();
    let mut completed = false;
    while !completed {
        let frame = ws_recv_json(&mut ws).await;
        match frame["type"].as_str().unwrap_or("") {
            "output" => {
                if let Some(data) = frame["data"].as_str() {
                    output.push_str(data);
                }
            }
            "complete" => {
                assert_eq!(frame["status"], "ok");
                completed = true;
            }
            _ => {}
        }
    }
    assert!(output.contains("CONSOLE_OK"), "{output:?}");

    ws_send_json(&mut ws, &json!({"type": "input", "line": "sleep 30"})).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    ws_send_json(&mut ws, &json!({"type": "cancel"})).await;
    let mut cancelled = false;
    for _ in 0..20 {
        let frame = ws_recv_json(&mut ws).await;
        if frame["type"] == "complete" && frame["status"] == "cancelled" {
            cancelled = true;
            break;
        }
    }
    assert!(cancelled);
    ws.close(None).await.unwrap();
}
