//! Deterministic loopback tests for live catalog pricing fetchers and cache behavior.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::routing::get;
use hermes_providers::live_pricing::{self, HttpPricingJsonSource, fetch_provider_pricing_with};
use hermes_providers::pricing::{self, PricingCache};
use serde_json::json;
use tempfile::tempdir;

#[derive(Clone, Default)]
struct Capture {
    paths: Arc<Mutex<Vec<String>>>,
    auths: Arc<Mutex<Vec<String>>>,
    calls: Arc<AtomicUsize>,
    fail: Arc<std::sync::atomic::AtomicBool>,
}

async fn models(State(capture): State<Capture>, headers: HeaderMap, uri: Uri) -> impl IntoResponse {
    capture.calls.fetch_add(1, Ordering::SeqCst);
    capture.paths.lock().unwrap().push(uri.to_string());
    capture.auths.lock().unwrap().push(
        headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned(),
    );
    if capture.fail.load(Ordering::SeqCst) {
        return (StatusCode::INTERNAL_SERVER_ERROR, "down".to_owned());
    }
    (
        StatusCode::OK,
        json!({
            "data": [
                {"id": "vendor/paid", "pricing": {"prompt": "0.000001", "completion": "0.000003",
                    "input_cache_read": "0.0000001", "original": {"prompt": "0.00000125", "completion": "0.000003"}}},
                {"id": "vendor/free", "pricing": {"prompt": "0", "completion": "0"}},
                {"id": "kilo-auto/free", "isFree": true,
                    "pricing": {"prompt": "0.000002", "completion": "0.000004"}},
                {"id": "varies", "pricing": {"prompt": "-1", "completion": "-1"}}
            ]
        })
        .to_string(),
    )
}

async fn serve(capture: Capture) -> String {
    let app = Router::new().fallback(get(models)).with_state(capture);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{address}")
}

#[tokio::test]
async fn openrouter_live_pricing_fetches_caches_by_credential_and_backs_off_failures() {
    let capture = Capture::default();
    let base = serve(capture.clone()).await;
    let cache = PricingCache::new();
    let source = HttpPricingJsonSource;
    let first = fetch_provider_pricing_with(
        &source,
        &cache,
        "openrouter",
        &format!("{base}/api"),
        "key-a",
        2.0,
        false,
        100.0,
    )
    .await;
    assert_eq!(first["vendor/paid"].prompt, "0.000001");
    assert_eq!(
        first["vendor/paid"].input_cache_read.as_deref(),
        Some("0.0000001")
    );
    assert_eq!(first["vendor/free"].prompt, "0");
    assert_eq!(capture.calls.load(Ordering::SeqCst), 1);
    assert_eq!(capture.paths.lock().unwrap()[0], "/api/v1/models");
    assert_eq!(capture.auths.lock().unwrap()[0], "Bearer key-a");

    // Same endpoint + credential hits the cache without dialing.
    let cached = fetch_provider_pricing_with(
        &source,
        &cache,
        "openrouter",
        &format!("{base}/api/v1"),
        "key-a",
        2.0,
        false,
        101.0,
    )
    .await;
    assert_eq!(cached["vendor/paid"].completion, "0.000003");
    assert_eq!(capture.calls.load(Ordering::SeqCst), 1);
    // Hot-path peek sees the authenticated catalog without I/O.
    let peek = cache.peek(&format!("{base}/api"), 102.0);
    assert!(peek.contains_key("vendor/paid"));

    // A rotated credential uses a distinct cache entry and sends its own bearer.
    let rotated = fetch_provider_pricing_with(
        &source,
        &cache,
        "openrouter",
        &format!("{base}/api"),
        "key-b",
        2.0,
        false,
        103.0,
    )
    .await;
    assert!(rotated.contains_key("vendor/paid"));
    assert_eq!(capture.calls.load(Ordering::SeqCst), 2);
    assert_eq!(capture.auths.lock().unwrap()[1], "Bearer key-b");

    // Force refresh re-dials and updates the same credential entry.
    capture.fail.store(true, Ordering::SeqCst);
    let failed = fetch_provider_pricing_with(
        &source,
        &cache,
        "openrouter",
        &format!("{base}/api"),
        "key-a",
        2.0,
        true,
        110.0,
    )
    .await;
    assert!(failed.is_empty());
    assert_eq!(capture.calls.load(Ordering::SeqCst), 3);
    // Failed empty results are cached for the 120 s failure TTL.
    capture.fail.store(false, Ordering::SeqCst);
    let still_empty = fetch_provider_pricing_with(
        &source,
        &cache,
        "openrouter",
        &format!("{base}/api"),
        "key-a",
        2.0,
        false,
        150.0,
    )
    .await;
    assert!(still_empty.is_empty());
    assert_eq!(capture.calls.load(Ordering::SeqCst), 3);
    // Past the failure window it re-dials and recovers.
    let recovered = fetch_provider_pricing_with(
        &source,
        &cache,
        "openrouter",
        &format!("{base}/api"),
        "key-a",
        2.0,
        false,
        231.0,
    )
    .await;
    assert!(recovered.contains_key("vendor/paid"));
    assert_eq!(capture.calls.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn provider_adapters_use_their_catalog_shapes_and_nous_keeps_sale_chrome() {
    let capture = Capture::default();
    let base = serve(capture.clone()).await;
    let cache = PricingCache::new();
    let source = HttpPricingJsonSource;

    let nous = fetch_provider_pricing_with(
        &source,
        &cache,
        "nous",
        &format!("{base}/nous/v1"),
        "nous-key",
        2.0,
        false,
        100.0,
    )
    .await;
    let row = pricing::pricing_row(&nous["vendor/paid"], "nous");
    // original $1.25 input vs current $1.00 → 20% off; $3.00 output unchanged.
    assert_eq!(row["discount_percent"], 20);
    assert_eq!(row["was_input"], "$1.25");
    assert_eq!(row["was_output"], "$3.00");
    assert_eq!(
        capture.paths.lock().unwrap().last().unwrap(),
        "/nous/v1/models"
    );

    let kilo = fetch_provider_pricing_with(
        &source,
        &cache,
        "kilocode",
        &format!("{base}/kilo"),
        "kilo-key",
        2.0,
        false,
        100.0,
    )
    .await;
    assert_eq!(kilo["kilo-auto/free"].prompt, "0");
    assert_eq!(kilo["kilo-auto/free"].completion, "0");
    assert!(!kilo.contains_key("varies"));
    assert_eq!(
        capture.paths.lock().unwrap().last().unwrap(),
        "/kilo/models"
    );

    // A Nous catalog has a 300 s TTL; past it a plain read re-dials.
    let calls_before = capture.calls.load(Ordering::SeqCst);
    let _ = fetch_provider_pricing_with(
        &source,
        &cache,
        "nous",
        &format!("{base}/nous/v1"),
        "nous-key",
        2.0,
        false,
        401.0,
    )
    .await;
    assert_eq!(capture.calls.load(Ordering::SeqCst), calls_before + 1);
}

#[tokio::test]
async fn provider_adapter_parsers_cover_gateway_novita_and_deepinfra() {
    // Exercise the exported parsers directly (shapes verified in upstream fixtures).
    let gateway = live_pricing::parse_ai_gateway_payload(&json!({
        "data": [{"id": "openai/gpt-5", "pricing": {"input": "0.000001", "output": "0.000002"}}]
    }));
    assert_eq!(gateway["openai/gpt-5"].prompt, "0.000001");
    let novita = live_pricing::parse_novita_payload(&json!({
        "data": [{"id": "m", "input_token_price_per_m": 3000, "output_token_price_per_m": 12000}]
    }));
    assert_eq!(pricing::format_price_per_mtok(&novita["m"].prompt), "$0.30");
    let deepinfra = live_pricing::parse_deepinfra_payload(&json!({
        "data": [
            {"id": "meta/chat", "metadata": {"tags": ["chat"],
                "pricing": {"input_tokens": 1.0, "output_tokens": 2.0, "cache_read_tokens": 0.2}}},
            {"id": "embed", "metadata": {"pricing": {"input_tokens": 0.1}}}
        ]
    }));
    assert_eq!(
        pricing::format_price_per_mtok(&deepinfra["meta/chat"].input_cache_read.clone().unwrap()),
        "$0.20"
    );
    assert!(!deepinfra.contains_key("embed"));

    // The process-wide refresh helper is a no-op for providers without a live fetcher.
    let dir = tempdir().unwrap();
    let _ = dir.path();
    assert!(
        live_pricing::provider_pricing("fireworks", "", "", false, 100.0)
            .await
            .is_empty()
    );
}
