#![forbid(unsafe_code)]

//! Account-usage depth: Nous Portal account snapshots and header gauges, OpenCode Go usage,
//! injectable JSON/HTTP usage sources and cache-storable shapes.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::IntoResponse;
use axum::routing::get;
use hermes_providers::usage_windows::fetch::{
    BuiltinUsageFetcher, UsageJsonSource, parse_opencode_go_usage_payload,
};
use hermes_providers::usage_windows::nous::{
    apply_header_gauge, build_nous_credits_snapshot, parse_credits_headers,
    snapshot_is_usage_window,
};
use hermes_providers::usage_windows::warm::{UsageFetcher, UsageWarmRequest, has_account_usage};
use serde_json::{Value, json};
use tempfile::tempdir;

type SeenRequests = Vec<(String, Vec<(String, String)>)>;

struct FakeSource {
    responses: BTreeMap<String, Value>,
    seen: Mutex<SeenRequests>,
}

impl UsageJsonSource for FakeSource {
    fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        _timeout_seconds: f64,
    ) -> Result<Value, String> {
        self.seen
            .lock()
            .unwrap()
            .push((url.to_owned(), headers.to_vec()));
        self.responses
            .get(url)
            .cloned()
            .ok_or_else(|| "HTTPStatusError: HTTP 404 Not Found".to_owned())
    }
}

fn portal_payload() -> Value {
    let now_ms = chrono::Utc::now().timestamp_millis();
    json!({
        "logged_in": true,
        "subscription": {"plan": "Pro", "current_period_end": "2027-01-01"},
        "paid_service_access": true,
        "paid_service_access_info": {"purchased_credits_remaining": 5.0},
        "usage_window": {
            "gauges": [
                {"id": "day", "scope": "all", "label": "Today", "used_bp": 7600, "resets_at_ms": now_ms + 3_600_000},
                {"id": "week", "scope": "all", "label": "This week", "used_bp": 4000, "resets_at_ms": now_ms + 86_400_000},
                {"id": "top_tier", "scope": "top_tier", "label": "Large models (monthly)", "used_bp": 10000, "resets_at_ms": now_ms + 86_400_000}
            ],
            "keep_going_on_credits": false
        }
    })
}

#[test]
fn builtin_usage_fetcher_reads_nous_portal_and_opencode_go_through_injected_json_source() {
    assert!(has_account_usage("nous"));
    assert!(has_account_usage("opencode-go"));
    let root = tempdir().unwrap();
    std::fs::write(
        root.path().join("auth.json"),
        json!({
            "version": 1,
            "providers": {
                "nous": {
                    "access_token": "portal-secret-token",
                    "refresh_token": "refresh-secret",
                    "portal_base_url": "https://portal.loopback"
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let mut responses = BTreeMap::new();
    responses.insert(
        "https://portal.loopback/api/oauth/account".to_owned(),
        portal_payload(),
    );
    responses.insert(
        "https://opencode.loopback/zen/go/v1/usage".to_owned(),
        json!({"usage": {
            "rolling": {"percent": 12.5, "resetsAt": "2027-01-01T00:00:00Z"},
            "weekly": {"percent": 40},
            "monthly": {"percent": 75, "resetsAt": "2027-02-01T00:00:00Z"}
        }}),
    );
    let source = Arc::new(FakeSource {
        responses,
        seen: Mutex::new(Vec::new()),
    });
    let fetcher = BuiltinUsageFetcher::new(root.path(), source.clone());

    let nous = fetcher
        .fetch(&UsageWarmRequest::provider("nous"), 1_000.0)
        .unwrap()
        .unwrap();
    assert_eq!(nous.provider, "nous");
    assert_eq!(nous.source, "portal-account");
    assert_eq!(nous.title, "Nous credits");
    assert_eq!(nous.plan.as_deref(), Some("Pro"));
    assert!(snapshot_is_usage_window(&nous));
    assert_eq!(nous.windows.len(), 3);
    assert_eq!(nous.windows[0].label, "Today");
    assert_eq!(nous.windows[0].used_percent, Some(76.0));
    let plan_usage = nous.plan_usage.as_ref().expect("plan_usage payload");
    assert_eq!(plan_usage["kind"], "usage_window");
    assert_eq!(plan_usage["plan"], "Pro");
    assert_eq!(plan_usage["gauges"].as_array().unwrap().len(), 3);
    assert_eq!(plan_usage["gauges"][0]["label"], "day");
    assert_eq!(plan_usage["gauges"][0]["left_fraction"], 0.24);
    assert_eq!(plan_usage["gauges"][0]["style"], "yellow");
    assert_eq!(plan_usage["credits_pay"], false);
    assert!(
        nous.details
            .iter()
            .any(|line| line.contains("Monthly large-model usage is used up."))
    );
    assert!(nous.details.iter().any(|line| line
        == "Keep going on credits: off. Hermes waits for the reset (turn on in /billing topup)."));
    assert!(
        nous.details
            .iter()
            .any(|line| line == "Top-up credits: $5.00")
    );

    let go = fetcher
        .fetch(
            &UsageWarmRequest {
                provider: "opencode-go".to_owned(),
                identity_id: None,
                base_url: Some("https://opencode.loopback/zen/go/v1".to_owned()),
                api_key: Some("go-secret-token".to_owned()),
                read_only: true,
            },
            1_000.0,
        )
        .unwrap()
        .unwrap();
    assert_eq!(go.provider, "opencode-go");
    assert_eq!(go.source, "go_usage_api");
    assert_eq!(
        go.windows
            .iter()
            .map(|window| (window.label.as_str(), window.used_percent))
            .collect::<Vec<_>>(),
        [
            ("Rolling window", Some(12.5)),
            ("Weekly", Some(40.0)),
            ("Monthly", Some(75.0)),
        ]
    );
    assert!(go.windows[0].resets_at.is_some());

    let seen = source.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].0, "https://portal.loopback/api/oauth/account");
    assert!(
        seen[0]
            .1
            .iter()
            .any(|(name, value)| name == "Authorization" && value == "Bearer portal-secret-token")
    );
    assert_eq!(seen[1].0, "https://opencode.loopback/zen/go/v1/usage");
    assert!(
        seen[1]
            .1
            .iter()
            .any(|(name, value)| name == "Authorization" && value == "Bearer go-secret-token")
    );

    // No token in the snapshots/cache shapes.
    assert!(
        !serde_json::to_string(&nous.to_json())
            .unwrap()
            .contains("portal-secret-token")
    );
    assert!(
        !serde_json::to_string(&go.to_json())
            .unwrap()
            .contains("go-secret-token")
    );
}

#[test]
fn builtin_usage_fetcher_surfaces_nous_portal_error_payloads() {
    let root = tempdir().unwrap();
    std::fs::write(
        root.path().join("auth.json"),
        json!({
            "version": 1,
            "providers": {"nous": {
                "access_token": "portal-secret-token",
                "portal_base_url": "https://portal.loopback"
            }}
        })
        .to_string(),
    )
    .unwrap();
    let mut responses = BTreeMap::new();
    responses.insert(
        "https://portal.loopback/api/oauth/account".to_owned(),
        json!({"error": "token_expired"}),
    );
    let source = Arc::new(FakeSource {
        responses,
        seen: Mutex::new(Vec::new()),
    });
    let fetcher = BuiltinUsageFetcher::new(root.path(), source);
    let error = fetcher
        .fetch(&UsageWarmRequest::provider("nous"), 1_000.0)
        .unwrap_err();
    assert_eq!(error, "token_expired");
}

#[test]
fn opencode_go_parser_skips_missing_and_invalid_percent_rows() {
    let snapshot = parse_opencode_go_usage_payload(
        &json!({"usage": {
            "rolling": {"percent": null},
            "weekly": {"percent": "not-a-number"},
            "monthly": {"percent": 50}
        }}),
        10.0,
    );
    assert_eq!(snapshot.windows.len(), 1);
    assert_eq!(snapshot.windows[0].label, "Monthly");
    assert_eq!(snapshot.windows[0].used_percent, Some(50.0));
    assert!(
        parse_opencode_go_usage_payload(&json!({}), 10.0)
            .windows
            .is_empty()
    );
}

#[test]
fn portal_account_snapshot_parses_legacy_plan_and_header_overlay() {
    let legacy = json!({
        "logged_in": true,
        "portal_base_url": "https://portal.test",
        "subscription": {
            "plan": "Plus",
            "monthly_credits": 20.0,
            "credits_remaining": 5.0,
            "rollover_credits": 2.5
        },
        "paid_service_access_info": {"total_usable_credits": 17.34}
    });
    let snapshot = build_nous_credits_snapshot(&legacy, true, 100.0).unwrap();
    assert_eq!(snapshot.windows.len(), 1);
    assert_eq!(snapshot.windows[0].label, "Subscription");
    assert_eq!(snapshot.windows[0].used_percent, Some(75.0));
    assert!(
        snapshot
            .details
            .iter()
            .any(|line| line == "Rollover: $2.50")
    );
    assert!(
        snapshot
            .details
            .iter()
            .any(|line| line.starts_with("Top up: https://portal.test/billing"))
    );

    let now_ms = 1_800_000_000_000_i64;
    let headers = vec![
        ("x-nous-credits-version".to_owned(), "1".to_owned()),
        ("x-nous-credits-remaining-micros".to_owned(), "0".to_owned()),
        ("x-nous-credits-remaining-usd".to_owned(), "0.00".to_owned()),
        ("x-nous-credits-subscription-micros".to_owned(), "0".to_owned()),
        ("x-nous-credits-subscription-usd".to_owned(), "0.00".to_owned()),
        ("x-nous-credits-rollover-micros".to_owned(), "0".to_owned()),
        ("x-nous-credits-purchased-micros".to_owned(), "0".to_owned()),
        ("x-nous-credits-purchased-usd".to_owned(), "0.00".to_owned()),
        ("x-nous-credits-as-of-ms".to_owned(), now_ms.to_string()),
        ("x-nous-credits-paid-access".to_owned(), "true".to_owned()),
        (
            "x-nous-credits-denominator-kind".to_owned(),
            "usage_window".to_owned(),
        ),
        (
            "x-nous-credits-window-gauges".to_owned(),
            json!([
                {"id": "day", "scope": "all", "label": "Today", "used_bp": 8000, "resets_at_ms": now_ms + 3_600_000},
                {"id": "top_tier", "scope": "top_tier", "label": "Large models (monthly)", "used_bp": 10000, "resets_at_ms": now_ms + 3_600_000}
            ])
            .to_string(),
        ),
    ];
    let state = parse_credits_headers(&headers, now_ms).unwrap();
    assert_eq!(state.gauges.len(), 2);
    let portal = build_nous_credits_snapshot(
        &json!({
            "logged_in": true,
            "usage_window": {"gauges": [
                {"id": "day", "scope": "all", "label": "Today", "used_bp": 5000, "resets_at_ms": now_ms + 3_600_000},
                {"id": "top_tier", "scope": "top_tier", "label": "Large models (monthly)", "used_bp": 0, "resets_at_ms": now_ms + 3_600_000}
            ]}
        }),
        true,
        1_800.0,
    );
    let overlaid = apply_header_gauge(portal, Some(&state), now_ms).unwrap();
    assert_eq!(overlaid.windows[0].used_percent, Some(80.0));
    assert!(
        overlaid
            .details
            .iter()
            .any(|line| line.starts_with("Monthly large-model usage is used up."))
    );
}

#[derive(Clone)]
struct PortalSeen(Arc<Mutex<Vec<(String, String)>>>);

async fn account(State(seen): State<PortalSeen>, headers: HeaderMap) -> impl IntoResponse {
    let auth = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let accept = headers
        .get("accept")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    seen.0.lock().unwrap().push((auth, accept));
    Json(portal_payload())
}

#[tokio::test]
async fn builtin_http_source_fetches_loopback_portal_account() {
    let seen = PortalSeen(Arc::new(Mutex::new(Vec::new())));
    let app = Router::new()
        .route("/api/oauth/account", get(account))
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let root = tempdir().unwrap();
    std::fs::write(
        root.path().join("auth.json"),
        json!({
            "version": 1,
            "providers": {
                "nous": {
                    "access_token": "loopback-secret",
                    "portal_base_url": format!("http://{address}")
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    let root_path = root.path().to_path_buf();
    let snapshot = tokio::task::spawn_blocking(move || {
        let fetcher = BuiltinUsageFetcher::with_http(root_path);
        fetcher
            .fetch(&UsageWarmRequest::provider("nous"), 1_000.0)
            .unwrap()
            .unwrap()
    })
    .await
    .unwrap();
    assert_eq!(snapshot.provider, "nous");
    assert_eq!(snapshot.windows[0].label, "Today");
    let seen = seen.0.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].0, "Bearer loopback-secret");
    assert!(seen[0].1.contains("application/json"));
}
