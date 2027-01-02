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
use ring::signature::{
    ECDSA_P256_SHA256_ASN1_SIGNING, RSA_PKCS1_SHA256, RSA_PSS_SHA256, RsaKeyPair,
};
use ring::signature::{EcdsaKeyPair, KeyPair};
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

pub(super) const TOKEN: &str = "synthetic-dashboard-token-32-chars";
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

pub(super) fn test_state(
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
        clarify: Arc::new(crate::clarify::ClarifyRegistry::new()),
        runs: Arc::new(super::super::runs::RunRegistry::durable(0, root.to_path_buf()).unwrap()),
        idempotency: Arc::new(IdempotencyCache::new()),
        session_chat_idempotency: Arc::new(IdempotencyCache::new()),
        session_stream_idempotency: Arc::new(IdempotencyCache::new()),
        responses: Arc::new(SqliteResponseStore::open(root.to_path_buf()).unwrap()),
        response_locks: Arc::new(ResponseLocks::default()),
        processes: Arc::default(),
        subagents: Arc::new(super::super::GatewaySubagents::new(root)),
        reviews: Arc::default(),
        memory_sessions: Arc::default(),
        prompt_cache_sessions: Arc::default(),
        dashboard,
        metrics: Arc::new(super::super::ApiMetrics::default()),
        ws_chat: Arc::new(RpcServer::new(root.to_path_buf(), runner)),
        acp: Arc::new(hermes_acp::AcpServer::with_profile_backend(
            root.to_path_buf(),
        )),
    }
}

pub(super) fn test_root() -> (TempDir, std::path::PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path().join("profiles").join("tester");
    std::fs::create_dir_all(&root).unwrap();
    (directory, root)
}

struct DisabledProfileAliasManager;

impl super::profiles_admin::ProfileAliasManager for DisabledProfileAliasManager {
    fn create_for(&self, _profile_name: &str) -> super::profiles_admin::ProfileAliasOutcome {
        super::profiles_admin::ProfileAliasOutcome::Skipped
    }

    fn remove_for(&self, _profile_name: &str) -> bool {
        false
    }
}

struct DisabledProfileHubSkillInstaller;

impl super::profiles_admin::ProfileHubSkillInstaller for DisabledProfileHubSkillInstaller {
    fn install(
        &self,
        _profile_name: &str,
        _identifier: &str,
    ) -> super::profiles_admin::ProfileHubSkillOutcome {
        super::profiles_admin::ProfileHubSkillOutcome::Failed(
            "hub-skill installer is not injected in tests".to_owned(),
        )
    }
}

pub(super) fn dashboard(oidc_config: Option<oidc::OidcConfig>) -> Arc<DashboardState> {
    let client = oidc_config.map(|config| Arc::new(oidc::OidcClient::new(config)));
    let state = DashboardState::with_token(TOKEN.to_owned(), false, client);
    // Tests never touch the real ~/.local/bin or spawn detached helper processes unless a test
    // injects a recording seam explicitly.
    state.set_profile_alias_manager(Arc::new(DisabledProfileAliasManager));
    state.set_profile_hub_skill_installer(Arc::new(DisabledProfileHubSkillInstaller));
    Arc::new(state)
}

pub(super) async fn spawn_gateway(state: GatewayState) -> (String, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app =
        axum::middleware::from_fn_with_state(state.clone(), profile_prefix).layer(router(state));
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service()).await;
    });
    (format!("http://{address}"), handle)
}

pub(super) fn ws_url(http_url: &str, path_and_query: &str) -> String {
    format!(
        "ws://{}{}",
        http_url.strip_prefix("http://").unwrap_or(http_url),
        path_and_query
    )
}

pub(super) fn no_redirect_client() -> reqwest::Client {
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

fn der_ecdsa_to_jws(der: &[u8], coordinate_len: usize) -> Vec<u8> {
    let mut offset = 2usize;
    if der[1] & 0x80 != 0 {
        offset += (der[1] & 0x7f) as usize;
    }
    let mut out = Vec::with_capacity(coordinate_len * 2);
    for _ in 0..2 {
        assert_eq!(der[offset], 0x02);
        let len = der[offset + 1] as usize;
        let value = &der[offset + 2..offset + 2 + len];
        let value = value
            .iter()
            .position(|byte| *byte != 0)
            .map(|index| &value[index..])
            .unwrap_or(&[]);
        let mut padded = vec![0u8; coordinate_len - value.len()];
        padded.extend_from_slice(value);
        out.extend_from_slice(&padded);
        offset += 2 + len;
    }
    out
}

fn sign_id_token_for(issuer: &str, nonce: &str, alg: &str, ec_pkcs8: Option<&[u8]>) -> String {
    let header = json!({"alg": alg, "kid": "test-key-1", "typ": "JWT"});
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
    let rng = SystemRandom::new();
    let signature = if alg == "ES256" {
        let pkcs8 = ec_pkcs8.expect("EC key generated");
        let key_pair =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8, &rng).unwrap();
        let der = key_pair.sign(&rng, signing_input.as_bytes()).unwrap();
        der_ecdsa_to_jws(der.as_ref(), 32)
    } else {
        let der = test_b64_decode(TEST_KEY_PKCS8_B64);
        let key_pair = RsaKeyPair::from_pkcs8(&der).unwrap();
        let mut signature = vec![0u8; key_pair.public().modulus_len()];
        if alg.starts_with("PS") {
            key_pair
                .sign(
                    &RSA_PSS_SHA256,
                    &rng,
                    signing_input.as_bytes(),
                    &mut signature,
                )
                .unwrap();
        } else {
            key_pair
                .sign(
                    &RSA_PKCS1_SHA256,
                    &rng,
                    signing_input.as_bytes(),
                    &mut signature,
                )
                .unwrap();
        }
        signature
    };
    format!("{signing_input}.{}", oidc::base64url_encode(&signature))
}

struct IdpInner {
    authorize: Option<HashMap<String, String>>,
    token_requests: Vec<HashMap<String, String>>,
    revocations: Vec<HashMap<String, String>>,
    userinfo_requests: usize,
    nonce_override: Option<String>,
    alg: String,
    ec_pkcs8: Option<Vec<u8>>,
    ec_jwk: Option<Value>,
}

impl Default for IdpInner {
    fn default() -> Self {
        Self {
            authorize: None,
            token_requests: Vec::new(),
            revocations: Vec::new(),
            userinfo_requests: 0,
            nonce_override: None,
            alg: "RS256".to_owned(),
            ec_pkcs8: None,
            ec_jwk: None,
        }
    }
}

struct FakeIdp {
    issuer: String,
    inner: Mutex<IdpInner>,
}

impl FakeIdp {
    fn set_alg(&self, alg: &str) {
        let mut inner = self.inner.lock().unwrap();
        inner.alg = alg.to_owned();
        if alg == "ES256" && inner.ec_pkcs8.is_none() {
            let rng = SystemRandom::new();
            let pkcs8 =
                EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng).unwrap();
            let key_pair =
                EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8.as_ref(), &rng)
                    .unwrap();
            let public = key_pair.public_key().as_ref();
            assert_eq!(public.len(), 65);
            assert_eq!(public[0], 4);
            inner.ec_jwk = Some(json!({
                "kty": "EC",
                "use": "sig",
                "alg": "ES256",
                "crv": "P-256",
                "kid": "test-key-1",
                "x": oidc::base64url_encode(&public[1..33]),
                "y": oidc::base64url_encode(&public[33..65]),
            }));
            inner.ec_pkcs8 = Some(pkcs8.as_ref().to_vec());
        }
    }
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
    let (authorize, nonce_override, alg, ec_pkcs8) = {
        let mut inner = idp.inner.lock().unwrap();
        inner.token_requests.push(form.clone());
        (
            inner.authorize.clone(),
            inner.nonce_override.clone(),
            inner.alg.clone(),
            inner.ec_pkcs8.clone(),
        )
    };
    if form.get("grant_type").map(String::as_str) == Some("refresh_token") {
        if form.get("refresh_token").map(String::as_str) != Some("rt_initial") {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "refresh_expired"})),
            )
                .into_response();
        }
        let id_token = sign_id_token_for(&idp.issuer, "", &alg, ec_pkcs8.as_deref());
        return Json(json!({
            "access_token": "opaque-at-2",
            "token_type": "Bearer",
            "refresh_token": "rt_rotated",
            "expires_in": 3600,
            "id_token": id_token,
        }))
        .into_response();
    }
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
    let id_token = sign_id_token_for(&idp.issuer, &nonce, &alg, ec_pkcs8.as_deref());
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
    let authorized = matches!(
        headers
            .get(header::AUTHORIZATION)
            .and_then(|value| value.to_str().ok()),
        Some("Bearer opaque-at" | "Bearer opaque-at-2")
    );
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

async fn idp_jwks(State(idp): State<Arc<FakeIdp>>) -> Json<Value> {
    let inner = idp.inner.lock().unwrap();
    if inner.alg == "ES256" {
        return Json(json!({"keys": [inner.ec_jwk.clone().unwrap()]}));
    }
    Json(json!({
        "keys": [{
            "kty": "RSA",
            "use": "sig",
            "alg": inner.alg,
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

pub(super) struct ScriptedRunner;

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

#[tokio::test]
async fn dashboard_session_mutations_export_fork_model_and_status() {
    let (_dir, root) = test_root();
    let dashboard = dashboard(None);
    let state = test_state(&root, dashboard, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();

    // Dashboard-session creation works through the deployment token.
    let response = client
        .post(format!("{base}/api/sessions"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .json(&json!({
            "id": "dash-mut-1",
            "title": "  My Chat  ",
            "source": "dashboard",
            "system_prompt": "sys"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let created: Value = response.json().await.unwrap();
    assert_eq!(created["object"], "hermes.session");
    assert_eq!(created["session"]["id"], "dash-mut-1");
    assert_eq!(created["session"]["title"], "My Chat");
    assert_eq!(created["session"]["source"], "dashboard");

    // Rename + pin through PATCH, then archive/unarchive.
    let response = client
        .patch(format!("{base}/api/sessions/dash-mut-1"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .json(&json!({"title": "Renamed", "pinned": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let patched: Value = response.json().await.unwrap();
    assert_eq!(patched["session"]["title"], "Renamed");
    assert_eq!(patched["session"]["pinned"], true);
    assert_eq!(patched["session"]["hidden"], false);

    let response = client
        .patch(format!("{base}/api/sessions/dash-mut-1"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .json(&json!({"archived": true, "pinned": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let archived: Value = response.json().await.unwrap();
    assert_eq!(archived["session"]["archived"], true);
    assert_eq!(archived["session"]["pinned"], false);

    let response = client
        .patch(format!("{base}/api/sessions/dash-mut-1"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .json(&json!({"archived": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Session status projection.
    let status: Value = client
        .get(format!("{base}/api/sessions/dash-mut-1/status"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["object"], "hermes.session.status");
    assert_eq!(status["session_id"], "dash-mut-1");
    assert_eq!(status["exists"], true);
    assert_eq!(status["archived"], false);
    assert_eq!(status["message_count"], 0);
    assert_eq!(status["has_system_prompt"], true);

    // Export includes session metadata and messages.
    let exported: Value = client
        .get(format!("{base}/api/sessions/dash-mut-1/export"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(exported["id"], "dash-mut-1");
    assert_eq!(exported["messages"], json!([]));
    assert!(exported.get("_lineage_root_id").is_none());

    // Fork + delete.
    let response = client
        .post(format!("{base}/api/sessions/dash-mut-1/fork"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .json(&json!({"id": "dash-mut-child", "title": "Child"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let forked: Value = response.json().await.unwrap();
    assert_eq!(forked["session"]["id"], "dash-mut-child");
    assert_eq!(forked["session"]["parent_session_id"], "dash-mut-1");

    let response = client
        .delete(format!("{base}/api/sessions/dash-mut-child"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let deleted: Value = response.json().await.unwrap();
    assert_eq!(deleted["deleted"], true);
    let missing = client
        .get(format!("{base}/api/sessions/dash-mut-child"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // Per-session model lock route shares the dashboard auth path.
    let locked = client
        .post(format!("{base}/api/sessions/dash-mut-1/model"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .json(&json!({"provider": "fixture", "model": "m-next"}))
        .send()
        .await
        .unwrap();
    assert_eq!(locked.status(), StatusCode::OK);
    let locked: Value = locked.json().await.unwrap();
    assert_eq!(locked["object"], "hermes.session.model_lock");
    let detail: Value = client
        .get(format!("{base}/api/sessions/dash-mut-1"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(detail["model"], "m-next");

    // Mutation routes still fail closed without auth.
    let unauthorized = client
        .post(format!("{base}/api/sessions"))
        .json(&json!({"id": "should-not-exist"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let unauthorized = client
        .delete(format!("{base}/api/sessions/dash-mut-1"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn dashboard_model_set_preserves_config_and_live_options_read_profile_env() {
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "# keep this comment\nmodel:\n  default: old-model\n  context_length: 8192\n",
    )
    .unwrap();
    std::fs::write(root.join(".env"), "OPENAI_API_KEY=sk-profile-env\n").unwrap();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();

    let response = client
        .post(format!("{base}/api/model/set"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .json(&json!({"scope": "main", "model": "next-model", "provider": "openai"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["ok"], true);
    assert_eq!(body["model"], "next-model");
    let written = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    assert!(written.contains("# keep this comment"), "{written}");
    assert!(written.contains("default: next-model"), "{written}");
    assert!(written.contains("context_length: 8192"), "{written}");
    assert!(written.contains("provider: openai"), "{written}");

    let options: Value = client
        .get(format!("{base}/api/model/options?include_unconfigured=1"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(options["model"], "next-model");
    assert!(
        options["providers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["slug"] == "openai-api" && row["authenticated"] == true),
        "{options}"
    );

    // Unsupported scopes/credentials fail closed without touching config.
    let auxiliary = client
        .post(format!("{base}/api/model/set"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .json(&json!({"scope": "auxiliary", "model": "x"}))
        .send()
        .await
        .unwrap();
    assert_eq!(auxiliary.status(), StatusCode::BAD_REQUEST);
    let secret = client
        .post(format!("{base}/api/model/set"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .json(&json!({"scope": "main", "model": "x", "api_key": "sk-nope"}))
        .send()
        .await
        .unwrap();
    assert_eq!(secret.status(), StatusCode::BAD_REQUEST);
    assert!(
        !std::fs::read_to_string(root.join("config.yaml"))
            .unwrap()
            .contains("sk-nope")
    );
}

#[tokio::test]
async fn pub_events_ws_broadcast_and_channel_validation() {
    let (_dir, root) = test_root();
    let dashboard = dashboard(None);
    let state = test_state(&root, dashboard.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;

    // Missing auth and invalid channels fail before upgrade.
    assert!(
        tokio_tungstenite::connect_async(ws_url(&base, "/api/events?channel=chan1"))
            .await
            .is_err()
    );
    assert!(
        tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!("/api/events?channel=bad%20name&token={TOKEN}")
        ))
        .await
        .is_err()
    );

    let events_ticket = dashboard.mint_ticket(&Principal::token(false));
    let (mut events, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/events?channel=chan1&ticket={events_ticket}"),
    ))
    .await
    .unwrap();
    let pub_ticket = dashboard.mint_ticket(&Principal::token(false));
    let (mut publisher, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/pub?channel=chan1&ticket={pub_ticket}"),
    ))
    .await
    .unwrap();
    publisher
        .send(Message::Text(
            "{\"type\":\"message.delta\",\"seq\":1}".into(),
        ))
        .await
        .unwrap();
    let received = tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .expect("timed out waiting for broadcast")
        .expect("events socket closed")
        .expect("events frame error");
    let Message::Text(text) = received else {
        panic!("expected text broadcast, got {received:?}");
    };
    assert_eq!(text.as_str(), "{\"type\":\"message.delta\",\"seq\":1}");
    publisher
        .send(Message::Text("second".into()))
        .await
        .unwrap();
    let received = tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .expect("timed out waiting for second broadcast")
        .expect("events socket closed")
        .expect("events frame error");
    let Message::Text(text) = received else {
        panic!("expected text broadcast, got {received:?}");
    };
    assert_eq!(text.as_str(), "second");
    publisher.close(None).await.unwrap();
    events.close(None).await.unwrap();
}

#[tokio::test]
async fn password_login_rate_limit_logout_and_audit_redaction() {
    let (_dir, root) = test_root();
    let state = test_state(&root, dashboard(None), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();

    // Successful token login, identity probe and logout all audit cleanly.
    let response = client
        .post(format!("{base}/auth/password-login"))
        .json(&json!({"provider": "session-token", "password": TOKEN, "next": "/sessions"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let cookie = find_cookie(&set_cookies(&response), "hermes_session_at").expect("cookie");
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["next"], "/sessions");
    let me = client
        .get(format!("{base}/api/auth/me"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), StatusCode::OK);
    let logout = client
        .post(format!("{base}/auth/logout"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::FOUND);

    // Brute-force throttle: the sliding window rejects after 10 attempts.
    let mut saw_rate_limit = false;
    for _ in 0..11 {
        let response = client
            .post(format!("{base}/auth/password-login"))
            .json(&json!({"provider": "session-token", "password": "wrong-secret-token"}))
            .send()
            .await
            .unwrap();
        if response.status() == StatusCode::TOO_MANY_REQUESTS {
            saw_rate_limit = true;
            break;
        }
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }
    assert!(saw_rate_limit, "expected 429 after repeated bad logins");
    let blocked = client
        .post(format!("{base}/auth/password-login"))
        .json(&json!({"provider": "session-token", "password": TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);

    // Unauthenticated access writes a rejected-session audit row, never the token.
    let _ = client
        .get(format!("{base}/api/auth/me"))
        .send()
        .await
        .unwrap();
    let audit_path = root.join("logs").join("dashboard-auth.log");
    let raw = std::fs::read_to_string(&audit_path).expect("audit log exists");
    let events: Vec<Value> = raw
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).expect("audit line json"))
        .collect();
    assert!(events.iter().any(|row| row["event"] == "login_success"));
    assert!(events.iter().any(|row| row["event"] == "logout"));
    assert!(
        events
            .iter()
            .any(|row| row["event"] == "login_failure" && row["reason"] == "rate_limited")
    );
    assert!(events.iter().any(|row| row["event"] == "session_rejected"));
    assert!(!raw.contains(TOKEN));
    assert!(!raw.contains("wrong-secret-token"));
}

#[tokio::test]
async fn oidc_expired_session_transparent_refresh_rotates_tokens_and_audits() {
    let (_dir, root) = test_root();
    let (issuer, idp) = spawn_idp().await;
    let dashboard = dashboard(Some(oidc_config(&issuer)));
    let state = test_state(&root, dashboard.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();

    let (authorize_url, pkce_cookie, _params) = begin_login(&client, &base, "/").await;
    let callback_url = visit_authorize(&client, &authorize_url).await;
    let callback = client
        .get(&callback_url)
        .header(header::COOKIE, &pkce_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(callback.status(), StatusCode::FOUND);
    let cookie = find_cookie(&set_cookies(&callback), "hermes_session_at").expect("cookie");
    let session_id = cookie
        .split_once('=')
        .map(|(_, value)| value.to_owned())
        .unwrap();
    dashboard.expire_session_for_test(&session_id);

    let me = client
        .get(format!("{base}/api/auth/me"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), StatusCode::OK);
    let renewed = set_cookies(&me);
    assert!(find_cookie(&renewed, "hermes_session_at").is_some());
    let me: Value = me.json().await.unwrap();
    assert_eq!(me["user_id"], "usr_abc");
    assert_eq!(me["provider"], "self-hosted");
    let token_requests = idp.inner.lock().unwrap().token_requests.clone();
    let refresh = token_requests
        .last()
        .expect("refresh token request recorded");
    assert_eq!(
        refresh.get("grant_type").map(String::as_str),
        Some("refresh_token")
    );
    assert_eq!(
        refresh.get("refresh_token").map(String::as_str),
        Some("rt_initial")
    );

    let audit_raw = std::fs::read_to_string(root.join("logs").join("dashboard-auth.log")).unwrap();
    assert!(audit_raw.contains("\"event\":\"refresh_success\""));
    assert!(!audit_raw.contains("rt_initial"));
    assert!(!audit_raw.contains("rt_rotated"));

    let logout = client
        .post(format!("{base}/auth/logout"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::FOUND);
    let inner = idp.inner.lock().unwrap();
    assert_eq!(
        inner
            .revocations
            .last()
            .unwrap()
            .get("token")
            .map(String::as_str),
        Some("rt_rotated")
    );
}

#[tokio::test]
async fn oidc_es256_and_ps256_jwks_tokens_login() {
    for alg in ["ES256", "PS256"] {
        let (_dir, root) = test_root();
        let (issuer, idp) = spawn_idp().await;
        idp.set_alg(alg);
        let dashboard = dashboard(Some(oidc_config(&issuer)));
        let state = test_state(&root, dashboard.clone(), Arc::new(ScriptedRunner));
        let (base, _server) = spawn_gateway(state).await;
        let client = no_redirect_client();
        let (authorize_url, pkce_cookie, _params) = begin_login(&client, &base, "/").await;
        let callback_url = visit_authorize(&client, &authorize_url).await;
        let callback = client
            .get(&callback_url)
            .header(header::COOKIE, &pkce_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(callback.status(), StatusCode::FOUND, "alg {alg}");
        let cookie =
            find_cookie(&set_cookies(&callback), "hermes_session_at").expect("session cookie");
        let me = client
            .get(format!("{base}/api/auth/me"))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(me.status(), StatusCode::OK, "alg {alg}");
        let me: Value = me.json().await.unwrap();
        assert_eq!(me["user_id"], "usr_abc");
        assert_eq!(me["provider"], "self-hosted");
    }
}

#[tokio::test]
async fn oidc_completed_callback_replay_is_cached_without_redeeming_again() {
    let (_dir, root) = test_root();
    let (issuer, idp) = spawn_idp().await;
    let dashboard = dashboard(Some(oidc_config(&issuer)));
    let state = test_state(&root, dashboard.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();
    let (authorize_url, pkce_cookie, params) = begin_login(&client, &base, "/sessions").await;
    let callback_url = visit_authorize(&client, &authorize_url).await;
    let first = client
        .get(&callback_url)
        .header(header::COOKIE, &pkce_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::FOUND);
    assert_eq!(first.headers().get(header::LOCATION).unwrap(), "/sessions");
    assert_eq!(idp.inner.lock().unwrap().token_requests.len(), 1);

    // A duplicate tab arrives without the deleted PKCE cookie: redirect to the cached landing,
    // never redeeming the single-use code again.
    let repeated = client
        .get(format!(
            "{base}/auth/callback?code=good_code&state={}",
            percent_encode(params["state"].as_str().unwrap())
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(repeated.status(), StatusCode::FOUND);
    assert_eq!(
        repeated.headers().get(header::LOCATION).unwrap(),
        "/sessions"
    );
    assert_eq!(idp.inner.lock().unwrap().token_requests.len(), 1);
    assert!(
        set_cookies(&repeated)
            .iter()
            .all(|cookie| !cookie.starts_with("hermes_session_at="))
    );

    // Cache entries expire after 120 seconds (deterministic fake-clock lookup).
    let now = std::time::Instant::now();
    dashboard.record_completed_callback_for_test(
        "state-key",
        super::CompletedSignIn {
            native: false,
            landing: "/after".to_owned(),
        },
        now,
    );
    assert_eq!(
        dashboard
            .completed_callback_for_test("state-key", now + Duration::from_secs(60))
            .unwrap()
            .landing,
        "/after"
    );
    assert!(
        dashboard
            .completed_callback_for_test("state-key", now + Duration::from_secs(121))
            .is_none()
    );
}

async fn begin_native_login(
    client: &reqwest::Client,
    base: &str,
    verifier: &str,
    redirect_uri: &str,
) -> (String, String, String) {
    let challenge = oidc::base64url_encode(&Sha256::digest(verifier.as_bytes()));
    let response = client
        .get(format!(
            "{base}/auth/native/authorize?provider=self-hosted&code_challenge={}&code_challenge_method=S256&redirect_uri={}&state=client-state",
            percent_encode(&challenge),
            percent_encode(redirect_uri)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    let authorize_url = response
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let pkce = find_cookie(&set_cookies(&response), "hermes_session_pkce").expect("pkce cookie");
    (authorize_url, pkce, challenge)
}

#[tokio::test]
async fn oidc_native_loopback_pkce_exchanges_tokens_and_refreshes() {
    let (_dir, root) = test_root();
    let (issuer, idp) = spawn_idp().await;
    let dashboard = dashboard(Some(oidc_config(&issuer)));
    let state = test_state(&root, dashboard.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();
    let redirect_uri = "http://127.0.0.1:43123/cb";
    let verifier = "native-verifier-1234567890";

    // Validation errors fail before allocating broker state.
    let bad_redirect = client
        .get(format!(
            "{base}/auth/native/authorize?code_challenge=x&code_challenge_method=S256&redirect_uri={}",
            percent_encode("http://localhost:43123/cb")
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_redirect.status(), StatusCode::BAD_REQUEST);
    let bad_method = client
        .get(format!(
            "{base}/auth/native/authorize?code_challenge=x&code_challenge_method=plain&redirect_uri={}",
            percent_encode(redirect_uri)
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_method.status(), StatusCode::BAD_REQUEST);

    let (authorize_url, pkce, _challenge) =
        begin_native_login(&client, &base, verifier, redirect_uri).await;
    let callback_url = visit_authorize(&client, &authorize_url).await;
    let callback = client
        .get(&callback_url)
        .header(header::COOKIE, &pkce)
        .send()
        .await
        .unwrap();
    assert_eq!(callback.status(), StatusCode::FOUND);
    let location = callback
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        location.starts_with("http://127.0.0.1:43123/cb?code="),
        "{location}"
    );
    assert!(
        set_cookies(&callback)
            .iter()
            .all(|cookie| !cookie.starts_with("hermes_session_at=")),
        "native flow never sets a cookie session"
    );
    let code = parse_query(location.split_once('?').unwrap().1)["code"].clone();
    assert_eq!(
        parse_query(location.split_once('?').unwrap().1)["state"],
        "client-state"
    );

    // A repeated native callback answers the done page without redeeming the code again.
    let repeated = client.get(&callback_url).send().await.unwrap();
    assert_eq!(repeated.status(), StatusCode::OK);
    assert!(repeated.text().await.unwrap().contains("Sign-in complete"));
    assert_eq!(idp.inner.lock().unwrap().token_requests.len(), 1);

    // The code is consumed even by a verifier mismatch.
    let wrong = client
        .post(format!("{base}/auth/native/token"))
        .json(&json!({"code": code, "code_verifier": "wrong-verifier"}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    let consumed = client
        .post(format!("{base}/auth/native/token"))
        .json(&json!({"code": code, "code_verifier": verifier}))
        .send()
        .await
        .unwrap();
    assert_eq!(consumed.status(), StatusCode::BAD_REQUEST);

    // Complete a fresh flow and redeem it for bearer tokens.
    let (authorize_url, pkce, _) = begin_native_login(&client, &base, verifier, redirect_uri).await;
    let callback_url = visit_authorize(&client, &authorize_url).await;
    let callback = client
        .get(&callback_url)
        .header(header::COOKIE, &pkce)
        .send()
        .await
        .unwrap();
    let location = callback
        .headers()
        .get(header::LOCATION)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let code = parse_query(location.split_once('?').unwrap().1)["code"].clone();
    let token = client
        .post(format!("{base}/auth/native/token"))
        .json(&json!({"code": code, "code_verifier": verifier}))
        .send()
        .await
        .unwrap();
    assert_eq!(token.status(), StatusCode::OK);
    let token: Value = token.json().await.unwrap();
    assert_eq!(token["token_type"], "Bearer");
    assert_eq!(token["provider"], "self-hosted");
    assert_eq!(token["user_id"], "usr_abc");
    assert_eq!(token["refresh_token"], "rt_initial");
    let access_token = token["access_token"].as_str().unwrap().to_owned();
    let me = client
        .get(format!("{base}/api/auth/me"))
        .header(header::AUTHORIZATION, format!("Bearer {access_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), StatusCode::OK);
    let me: Value = me.json().await.unwrap();
    assert_eq!(me["user_id"], "usr_abc");
    assert_eq!(me["provider"], "self-hosted");

    let refreshed = client
        .post(format!("{base}/auth/native/refresh"))
        .json(&json!({"refresh_token": "rt_initial"}))
        .send()
        .await
        .unwrap();
    assert_eq!(refreshed.status(), StatusCode::OK);
    let refreshed: Value = refreshed.json().await.unwrap();
    assert_eq!(refreshed["refresh_token"], "rt_rotated");
    assert_eq!(refreshed["access_token"], access_token);

    // The rotated-out refresh token no longer identifies a session.
    let stale = client
        .post(format!("{base}/auth/native/refresh"))
        .json(&json!({"refresh_token": "rt_initial"}))
        .send()
        .await
        .unwrap();
    assert_eq!(stale.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        stale.json::<Value>().await.unwrap()["error"],
        "session_expired"
    );

    // Bearer logout revokes the native session as well.
    let logout = client
        .post(format!("{base}/auth/logout"))
        .header(header::AUTHORIZATION, format!("Bearer {access_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::FOUND);
    let me_after = client
        .get(format!("{base}/api/auth/me"))
        .header(header::AUTHORIZATION, format!("Bearer {access_token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(me_after.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn login_chooser_lists_providers_and_redirects_missing_provider() {
    let (_dir, root) = test_root();
    let (issuer, _idp) = spawn_idp().await;
    let dashboard = dashboard(Some(oidc_config(&issuer)));
    let state = test_state(&root, dashboard.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();
    let response = client
        .get(format!("{base}/auth/login?next=%2Fsessions%3Fx%3D1"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FOUND);
    assert_eq!(
        response.headers().get(header::LOCATION).unwrap(),
        "/login?next=%2Fsessions%3Fx%3D1"
    );
    let providers: Value = client
        .get(format!("{base}/api/auth/providers"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let names: Vec<&str> = providers["providers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|row| row["name"].as_str())
        .collect();
    assert!(names.contains(&"session-token"));
    assert!(names.contains(&"self-hosted"));
    let login = client.get(format!("{base}/login")).send().await.unwrap();
    let html = login.text().await.unwrap();
    assert!(html.contains("oidc-login"));
}

// ---------------------------------------------------------------------------
// PTY keep-alive / replay / marker / sidecar relay, console curated engine,
// workspace picker and WebSocket ticket/profile/logout scoping.
// ---------------------------------------------------------------------------

use super::pty::test_support::FakeTerminalRunner;

fn dashboard_with_fake_runner(runner: Arc<FakeTerminalRunner>) -> Arc<DashboardState> {
    let runner: Arc<dyn super::pty::TerminalRunner> = runner;
    Arc::new(DashboardState::with_token_and_runner(
        TOKEN.to_owned(),
        false,
        None,
        runner,
    ))
}

async fn ws_next_message<S>(ws: &mut WebSocketStream<S>) -> Message
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for ws message")
        .expect("ws closed")
        .expect("ws message error")
}

async fn ws_read_until<S>(ws: &mut WebSocketStream<S>, needle: &str) -> String
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let mut collected = String::new();
    loop {
        match ws_next_message(ws).await {
            Message::Binary(bytes) => collected.push_str(&String::from_utf8_lossy(&bytes)),
            Message::Text(text) => collected.push_str(text.as_str()),
            Message::Close(frame) => panic!("ws closed early ({frame:?}) after {collected:?}"),
            _ => {}
        }
        if collected.contains(needle) {
            return collected;
        }
    }
}

async fn ws_read_close_code<S>(ws: &mut WebSocketStream<S>) -> u16
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    loop {
        match ws_next_message(ws).await {
            Message::Close(Some(frame)) => return u16::from(frame.code),
            Message::Close(None) => panic!("closed without a close code"),
            _ => {}
        }
    }
}

fn env_value(spec: &hermes_exec::CommandSpec, name: &str) -> Option<String> {
    spec.env
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.clone())
}

#[tokio::test]
async fn chat_workspaces_http_lists_projects_and_scopes_profile() {
    let (_dir, root) = test_root();
    let project_dir = root.parent().unwrap().join("demo-project");
    std::fs::create_dir_all(&project_dir).unwrap();
    let tool = hermes_tools::desktop_project::DesktopProjectTool::new(&root);
    let created = tool.invoke(&json!({
        "action": "create",
        "name": "Demo",
        "path": project_dir.to_string_lossy(),
    }));
    assert!(created.contains("\"success\":true"), "{created}");
    let dashboard_state = dashboard(None);
    let state = test_state(&root, dashboard_state, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();
    let response = client
        .get(format!("{base}/api/chat/workspaces"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["projects"][0]["name"], "Demo");
    assert_eq!(
        body["projects"][0]["folders"][0]["path"],
        json!(project_dir.to_string_lossy())
    );
    assert!(Path::new(body["default_cwd"].as_str().unwrap()).is_dir());
    assert!(body["repos"].is_array());
    assert!(body["scan_enabled"].is_boolean());

    let current = client
        .get(format!("{base}/api/chat/workspaces?profile=current"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(current.status(), StatusCode::OK);

    let missing = client
        .get(format!("{base}/api/chat/workspaces?profile=other"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn pty_keepalive_replays_marker_resume_takeover_and_publishes_emits() {
    let (_dir, root) = test_root();
    let runner = FakeTerminalRunner::new();
    runner.set_scripted(vec![b"BOOT\n".to_vec()], true, true);
    let dashboard_state = dashboard_with_fake_runner(runner.clone());
    let state = test_state(&root, dashboard_state.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;

    // Subscribe to the channel the PTY child's sidecar URL publishes to.
    let (mut events, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/events?channel=chan&token={TOKEN}"),
    ))
    .await
    .unwrap();

    let ticket = dashboard_state.mint_ticket(&Principal::token(false));
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/pty?ticket={ticket}&attach=TOK&channel=chan&cols=40&rows=10"),
    ))
    .await
    .unwrap();
    let first = ws_read_until(&mut ws, "BOOT").await;
    assert!(first.contains("BOOT"), "{first:?}");

    let spec = {
        let specs = runner.specs.lock().unwrap();
        specs.last().cloned().expect("fake runner spawned")
    };
    let marker_path =
        env_value(&spec, "HERMES_TUI_ACTIVE_SESSION_FILE").expect("active-session marker env");
    let sidecar_url = env_value(&spec, "HERMES_TUI_SIDECAR_URL").expect("sidecar env");
    let gateway_url = env_value(&spec, "HERMES_TUI_GATEWAY_URL").expect("gateway env");
    assert!(
        sidecar_url.contains("/api/pub?channel=chan&token="),
        "{sidecar_url}"
    );
    assert!(gateway_url.contains("/api/ws?token="), "{gateway_url}");
    assert_eq!(
        env_value(&spec, "HERMES_PTY_HOST").as_deref(),
        Some("dashboard")
    );
    assert_eq!(
        env_value(&spec, "HERMES_HOME").as_deref(),
        Some(root.to_string_lossy().as_ref())
    );
    let control = runner.controls().into_iter().last().unwrap();
    assert_eq!(control.resized(), vec![(10, 40)]);

    // The PTY child mirrors its emits through HERMES_TUI_SIDECAR_URL -> /api/pub -> /api/events.
    let (mut publisher, _) = tokio_tungstenite::connect_async(&sidecar_url)
        .await
        .unwrap_or_else(|error| panic!("sidecar url {sidecar_url:?}: {error}"));
    publisher
        .send(Message::Text(
            "{\"jsonrpc\":\"2.0\",\"method\":\"event\",\"params\":{\"type\":\"tool.start\"}}"
                .into(),
        ))
        .await
        .unwrap();
    let received = tokio::time::timeout(Duration::from_secs(5), events.next())
        .await
        .expect("timed out waiting for event fanout")
        .expect("events socket closed")
        .expect("events frame error");
    let Message::Text(text) = received else {
        panic!("expected text event, got {received:?}");
    };
    assert!(text.as_str().contains("tool.start"), "{text}");

    // Simulate the TUI writing the active-session breadcrumb, detach, then reattach.
    std::fs::write(&marker_path, r#"{"session_id":"sess-old"}"#).unwrap();
    ws.close(None).await.unwrap();
    let ticket = dashboard_state.mint_ticket(&Principal::token(false));
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/pty?ticket={ticket}&attach=TOK&channel=chan"),
    ))
    .await
    .unwrap();
    let resume = ws_next_message(&mut ws).await;
    let Message::Text(resume_text) = resume else {
        panic!("expected resume control frame, got {resume:?}");
    };
    let resume_json: Value = serde_json::from_str(resume_text.as_str()).unwrap();
    assert_eq!(resume_json["type"], "resume");
    assert_eq!(resume_json["id"], "sess-old");
    let replayed = ws_read_until(&mut ws, "BOOT").await;
    assert!(replayed.contains("BOOT"), "{replayed:?}");
    // A reattached (not newly created) PTY receives the full TUI redraw control byte.
    assert!(control.written().contains(&0x0c));
    ws.send(Message::Text("PING\r".into())).await.unwrap();
    let echoed = ws_read_until(&mut ws, "PING").await;
    assert!(echoed.contains("PING"), "{echoed:?}");

    // A replacement viewer supersedes the attached socket with 4409.
    let ticket = dashboard_state.mint_ticket(&Principal::token(false));
    let (mut ws3, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/pty?ticket={ticket}&attach=TOK&channel=chan"),
    ))
    .await
    .unwrap();
    let code = ws_read_close_code(&mut ws).await;
    assert_eq!(code, 4409);
    let _ = ws_read_until(&mut ws3, "BOOT").await;
    ws3.close(None).await.unwrap();

    dashboard_state.pty_registry().shutdown_sync();
    assert!(!Path::new(&marker_path).exists());
    assert!(dashboard_state.pty_markers().lock().unwrap().is_empty());
    publisher.close(None).await.unwrap();
    events.close(None).await.unwrap();
}

#[tokio::test]
async fn pty_fresh_and_profile_scoped_env_paths_are_bounded() {
    let (_dir, root) = test_root();
    let other = root.parent().unwrap().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("config.yaml"), "model:\n  default: sibling\n").unwrap();
    let runner = FakeTerminalRunner::new();
    runner.set_scripted(vec![b"READY\n".to_vec()], false, true);
    let dashboard_state = dashboard_with_fake_runner(runner.clone());
    let state = test_state(&root, dashboard_state.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;

    let markers = dashboard_state.pty_markers();
    let ticket = dashboard_state.mint_ticket(&Principal::token(false));
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/pty?ticket={ticket}&attach=O1&channel=outer&profile=other"),
    ))
    .await
    .unwrap();
    let _ = ws_read_until(&mut ws, "READY").await;
    let spec = runner.specs.lock().unwrap().last().cloned().unwrap();
    let expected_home = std::fs::canonicalize(&other).unwrap();
    assert_eq!(
        env_value(&spec, "HERMES_HOME").as_deref(),
        Some(expected_home.to_string_lossy().as_ref())
    );
    let marker = markers.lock().unwrap().get("outer").cloned().unwrap();
    std::fs::write(&marker, r#"{"session_id":"stale"}"#).unwrap();
    ws.close(None).await.unwrap();

    // `fresh=1` clears the stale breadcrumb on the same channel mapping and starts a new PTY.
    let ticket = dashboard_state.mint_ticket(&Principal::token(false));
    let (mut fresh, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/pty?ticket={ticket}&attach=O2&channel=outer&fresh=1&profile=other"),
    ))
    .await
    .unwrap();
    let _ = ws_read_until(&mut fresh, "READY").await;
    assert!(!marker.exists());
    assert_eq!(
        markers.lock().unwrap().get("outer").cloned().as_deref(),
        Some(marker.as_path())
    );
    fresh.close(None).await.unwrap();
    dashboard_state.pty_registry().shutdown_sync();
    assert!(!marker.exists());
    assert!(markers.lock().unwrap().is_empty());

    // Missing profile fails pre-upgrade; bad cwd fails closed like upstream.
    let ticket = dashboard_state.mint_ticket(&Principal::token(false));
    assert!(
        tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!("/api/pty?ticket={ticket}&profile=missing-profile")
        ))
        .await
        .is_err()
    );
    let ticket = dashboard_state.mint_ticket(&Principal::token(false));
    assert!(
        tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!(
                "/api/pty?ticket={ticket}&cwd={}",
                percent_encode("/definitely/not/a/workspace/dir")
            )
        ))
        .await
        .is_err()
    );
}

#[tokio::test]
async fn console_curated_commands_confirmations_clear_exit_and_profile_scope() {
    let (_dir, root) = test_root();
    let other = root.parent().unwrap().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(other.join("config.yaml"), "model:\n  default: old\n").unwrap();
    let dashboard_state = dashboard(None);
    let state = test_state(&root, dashboard_state.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;

    let ticket = dashboard_state.mint_ticket(&Principal::token(false));
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/console?ticket={ticket}&profile=other"),
    ))
    .await
    .unwrap();
    let ready = ws_recv_json(&mut ws).await;
    assert_eq!(ready["type"], "ready");
    assert_eq!(ready["profile"], "other");
    assert_eq!(ready["prompt"], "hermes> ");

    ws_send_json(&mut ws, &json!({"type": "input", "line": "help"})).await;
    let mut help = String::new();
    loop {
        let frame = ws_recv_json(&mut ws).await;
        match frame["type"].as_str().unwrap_or("") {
            "output" => help.push_str(frame["data"].as_str().unwrap_or("")),
            "complete" => {
                assert_eq!(frame["status"], "ok");
                assert_eq!(frame["prompt"], "hermes> ");
                break;
            }
            other => panic!("unexpected frame {other} {frame}"),
        }
    }
    assert!(help.contains("Hermes Console"), "{help}");
    assert!(help.contains("config set"), "{help}");

    ws_send_json(
        &mut ws,
        &json!({"type": "input", "line": "config set model.default new-model"}),
    )
    .await;
    let confirm_frame = ws_recv_json(&mut ws).await;
    assert_eq!(confirm_frame["type"], "confirm_required");
    assert_eq!(
        confirm_frame["command"],
        "config set model.default new-model"
    );
    assert_eq!(confirm_frame["message"], "Update Hermes configuration?");
    assert_eq!(confirm_frame["prompt"], "hermes> ");
    let complete = ws_recv_json(&mut ws).await;
    assert_eq!(complete["type"], "complete");
    assert_eq!(complete["status"], "confirm_required");
    assert!(
        std::fs::read_to_string(other.join("config.yaml"))
            .unwrap()
            .contains("old")
    );

    // A different command cannot confirm the pending one; another input is refused until resolved.
    ws_send_json(
        &mut ws,
        &json!({"type": "confirm", "command": "config set model.default wrong"}),
    )
    .await;
    let mismatch = ws_recv_json(&mut ws).await;
    assert_eq!(mismatch["type"], "error");
    assert!(
        mismatch["message"]
            .as_str()
            .unwrap()
            .contains("Confirmation does not match")
    );
    ws_send_json(&mut ws, &json!({"type": "input", "line": "help"})).await;
    let pending_error = ws_recv_json(&mut ws).await;
    assert_eq!(pending_error["type"], "error");
    assert!(
        pending_error["message"]
            .as_str()
            .unwrap()
            .contains("Confirm or cancel the pending command")
    );
    ws_send_json(
        &mut ws,
        &json!({"type": "confirm", "command": "config set model.default new-model"}),
    )
    .await;
    loop {
        let frame = ws_recv_json(&mut ws).await;
        if frame["type"] == "complete" && frame["status"] == "ok" {
            break;
        }
    }
    assert!(
        std::fs::read_to_string(other.join("config.yaml"))
            .unwrap()
            .contains("new-model")
    );

    ws_send_json(&mut ws, &json!({"type": "input", "line": "clear"})).await;
    let clear = ws_recv_json(&mut ws).await;
    assert_eq!(clear["type"], "clear");
    let clear_done = ws_recv_json(&mut ws).await;
    assert_eq!(clear_done["type"], "complete");
    assert_eq!(clear_done["status"], "clear");

    ws_send_json(&mut ws, &json!({"type": "input", "line": "exit"})).await;
    let exit_done = ws_recv_json(&mut ws).await;
    assert_eq!(exit_done["type"], "complete");
    assert_eq!(exit_done["status"], "exit");
    assert_eq!(exit_done["prompt"], "");
    let closed = tokio::time::timeout(Duration::from_secs(5), ws.next())
        .await
        .expect("timed out waiting for console close");
    assert!(matches!(closed, None | Some(Ok(Message::Close(_)))));
}

#[tokio::test]
async fn ws_ticket_scoping_subprotocol_logout_revocation_and_internal_credential() {
    let (_dir, root) = test_root();
    let dashboard_state = dashboard(None);
    let state = test_state(&root, dashboard_state.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();

    // Cookie login so the socket is bound to a session for logout revocation.
    let login = client
        .post(format!("{base}/auth/password-login"))
        .json(&json!({"provider": "session-token", "password": TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = find_cookie(&set_cookies(&login), "hermes_session_at").expect("session cookie");
    async fn mint_cookie_ticket(
        client: &reqwest::Client,
        base: &str,
        cookie: &str,
        query: &str,
    ) -> String {
        let response = client
            .post(format!("{base}/api/auth/ws-ticket{query}"))
            .header(header::COOKIE, cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body: Value = response.json().await.unwrap();
        body["ticket"].as_str().unwrap().to_owned()
    }

    // Socket-scoped ticket opens only its socket (failed attempt still spends the ticket).
    let console_ticket =
        mint_cookie_ticket(&client, &base, &cookie, "?socket=console&profile=tester").await;
    assert!(
        tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!("/api/ws?ticket={console_ticket}")
        ))
        .await
        .is_err()
    );
    let console_ticket =
        mint_cookie_ticket(&client, &base, &cookie, "?socket=console&profile=tester").await;
    let (mut console, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/console?ticket={console_ticket}"),
    ))
    .await
    .unwrap();
    let ready = ws_recv_json(&mut console).await;
    assert_eq!(ready["type"], "ready");
    console.close(None).await.unwrap();

    // A profile-bound ticket rejects another profile query.
    let scoped =
        mint_cookie_ticket(&client, &base, &cookie, "?socket=console&profile=tester").await;
    assert!(
        tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!("/api/console?ticket={scoped}&profile=other")
        ))
        .await
        .is_err()
    );

    // Ticket via Sec-WebSocket-Protocol subprotocol selects only the public protocol.
    let bearer = client
        .post(format!("{base}/api/auth/ws-ticket"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(bearer.status(), StatusCode::OK);
    let bearer: Value = bearer.json().await.unwrap();
    let subprotocol_ticket = bearer["ticket"].as_str().unwrap().to_owned();
    {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = ws_url(&base, "/api/ws").into_client_request().unwrap();
        let protocols = format!("hermes-gateway, hermes-gateway-ticket.{subprotocol_ticket}");
        request
            .headers_mut()
            .insert(header::SEC_WEBSOCKET_PROTOCOL, protocols.parse().unwrap());
        let (mut ws, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let ready = ws_recv_json(&mut ws).await;
        assert_eq!(ready["params"]["type"], "gateway.ready");
        ws.close(None).await.unwrap();
    }

    // Open a cookie-authenticated socket and a pre-logout ticket, then log out.
    let prelogout_ticket = mint_cookie_ticket(&client, &base, &cookie, "?socket=console").await;
    {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = ws_url(&base, "/api/events?channel=logout-chan")
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert(header::COOKIE, cookie.parse().unwrap());
        let (mut events, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let logout = client
            .post(format!("{base}/auth/logout"))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(logout.status(), StatusCode::FOUND);
        let code = ws_read_close_code(&mut events).await;
        assert_eq!(code, 4401);
    }
    assert!(
        tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!("/api/console?ticket={prelogout_ticket}")
        ))
        .await
        .is_err()
    );

    // Process-lifetime internal credential opens /api/ws and /api/pub (server-spawned
    // sidecars) but not /api/events.
    let internal = dashboard_state.internal_credential_for_test();
    {
        let (mut ws, _) = tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!("/api/ws?internal={internal}"),
        ))
        .await
        .unwrap();
        let ready = ws_recv_json(&mut ws).await;
        assert_eq!(ready["params"]["type"], "gateway.ready");
        ws.close(None).await.unwrap();
    }
    let (mut publisher, _) = tokio_tungstenite::connect_async(ws_url(
        &base,
        &format!("/api/pub?channel=internal-chan&internal={internal}"),
    ))
    .await
    .unwrap();
    publisher.close(None).await.unwrap();
    assert!(
        tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!("/api/events?channel=internal-chan&internal={internal}")
        ))
        .await
        .is_err()
    );
    // Unrelated profile queries fail before upgrade on the shared RPC listener.
    assert!(
        tokio_tungstenite::connect_async(ws_url(
            &base,
            &format!("/api/ws?token={TOKEN}&profile=other")
        ))
        .await
        .is_err()
    );
}

#[tokio::test]
async fn webhook_subscription_api_redacts_secrets_enforces_pins_and_toggles() {
    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "platforms:\n  webhook:\n    enabled: false\n    extra:\n      host: 127.0.0.1\n      port: 8644\n",
    )
    .unwrap();
    let dashboard = dashboard(None);
    let state = test_state(&root, dashboard, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();
    let auth = format!("Bearer {TOKEN}");

    let response = client
        .post(format!("{base}/api/webhooks"))
        .header(header::AUTHORIZATION, &auth)
        .json(&json!({"name": "todoist", "deliver": "log"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let response = client
        .post(format!("{base}/api/webhooks/enable"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["enabled"], true);
    let raw = std::fs::read_to_string(root.join("config.yaml")).unwrap();
    let parsed = hermes_config::document::parse_document(&raw).unwrap();
    assert_eq!(
        hermes_config::document::get_path(&parsed, "platforms.webhook.enabled").unwrap(),
        Some(&Value::Bool(true))
    );

    let response = client
        .post(format!("{base}/api/webhooks"))
        .header(header::AUTHORIZATION, &auth)
        .json(&json!({
            "name": "todoist",
            "deliver": "log",
            "script": "todoist_filter.py",
            "events": ["item:added"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let created: Value = response.json().await.unwrap();
    assert_eq!(created["script"], "todoist_filter.py");
    assert_eq!(created["signature"], "generic");
    assert_eq!(created["secret_set"], true);
    let secret = created["secret"].as_str().unwrap().to_owned();
    assert!(!secret.is_empty());

    let response = client
        .get(format!("{base}/api/webhooks"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let listed: Value = response.json().await.unwrap();
    assert_eq!(listed["enabled"], true);
    let items = listed["subscriptions"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"], "todoist");
    assert!(items[0].get("secret").is_none());
    let text = listed.to_string();
    assert!(!text.contains(&secret), "{text}");

    let response = client
        .put(format!("{base}/api/webhooks/todoist/enabled"))
        .header(header::AUTHORIZATION, &auth)
        .json(&json!({"enabled": false}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = client
        .post(format!("{base}/api/webhooks"))
        .header(header::AUTHORIZATION, &auth)
        .json(&json!({"name": "todoist", "deliver": "log"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stored = crate::webhook::subscriptions::load_subscriptions(&root);
    assert_eq!(stored.get("todoist").unwrap()["enabled"], false);
    assert_eq!(stored.get("todoist").unwrap()["signature"], "generic");

    let response = client
        .post(format!("{base}/api/webhooks"))
        .header(header::AUTHORIZATION, &auth)
        .json(&json!({"name": "gh", "signature": "github"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = client
        .post(format!("{base}/api/webhooks"))
        .header(header::AUTHORIZATION, &auth)
        .json(&json!({"name": "gh", "prompt": "updated"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let stored = crate::webhook::subscriptions::load_subscriptions(&root);
    assert_eq!(stored.get("gh").unwrap()["signature"], "github");

    let response = client
        .post(format!("{base}/api/webhooks"))
        .header(header::AUTHORIZATION, &auth)
        .json(&json!({"name": "bad", "signature": "v1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        crate::webhook::subscriptions::load_subscriptions(&root)
            .get("bad")
            .is_none()
    );

    let response = client
        .delete(format!("{base}/api/webhooks/gh"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = client
        .delete(format!("{base}/api/webhooks/gh"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn ws_cookie_session_expiry_reaps_open_socket_with_4401() {
    let (_dir, root) = test_root();
    let dashboard_state = dashboard(None);
    let state = test_state(&root, dashboard_state.clone(), Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();
    let login = client
        .post(format!("{base}/auth/password-login"))
        .json(&json!({"provider": "session-token", "password": TOKEN}))
        .send()
        .await
        .unwrap();
    assert_eq!(login.status(), StatusCode::OK);
    let cookie = find_cookie(&set_cookies(&login), "hermes_session_at").expect("session cookie");
    let session_id = cookie
        .split_once('=')
        .map(|(_, value)| value.to_owned())
        .unwrap();

    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut request = ws_url(&base, "/api/events?channel=expiry-chan")
        .into_client_request()
        .unwrap();
    request
        .headers_mut()
        .insert(header::COOKIE, cookie.parse().unwrap());
    let (mut events, _) = tokio_tungstenite::connect_async(request).await.unwrap();
    assert_eq!(dashboard_state.reap_expired_connections_for_test(), 0);
    dashboard_state.expire_session_for_test(&session_id);
    assert_eq!(dashboard_state.reap_expired_connections_for_test(), 1);
    assert_eq!(ws_read_close_code(&mut events).await, 4401);
}

struct TestRelay {
    peers: Mutex<Vec<std::sync::Weak<DashboardState>>>,
    publishes: std::sync::atomic::AtomicUsize,
}

impl super::event_relay::EventRelay for TestRelay {
    fn publish(&self, channel: &str, payload: &str) {
        self.publishes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let peers = self.peers.lock().unwrap().clone();
        for peer in peers {
            if let Some(peer) = peer.upgrade() {
                let _ = peer.deliver_relayed_event(channel, payload.to_owned());
            }
        }
    }
}

#[tokio::test]
async fn pub_events_cross_gateway_relay_seam_forwards_once_without_loop() {
    let (_dir_a, root_a) = test_root();
    let (_dir_b, root_b) = test_root();
    let dashboard_a = dashboard(None);
    let dashboard_b = dashboard(None);
    let relay = Arc::new(TestRelay {
        peers: Mutex::new(vec![Arc::downgrade(&dashboard_b)]),
        publishes: std::sync::atomic::AtomicUsize::new(0),
    });
    dashboard_a.set_event_relay(relay.clone());
    dashboard_b.set_event_relay(relay.clone());
    let state_a = test_state(&root_a, dashboard_a.clone(), Arc::new(ScriptedRunner));
    let state_b = test_state(&root_b, dashboard_b.clone(), Arc::new(ScriptedRunner));
    let (base_a, _server_a) = spawn_gateway(state_a).await;
    let (base_b, _server_b) = spawn_gateway(state_b).await;

    let (mut events_b, _) = tokio_tungstenite::connect_async(ws_url(
        &base_b,
        &format!("/api/events?channel=relay-chan&token={TOKEN}"),
    ))
    .await
    .unwrap();
    let (mut publisher_a, _) = tokio_tungstenite::connect_async(ws_url(
        &base_a,
        &format!("/api/pub?channel=relay-chan&token={TOKEN}"),
    ))
    .await
    .unwrap();
    publisher_a
        .send(Message::Text("{\"type\":\"relay.probe\"}".into()))
        .await
        .unwrap();
    let received = tokio::time::timeout(Duration::from_secs(5), events_b.next())
        .await
        .expect("timed out waiting for relayed event")
        .expect("events socket closed")
        .expect("events frame error");
    let Message::Text(text) = received else {
        panic!("expected text event, got {received:?}");
    };
    assert!(text.as_str().contains("relay.probe"), "{text}");
    assert_eq!(
        relay.publishes.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "relayed delivery must not re-publish into the relay"
    );
    publisher_a.close(None).await.unwrap();
    events_b.close(None).await.unwrap();
}

#[tokio::test]
async fn webhook_enable_uses_injected_restart_launcher_seam() {
    use std::sync::atomic::{AtomicBool, Ordering};

    struct FakeRestart {
        called: Arc<Mutex<Vec<Option<String>>>>,
        fail: Arc<AtomicBool>,
    }
    impl super::webhooks::GatewayRestartLauncher for FakeRestart {
        fn restart(&self, profile: Option<&str>) -> super::webhooks::GatewayRestartOutcome {
            self.called.lock().unwrap().push(profile.map(str::to_owned));
            if self.fail.load(Ordering::Relaxed) {
                super::webhooks::GatewayRestartOutcome {
                    started: false,
                    pid: None,
                    action: "gateway-restart".to_owned(),
                    error: Some("restart blocked".to_owned()),
                    busy: true,
                }
            } else {
                super::webhooks::GatewayRestartOutcome {
                    started: true,
                    pid: Some(4242),
                    action: "gateway-restart".to_owned(),
                    error: None,
                    busy: false,
                }
            }
        }
    }

    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "platforms:\n  webhook:\n    enabled: false\n",
    )
    .unwrap();
    let called = Arc::new(Mutex::new(Vec::new()));
    let fail = Arc::new(AtomicBool::new(false));
    let dashboard1 = dashboard(None);
    dashboard1.set_gateway_restart_launcher(Arc::new(FakeRestart {
        called: Arc::clone(&called),
        fail: Arc::clone(&fail),
    }));
    let state = test_state(&root, dashboard1, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let client = no_redirect_client();
    let auth = format!("Bearer {TOKEN}");
    let response = client
        .post(format!("{base}/api/webhooks/enable?profile=tester"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["needs_restart"], false);
    assert_eq!(body["restart_started"], true);
    assert_eq!(body["restart_pid"], 4242);
    assert_eq!(
        called.lock().unwrap().as_slice(),
        &[Some("tester".to_owned())]
    );
    assert!(
        crate::webhook::subscriptions::is_enabled(&root),
        "config save stays authoritative"
    );

    // A launcher refusal reports needs_restart/error without failing the enable request.
    let (_dir2, root2) = test_root();
    std::fs::write(
        root2.join("config.yaml"),
        "platforms:\n  webhook:\n    enabled: false\n",
    )
    .unwrap();
    fail.store(true, Ordering::Relaxed);
    let dashboard2 = dashboard(None);
    dashboard2.set_gateway_restart_launcher(Arc::new(FakeRestart {
        called: Arc::clone(&called),
        fail,
    }));
    let state2 = test_state(&root2, dashboard2, Arc::new(ScriptedRunner));
    let (base2, _server2) = spawn_gateway(state2).await;
    let response = client
        .post(format!("{base2}/api/webhooks/enable"))
        .header(header::AUTHORIZATION, &auth)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["needs_restart"], true);
    assert_eq!(body["restart_started"], false);
    assert_eq!(body["restart_error"], "restart blocked");
    assert_eq!(body["restart_busy"], true);
}

#[tokio::test]
async fn webhook_enable_refuses_live_session_restart_before_spawning() {
    struct RecordingRestart {
        called: Arc<Mutex<usize>>,
    }
    impl super::webhooks::GatewayRestartLauncher for RecordingRestart {
        fn restart(&self, _profile: Option<&str>) -> super::webhooks::GatewayRestartOutcome {
            *self.called.lock().unwrap() += 1;
            super::webhooks::GatewayRestartOutcome {
                started: true,
                pid: Some(1),
                action: "gateway-restart".to_owned(),
                error: None,
                busy: false,
            }
        }
    }

    let (_dir, root) = test_root();
    std::fs::write(
        root.join("config.yaml"),
        "platforms:\n  webhook:\n    enabled: false\n",
    )
    .unwrap();
    std::fs::write(
        root.join(crate::continuity::RUNTIME_STATUS_FILE),
        json!({
            "owner_pid": std::process::id(),
            "gateway_state": "running",
            "active_turns": 1,
            "sessions": [{"session_key": "s-live", "active": true}]
        })
        .to_string(),
    )
    .unwrap();
    let called = Arc::new(Mutex::new(0usize));
    let dashboard = dashboard(None);
    dashboard.set_gateway_restart_launcher(Arc::new(RecordingRestart {
        called: Arc::clone(&called),
    }));
    let state = test_state(&root, dashboard, Arc::new(ScriptedRunner));
    let (base, _server) = spawn_gateway(state).await;
    let response = no_redirect_client()
        .post(format!("{base}/api/webhooks/enable"))
        .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["needs_restart"], true);
    assert_eq!(body["restart_started"], false);
    assert_eq!(body["restart_busy"], true);
    assert!(
        body["restart_error"]
            .as_str()
            .unwrap()
            .contains("1 live session"),
        "{body}"
    );
    assert_eq!(*called.lock().unwrap(), 0, "launcher must not spawn");
    assert!(crate::webhook::subscriptions::is_enabled(&root));
}

#[test]
fn login_rate_limiter_uses_injectable_clock_window_and_shared_unknown_bucket() {
    use std::time::Instant;

    let dashboard = DashboardState::with_token("rate-limit-token".to_owned(), true, None);
    let base = Instant::now();
    for attempt in 0..10 {
        assert!(
            !dashboard.login_rate_limited_at("198.51.100.7", base + Duration::from_millis(attempt)),
            "attempt {attempt} should be allowed"
        );
    }
    assert!(dashboard.login_rate_limited_at("198.51.100.7", base + Duration::from_secs(1)));
    // Another client is independent.
    assert!(!dashboard.login_rate_limited_at("198.51.100.8", base + Duration::from_secs(1)));
    // Sliding window expiry (strictly before cutoff are dropped).
    assert!(!dashboard.login_rate_limited_at("198.51.100.7", base + Duration::from_secs(62)));

    // Empty client IPs share one throttling bucket rather than bypassing the limiter.
    let later = base + Duration::from_secs(200);
    for attempt in 0..10 {
        assert!(!dashboard.login_rate_limited_at("", later + Duration::from_millis(attempt)));
    }
    assert!(dashboard.login_rate_limited_at("", later + Duration::from_secs(1)));
}
