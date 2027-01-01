//! Loopback tests for the dashboard token-provider auth seam, audit events, peer-access
//! contract and login rate-limiter edges.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::http::{StatusCode, header};
use serde_json::{Value, json};

use super::tests::{
    ScriptedRunner, dashboard, no_redirect_client, spawn_gateway, test_root, test_state,
};
use super::{
    DashboardState, DashboardTokenProvider, PW_RATE_MAX_BUCKETS, TokenPrincipal, TokenProviderError,
};

struct FixedTokenProvider {
    name: &'static str,
    secret: &'static str,
    peer: bool,
}

impl DashboardTokenProvider for FixedTokenProvider {
    fn name(&self) -> &'static str {
        self.name
    }
    fn supports_peer_pass(&self) -> bool {
        self.peer
    }
    fn verify_token(&self, token: &str) -> Result<Option<TokenPrincipal>, TokenProviderError> {
        if token == self.secret {
            Ok(Some(TokenPrincipal {
                provider: self.name,
                subject: "svc-user".to_owned(),
                email: "svc@example.com".to_owned(),
                scopes: vec!["drain".to_owned()],
            }))
        } else {
            Ok(None)
        }
    }
}

struct UnreachableTokenProvider;

impl DashboardTokenProvider for UnreachableTokenProvider {
    fn name(&self) -> &'static str {
        "tok-down"
    }
    fn verify_token(&self, _token: &str) -> Result<Option<TokenPrincipal>, TokenProviderError> {
        Err(TokenProviderError::Unreachable(
            "backing store down".to_owned(),
        ))
    }
}

struct BuggyTokenProvider;

impl DashboardTokenProvider for BuggyTokenProvider {
    fn name(&self) -> &'static str {
        "tok-buggy"
    }
    fn verify_token(&self, _token: &str) -> Result<Option<TokenPrincipal>, TokenProviderError> {
        Err(TokenProviderError::Internal("bug".to_owned()))
    }
}

#[tokio::test]
async fn token_provider_routes_audit_success_failure_and_peer_contract() {
    let (_dir, root) = test_root();
    let dashboard: Arc<DashboardState> = dashboard(None);
    dashboard.register_token_route("/api/auth/me");
    dashboard.register_token_provider(Arc::new(UnreachableTokenProvider));
    dashboard.register_token_provider(Arc::new(BuggyTokenProvider));
    dashboard.register_token_provider(Arc::new(FixedTokenProvider {
        name: "tok",
        secret: "good-secret",
        peer: false,
    }));
    let state = test_state(&root, Arc::clone(&dashboard), Arc::new(ScriptedRunner));
    let (base, server) = spawn_gateway(state).await;
    let client = no_redirect_client();

    // No bearer -> 401 token_auth_failure (not the cookie gate's 401 shape).
    let refused = client
        .get(format!("{base}/api/auth/me"))
        .send()
        .await
        .unwrap();
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    let payload: Value = refused.json().await.unwrap();
    assert_eq!(payload["error"], "unauthenticated");

    // Wrong token after unreachable providers -> 503 (later internal bug is skipped).
    let outage = client
        .get(format!("{base}/api/auth/me"))
        .header(header::AUTHORIZATION, "Bearer wrong-token")
        .send()
        .await
        .unwrap();
    assert_eq!(outage.status(), StatusCode::SERVICE_UNAVAILABLE);
    let outage_payload: Value = outage.json().await.unwrap();
    assert!(
        outage_payload["detail"]
            .as_str()
            .unwrap()
            .contains("tok-down"),
        "{outage_payload}"
    );

    // A later provider accepting the token beats the earlier outage.
    let accepted = client
        .get(format!("{base}/api/auth/me"))
        .header(header::AUTHORIZATION, "Bearer good-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), StatusCode::OK);
    let me: Value = accepted.json().await.unwrap();
    assert_eq!(me["user_id"], "svc-user");
    assert_eq!(me["email"], "svc@example.com");
    assert_eq!(me["provider"], "tok");

    // The exact path registration does not make unrelated routes token-authable.
    let unrelated = client
        .get(format!("{base}/api/vault"))
        .header(header::AUTHORIZATION, "Bearer good-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(unrelated.status(), StatusCode::UNAUTHORIZED);

    // Token-like credentials never reach the audit log.
    let audit_path = root.join("logs/dashboard-auth.log");
    let audit_text = std::fs::read_to_string(&audit_path).unwrap();
    assert!(audit_text.contains("token_auth_failure"), "{audit_text}");
    assert!(
        audit_text.contains("no_provider_recognises_token"),
        "{audit_text}"
    );
    assert!(audit_text.contains("provider_unreachable"), "{audit_text}");
    assert!(audit_text.contains("token_auth_success"), "{audit_text}");
    assert!(!audit_text.contains("good-secret"), "{audit_text}");
    assert!(!audit_text.contains("wrong-token"), "{audit_text}");

    // `/api/status` advertises peer_access only while a peer-pass provider is registered.
    let status: Value = client
        .get(format!("{base}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["peer_access"], 0);
    dashboard.register_token_provider(Arc::new(FixedTokenProvider {
        name: "peer",
        secret: "",
        peer: true,
    }));
    let status: Value = client
        .get(format!("{base}/api/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["peer_access"], 1);
    dashboard.clear_token_routes();
    dashboard.clear_token_providers();
    server.abort();
}

#[test]
fn login_rate_limiter_caps_buckets_and_evicts_least_recently_active_ip() {
    let dashboard =
        super::DashboardState::with_token("test-token-value-32-characters".to_owned(), false, None);
    let base = Instant::now();
    for index in 0..PW_RATE_MAX_BUCKETS {
        assert!(!dashboard.login_rate_limited_at(
            &format!("198.51.100.{index}"),
            base + Duration::from_millis(index as u64),
        ));
    }
    // Touch the oldest bucket: it becomes recently active and must survive the next eviction.
    assert!(!dashboard.login_rate_limited_at(
        "198.51.100.0",
        base + Duration::from_millis(PW_RATE_MAX_BUCKETS as u64),
    ));
    assert!(!dashboard.login_rate_limited_at(
        "203.0.113.250",
        base + Duration::from_millis(PW_RATE_MAX_BUCKETS as u64 + 1),
    ));
    let buckets = dashboard.login_attempts.lock().unwrap();
    assert_eq!(buckets.len(), PW_RATE_MAX_BUCKETS);
    assert!(buckets.contains_key("198.51.100.0"));
    assert!(buckets.contains_key("203.0.113.250"));
    assert!(!buckets.contains_key("198.51.100.1"));
    drop(buckets);
}

#[tokio::test]
async fn drain_secret_provider_registers_token_route_and_audits() {
    let (_dir, root) = test_root();
    let dashboard: Arc<DashboardState> = dashboard(None);
    let strong = "Xq3v9L2mN7pR4sT8uW1yZ6aB0cD5eFgH2jK7lM9nP3qR6sV8x";
    super::drain_auth::register_from_profile_with_env(&dashboard, &root, |name| {
        (name == "HERMES_DASHBOARD_DRAIN_SECRET").then(|| strong.to_owned())
    })
    .unwrap();
    let state = test_state(&root, Arc::clone(&dashboard), Arc::new(ScriptedRunner));
    let (base, server) = spawn_gateway(state).await;
    let client = no_redirect_client();

    let drained = client
        .post(format!("{base}/api/gateway/drain"))
        .header(header::AUTHORIZATION, format!("Bearer {strong}"))
        .json(&json!({"action": "drain", "suppress_notification": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(drained.status(), StatusCode::OK);
    let payload: Value = drained.json().await.unwrap();
    assert_eq!(payload["ok"], true);
    assert_eq!(payload["action"], "drain");

    let wrong = client
        .post(format!("{base}/api/gateway/drain"))
        .header(header::AUTHORIZATION, "Bearer wrong-secret")
        .json(&json!({"action": "cancel"}))
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    let missing = client
        .post(format!("{base}/api/gateway/drain"))
        .json(&json!({"action": "cancel"}))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::UNAUTHORIZED);
    // Another gateway route is not token-authable through the drain secret.
    let other = client
        .post(format!("{base}/api/gateway/stop"))
        .header(header::AUTHORIZATION, format!("Bearer {strong}"))
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(other.status(), StatusCode::UNAUTHORIZED);

    let audit = std::fs::read_to_string(root.join("logs/dashboard-auth.log")).unwrap();
    assert!(
        audit.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|row| {
                row["event"] == "token_auth_success"
                    && row["provider"] == "drain-secret"
                    && row["path"] == "/api/gateway/drain"
            })
        }),
        "{audit}"
    );
    assert!(
        audit.lines().any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|row| {
                row["event"] == "token_auth_failure"
                    && row["reason"] == "no_provider_recognises_token"
                    && row["path"] == "/api/gateway/drain"
            })
        }),
        "{audit}"
    );
    assert!(!audit.contains(strong));
    dashboard.clear_token_routes();
    dashboard.clear_token_providers();
    server.abort();
}
