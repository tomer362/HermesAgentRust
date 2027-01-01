//! Nous Portal tool-gateway entitlement probing, after `hermes_cli/nous_account.py` and
//! `tools/tool_backend_helpers.py`.
//!
//! Free Perplexity fast search only needs a usable Nous identity (`resolve_free_search_gateway`),
//! while billed managed Firecrawl routes through `resolve_managed_tool_gateway`, which requires
//! `managed_nous_tools_enabled()`: a logged-in portal account that is paid or has a live free
//! tool pool. A valid, unexpired access JWT is a local snapshot of those claims; opaque or
//! expired tokens are confirmed against `GET /api/oauth/account` with an 8s timeout and a 60s
//! cache. Any lookup failure fails closed (not entitled).

use std::collections::HashMap;
use std::path::Path;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use sha2::{Digest, Sha256};

pub(super) const DEFAULT_PORTAL_URL: &str = "https://portal.nousresearch.com";
const JWT_MIN_TTL_SECONDS: f64 = 60.0;
const PORTAL_TIMEOUT: Duration = Duration::from_secs(8);
const CACHE_TTL: Duration = Duration::from_secs(60);

type PortalCache = HashMap<(String, String), (Instant, bool)>;
static PORTAL_CACHE: LazyLock<Mutex<PortalCache>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn now_epoch() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}

/// Decode a JWT payload claim object (`_decode_jwt_claims`).
pub(super) fn decode_jwt_claims(token: &str) -> Option<Value> {
    let payload = token.trim().split('.').nth(1)?;
    use base64::Engine as _;
    let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let decoded = engine.decode(payload.trim_end_matches('=')).ok()?;
    let value: Value = serde_json::from_slice(&decoded).ok()?;
    value.is_object().then_some(value)
}

fn tool_access_enabled(value: Option<&Value>) -> bool {
    value
        .and_then(Value::as_object)
        .and_then(|object| object.get("enabled"))
        .and_then(Value::as_bool)
        == Some(true)
}

fn paid_bool(value: Option<&Value>) -> Option<bool> {
    value.and_then(Value::as_bool)
}

fn claims_entitled(claims: &Value) -> bool {
    paid_bool(claims.get("paid_access")) == Some(true)
        || tool_access_enabled(claims.get("tool_access"))
}

/// `_info_from_valid_jwt(...).tool_gateway_entitled`: `None` when the token is not a usable
/// unexpired JWT snapshot (opaque token, missing `exp`, or within the 60s TTL floor).
pub(super) fn claims_entitlement(token: &str, now: f64) -> Option<bool> {
    let claims = decode_jwt_claims(token)?;
    let exp = claims.get("exp").and_then(Value::as_f64)?;
    if exp <= now + JWT_MIN_TTL_SECONDS {
        return None;
    }
    Some(claims_entitled(&claims))
}

/// `_info_from_account_payload(...).tool_gateway_entitled`. Missing/malformed payloads, an
/// `error` string, or non-boolean claims all fail closed (`false`).
pub(super) fn account_payload_entitlement(payload: &Value) -> bool {
    let Some(object) = payload.as_object() else {
        return false;
    };
    if object.get("error").is_some_and(Value::is_string) {
        return false;
    }
    let paid = match object.get("paid_service_access") {
        Some(Value::Bool(flag)) => Some(*flag),
        Some(Value::Object(access)) => {
            paid_bool(access.get("allowed")).or_else(|| paid_bool(access.get("paid_access")))
        }
        _ => None,
    };
    paid == Some(true) || tool_access_enabled(object.get("tool_access"))
}

/// Portal override from env, then the auth-store state value, else the default portal.
pub(super) fn portal_base_url(
    env: &dyn Fn(&str) -> Option<String>,
    state: Option<&Value>,
) -> String {
    let candidate = env("HERMES_PORTAL_BASE_URL")
        .or_else(|| env("NOUS_PORTAL_BASE_URL"))
        .or_else(|| {
            state
                .and_then(|state| state.get("portal_base_url"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .map(|value| value.trim().trim_end_matches('/').to_owned())
        .filter(|value| {
            reqwest::Url::parse(value).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
            })
        });
    candidate.unwrap_or_else(|| DEFAULT_PORTAL_URL.to_owned())
}

/// Probe `GET <base>/api/oauth/account` with an injectable HTTP client. `None` on transport,
/// status, or parse failure (the caller fails closed).
pub(super) async fn probe_portal_entitlement(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
) -> Option<bool> {
    let base = base_url.trim().trim_end_matches('/');
    if base.is_empty() || token.trim().is_empty() {
        return None;
    }
    let response = client
        .get(format!("{base}/api/oauth/account"))
        .header("Accept", "application/json")
        .bearer_auth(token.trim())
        .timeout(PORTAL_TIMEOUT)
        .send()
        .await
        .ok()?;
    if !response.status().is_success() {
        return None;
    }
    let payload: Value = response.json().await.ok()?;
    payload
        .is_object()
        .then(|| account_payload_entitlement(&payload))
}

fn cache_key(base_url: &str, token: &str) -> (String, String) {
    let digest = Sha256::digest(token.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    (base_url.trim().trim_end_matches('/').to_owned(), hex)
}

fn cached(base_url: &str, token: &str, now: Instant) -> Option<bool> {
    let mut cache = PORTAL_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    cache.retain(|_, (at, _)| now.duration_since(*at) < CACHE_TTL);
    cache
        .get(&cache_key(base_url, token))
        .map(|(_, entitled)| *entitled)
}

fn store_cache(base_url: &str, token: &str, entitled: bool, now: Instant) {
    PORTAL_CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(cache_key(base_url, token), (now, entitled));
}

/// Resolve billed-gateway entitlement for `token` against `portal_base`, using the local JWT
/// snapshot first and a cached portal probe second. Network/probe failures fail closed.
pub(super) async fn portal_entitlement_resolved(
    client: &reqwest::Client,
    portal_base: &str,
    token: &str,
) -> bool {
    if let Some(entitled) = claims_entitlement(token, now_epoch()) {
        return entitled;
    }
    let now = Instant::now();
    if let Some(entitled) = cached(portal_base, token, now) {
        return entitled;
    }
    match probe_portal_entitlement(client, portal_base, token).await {
        Some(entitled) => {
            store_cache(portal_base, token, entitled, now);
            entitled
        }
        None => false,
    }
}

/// Resolve entitlement for a profile's logged-in Nous account token.
pub(super) async fn resolve_profile_entitlement(
    profile: Option<&Path>,
    explicit: Option<bool>,
) -> bool {
    if let Some(flag) = explicit {
        return flag;
    }
    let Some(profile) = profile else {
        return false;
    };
    let state = super::managed::nous_state(Some(profile));
    let Some(token) = state.account_token.as_deref() else {
        return false;
    };
    if let Some(entitled) = claims_entitlement(token, now_epoch()) {
        return entitled;
    }
    let Ok(client) = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PORTAL_TIMEOUT)
        .build()
    else {
        return false;
    };
    let base = portal_base_url(
        &|name| hermes_config::credentials::secret(name),
        state.portal_state.as_ref(),
    );
    portal_entitlement_resolved(&client, &base, token).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn jwt(claims: Value) -> String {
        use base64::Engine as _;
        let engine = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let header = engine.encode(r#"{"alg":"none"}"#);
        let payload = engine.encode(claims.to_string());
        format!("{header}.{payload}.sig")
    }

    #[test]
    fn jwt_snapshot_reads_paid_and_tool_access_with_ttl_floor() {
        assert_eq!(
            claims_entitlement(&jwt(json!({"exp": 2_000.0, "paid_access": true})), 1_000.0),
            Some(true)
        );
        assert_eq!(
            claims_entitlement(
                &jwt(
                    json!({"exp": 2_000.0, "paid_access": false, "tool_access": {"enabled": true}})
                ),
                1_000.0
            ),
            Some(true)
        );
        assert_eq!(
            claims_entitlement(
                &jwt(
                    json!({"exp": 2_000.0, "account_tier": "anonymous", "paid_access": false,
                            "tool_access": {"enabled": false}})
                ),
                1_000.0
            ),
            Some(false)
        );
        // Expired or nearly-expired tokens are not local snapshots: the caller probes instead.
        assert_eq!(
            claims_entitlement(&jwt(json!({"exp": 1_030.0, "paid_access": true})), 1_000.0),
            None
        );
        assert_eq!(claims_entitlement("opaque-token", 1_000.0), None);
    }

    #[test]
    fn account_payload_entitlement_matches_portal_shapes_and_fails_closed() {
        assert!(account_payload_entitlement(
            &json!({"paid_service_access": {"allowed": true}})
        ));
        assert!(account_payload_entitlement(
            &json!({"paid_service_access": true})
        ));
        assert!(account_payload_entitlement(
            &json!({"paid_service_access": {"paid_access": false},
                    "tool_access": {"enabled": true, "coverage": {"firecrawl": true}}})
        ));
        assert!(!account_payload_entitlement(
            &json!({"paid_service_access": {"allowed": false},
                    "tool_access": {"enabled": "true"}})
        ));
        assert!(!account_payload_entitlement(
            &json!({"error": "account_missing"})
        ));
        assert!(!account_payload_entitlement(&json!([
            "not", "an", "object"
        ])));
    }

    #[test]
    fn portal_base_url_prefers_env_and_validates_http_urls() {
        let env = |name: &str| {
            (name == "HERMES_PORTAL_BASE_URL").then(|| " http://portal.local/ ".to_owned())
        };
        assert_eq!(
            portal_base_url(&env, Some(&json!({"portal_base_url": "https://ignored"}))),
            "http://portal.local"
        );
        let empty = |_: &str| None;
        assert_eq!(
            portal_base_url(
                &empty,
                Some(&json!({"portal_base_url": "https://portal.test/"}))
            ),
            "https://portal.test"
        );
        assert_eq!(
            portal_base_url(&empty, Some(&json!({"portal_base_url": "ftp://bad"}))),
            DEFAULT_PORTAL_URL
        );
    }

    #[tokio::test]
    async fn portal_probe_uses_injected_client_and_endpoint() {
        use axum::{Json, Router, routing::get};
        let app = Router::new().route(
            "/api/oauth/account",
            get(|headers: axum::http::HeaderMap| async move {
                let ok = headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    == Some("Bearer good-token");
                if ok {
                    Json(json!({"paid_service_access": {"allowed": true}})).into_response()
                } else {
                    (
                        axum::http::StatusCode::FORBIDDEN,
                        Json(json!({"error": "nope"})),
                    )
                        .into_response()
                }
            }),
        );
        use axum::response::IntoResponse;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = format!("http://{address}");
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        assert_eq!(
            probe_portal_entitlement(&client, &base, "good-token").await,
            Some(true)
        );
        let opaque = format!("opaque-{address}");
        assert_eq!(
            probe_portal_entitlement(&client, &base, &opaque).await,
            None
        );
        assert_eq!(
            probe_portal_entitlement(&client, &base, "opaque-wrong").await,
            None
        );
        // Unreachable portal fails closed without hanging the tool.
        assert_eq!(
            probe_portal_entitlement(&client, "http://127.0.0.1:1", "token").await,
            None
        );
        // Cached resolved probe returns the same decision.
        let token = format!("opaque-cache-{address}");
        assert!(!portal_entitlement_resolved(&client, &base, &token).await);
        assert!(!portal_entitlement_resolved(&client, &base, &token).await);
    }
}
