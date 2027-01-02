//! Deterministic tests for the cross-process live pricing disk mirror, cached policy allowlist
//! cold-cache behavior and background prewarm mirroring. No sleeps or external network.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use base64::Engine as _;
use hermes_providers::background::ManualWorker;
use hermes_providers::live_pricing::{
    NOUS_CATALOG_TTL_SECONDS, PricingJsonSource, PricingPrewarmTarget, PricingPrewarmer,
    fetch_provider_pricing_for_profile_with, nous_policy_allowed_ids_cached_with,
    nous_policy_allowed_ids_with, peek_provider_pricing_for_profile_with,
    peek_provider_usage_basis_for_profile_with, persist_catalog_mirror, pricing_cache_scope,
};
use hermes_providers::pricing::{PricingCache, UsageBasis};
use hermes_providers::pricing_mirror::{
    PRICING_DISK_STALE_TTL_SECONDS, clear_catalog, load_catalog, pricing_mirror_path,
};
use hermes_runtime::clock::{Clock, FakeClock};
use serde_json::{Value, json};
use tempfile::tempdir;

struct CountingSource {
    payload: Mutex<Result<Value, String>>,
    calls: AtomicUsize,
}

impl CountingSource {
    fn ok(payload: Value) -> Self {
        Self {
            payload: Mutex::new(Ok(payload)),
            calls: AtomicUsize::new(0),
        }
    }

    fn failing() -> Self {
        Self {
            payload: Mutex::new(Err("offline".to_owned())),
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl PricingJsonSource for CountingSource {
    async fn get_json(
        &self,
        _url: &str,
        _headers: &[(String, String)],
        _timeout_seconds: f64,
    ) -> Result<Value, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.payload.lock().unwrap().clone()
    }
}

fn openrouter_payload() -> Value {
    json!({
        "data": [{
            "id": "vendor/model",
            "pricing": {
                "prompt": "0.000001",
                "completion": "0.000003",
                "input_cache_read": "0.0000001"
            }
        }]
    })
}

fn nous_payload() -> Value {
    json!({
        "data": [
            {"id": "allowed/a", "pricing": {"prompt": "0.000001", "completion": "0.000002"}},
            {"id": "allowed/b", "pricing": {"prompt": "0.000002", "completion": "0.000004"}}
        ],
        "usage_basis": {"model_id": "base/model", "name": "Base Model"}
    })
}

fn write_policy_token(root: &std::path::Path, policy_present: bool) {
    let token = if policy_present {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(json!({"policy_present": true}).to_string());
        format!("h.{payload}.s")
    } else {
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(json!({"policy_present": false}).to_string());
        format!("h.{payload}.s")
    };
    std::fs::write(
        root.join("auth.json"),
        json!({
            "version": 1,
            "providers": {"nous": {"access_token": token}}
        })
        .to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn profile_fetch_mirrors_rows_and_basis_for_cold_process_peeks() {
    let root = tempdir().unwrap();
    let cache = PricingCache::new();
    let base = "https://openrouter.example/api/v1";
    let key = "secret-openrouter-key";
    let source = CountingSource::ok(openrouter_payload());
    let rows = fetch_provider_pricing_for_profile_with(
        &source,
        &cache,
        root.path(),
        "openrouter",
        base,
        key,
        2.0,
        false,
        1_000.0,
    )
    .await;
    assert!(rows.contains_key("vendor/model"));
    assert_eq!(source.calls(), 1);
    assert!(pricing_mirror_path(root.path()).exists());
    let text = std::fs::read_to_string(pricing_mirror_path(root.path())).unwrap();
    assert!(!text.contains(key));

    // A second cache (new process) hydrates from disk without any network source.
    let cold = PricingCache::new();
    let hydrated = peek_provider_pricing_for_profile_with(
        &cold,
        root.path(),
        "openrouter",
        base,
        key,
        1_100.0,
    );
    assert_eq!(hydrated["vendor/model"].prompt, "0.000001");
    assert_eq!(
        hydrated["vendor/model"].input_cache_read.as_deref(),
        Some("0.0000001")
    );
    // The hydrated process cache now serves the entry until the mirror's stale TTL.
    assert!(
        peek_provider_pricing_for_profile_with(
            &cold,
            root.path(),
            "openrouter",
            base,
            key,
            1_000.0 + PRICING_DISK_STALE_TTL_SECONDS - 1.0,
        )
        .contains_key("vendor/model")
    );
    assert!(
        peek_provider_pricing_for_profile_with(
            &cold,
            root.path(),
            "openrouter",
            base,
            key,
            1_000.0 + PRICING_DISK_STALE_TTL_SECONDS + 1.0,
        )
        .is_empty()
    );

    // Credential isolation: another key never reads the mirrored catalog.
    assert!(
        peek_provider_pricing_for_profile_with(
            &PricingCache::new(),
            root.path(),
            "openrouter",
            base,
            "rotated-key",
            1_100.0,
        )
        .is_empty()
    );

    // A failed refresh never overwrites the mirrored success row.
    let failing = CountingSource::failing();
    let failed = fetch_provider_pricing_for_profile_with(
        &failing,
        &PricingCache::new(),
        root.path(),
        "openrouter",
        base,
        key,
        2.0,
        true,
        1_200.0,
    )
    .await;
    assert!(failed.is_empty());
    assert!(
        load_catalog(root.path(), base, key, 1_200.0)
            .unwrap()
            .rows
            .contains_key("vendor/model")
    );

    // Nous carries usage_basis and the 300 s catalog TTL into the mirror.
    let nous_base = "https://nous.example/v1";
    let nous_source = CountingSource::ok(nous_payload());
    let nous = fetch_provider_pricing_for_profile_with(
        &nous_source,
        &PricingCache::new(),
        root.path(),
        "nous",
        nous_base,
        key,
        2.0,
        false,
        2_000.0,
    )
    .await;
    assert!(nous.contains_key("allowed/a"));
    let mirrored = load_catalog(root.path(), nous_base, key, 2_100.0).unwrap();
    assert_eq!(
        mirrored.usage_basis,
        Some(UsageBasis {
            model_id: "base/model".to_owned(),
            name: "Base Model".to_owned(),
        })
    );
    let cold_nous = PricingCache::new();
    assert_eq!(
        peek_provider_usage_basis_for_profile_with(
            &cold_nous,
            root.path(),
            "nous",
            nous_base,
            key,
            2_100.0,
        )
        .unwrap()
        .name,
        "Base Model"
    );
    assert!(
        peek_provider_usage_basis_for_profile_with(
            &PricingCache::new(),
            root.path(),
            "nous",
            nous_base,
            key,
            2_000.0 + NOUS_CATALOG_TTL_SECONDS,
        )
        .is_none()
    );
    assert!(
        peek_provider_pricing_for_profile_with(
            &PricingCache::new(),
            root.path(),
            "nous",
            nous_base,
            key,
            2_000.0 + NOUS_CATALOG_TTL_SECONDS,
        )
        .is_empty()
    );
    assert!(clear_catalog(root.path()));
    assert!(
        peek_provider_pricing_for_profile_with(
            &PricingCache::new(),
            root.path(),
            "openrouter",
            base,
            key,
            1_100.0,
        )
        .is_empty()
    );
}

#[tokio::test]
async fn policy_allowlist_survives_cold_process_via_mirror_and_fails_open_when_expired() {
    let root = tempdir().unwrap();
    write_policy_token(root.path(), true);
    let base = "https://nous-policy.example/v1";
    let key = "policy-key";
    let cache = PricingCache::new();
    let source = CountingSource::ok(nous_payload());
    let allowed =
        nous_policy_allowed_ids_with(&source, &cache, root.path(), base, key, 2.0, false, 1_000.0)
            .await
            .unwrap();
    assert!(allowed.contains("allowed/a"));
    assert!(allowed.contains("allowed/b"));
    assert_eq!(source.calls(), 1);
    let scope = pricing_cache_scope("nous", base, key).unwrap();
    assert_eq!(
        load_catalog(root.path(), &scope, key, 1_000.0)
            .unwrap()
            .usage_basis
            .unwrap()
            .model_id,
        "base/model"
    );

    // Cached-only read in a fresh process (empty process cache) reads the disk mirror.
    let cold = PricingCache::new();
    let cached = nous_policy_allowed_ids_cached_with(&cold, root.path(), base, key, 1_100.0)
        .expect("disk mirror fills cold cached-only read");
    assert!(cached.contains("allowed/a"));
    assert!(cached.contains("allowed/b"));

    // The async picker read also answers from disk without dialing a fresh source.
    let cold_async = PricingCache::new();
    let untouched = CountingSource::ok(json!({"data": []}));
    let allowed = nous_policy_allowed_ids_with(
        &untouched,
        &cold_async,
        root.path(),
        base,
        key,
        2.0,
        false,
        1_200.0,
    )
    .await
    .unwrap();
    assert!(allowed.contains("allowed/a"));
    assert_eq!(untouched.calls(), 0);

    // Expired 300 s mirror misses (fail-open cached read) and forces a fresh fetch on the async path.
    assert!(
        nous_policy_allowed_ids_cached_with(
            &PricingCache::new(),
            root.path(),
            base,
            key,
            1_000.0 + NOUS_CATALOG_TTL_SECONDS,
        )
        .is_none()
    );
    let fresh = CountingSource::ok(json!({
        "data": [{"id": "fresh/only", "pricing": {"prompt": "0.000001", "completion": "0.000001"}}]
    }));
    let refreshed = nous_policy_allowed_ids_with(
        &fresh,
        &PricingCache::new(),
        root.path(),
        base,
        key,
        2.0,
        false,
        1_000.0 + NOUS_CATALOG_TTL_SECONDS,
    )
    .await
    .unwrap();
    assert!(refreshed.contains("fresh/only"));
    assert_eq!(fresh.calls(), 1);

    // Force refresh bypasses the disk mirror and rewrites it.
    let forced_source = CountingSource::ok(json!({
        "data": [{"id": "forced/only", "pricing": {"prompt": "0.000001", "completion": "0.000001"}}]
    }));
    let forced = nous_policy_allowed_ids_with(
        &forced_source,
        &PricingCache::new(),
        root.path(),
        base,
        key,
        2.0,
        true,
        2_000.0,
    )
    .await
    .unwrap();
    assert!(forced.contains("forced/only"));
    assert_eq!(forced_source.calls(), 1);
    let mirrored = load_catalog(root.path(), &scope, key, 2_000.0).unwrap();
    assert!(mirrored.rows.contains_key("forced/only"));
    assert!(!mirrored.rows.contains_key("fresh/only"));

    // A no-policy token never filters and never dials.
    write_policy_token(root.path(), false);
    let no_policy_source = CountingSource::ok(nous_payload());
    assert!(
        nous_policy_allowed_ids_with(
            &no_policy_source,
            &PricingCache::new(),
            root.path(),
            base,
            key,
            2.0,
            false,
            2_000.0,
        )
        .await
        .is_none()
    );
    assert_eq!(no_policy_source.calls(), 0);
    assert!(
        nous_policy_allowed_ids_cached_with(&PricingCache::new(), root.path(), base, key, 2_000.0)
            .is_none()
    );
}

#[test]
fn prewarm_for_profile_mirrors_catalog_with_fake_clock_and_manual_worker() {
    let root = tempdir().unwrap();
    let clock = Arc::new(FakeClock::new(5_000.0));
    let clock_dyn: Arc<dyn Clock> = clock.clone();
    let worker = ManualWorker::new();
    let source = Arc::new(CountingSource::ok(openrouter_payload()));
    let cache = Arc::new(PricingCache::new());
    let prewarmer = Arc::new(PricingPrewarmer::new(
        Arc::clone(&cache),
        source.clone(),
        clock_dyn,
        Arc::new(worker.clone()),
    ));
    let target = PricingPrewarmTarget::new(
        "openrouter",
        "https://openrouter-prewarm.example/api",
        "prewarm-key",
    );
    assert!(prewarmer.prewarm_async_for_profile(
        root.path(),
        "profile-prewarm",
        std::slice::from_ref(&target),
        false,
    ));
    assert_eq!(worker.pending_names(), ["hermes-picker-pricing-prewarm"]);
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(source.calls(), 1);
    let scope = pricing_cache_scope(
        "openrouter",
        "https://openrouter-prewarm.example/api",
        "prewarm-key",
    )
    .unwrap();
    let mirrored = load_catalog(root.path(), &scope, "prewarm-key", 5_000.0).unwrap();
    assert!(mirrored.rows.contains_key("vendor/model"));
    assert!(prewarmer.cached(&target).contains_key("vendor/model"));

    // Daily forced prewarm also writes the mirrored row with the advanced clock.
    clock.advance(60_000.0);
    assert!(prewarmer.maybe_daily_prewarm_for_profile(
        root.path(),
        "profile-prewarm",
        std::slice::from_ref(&target),
    ));
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(source.calls(), 2);
    assert!(load_catalog(root.path(), &scope, "prewarm-key", 65_000.0).is_some());
}

#[test]
fn persist_mirror_matches_scope_and_rejects_non_live_providers() {
    let root = tempdir().unwrap();
    let cache = PricingCache::new();
    let mut rows = std::collections::BTreeMap::new();
    rows.insert(
        "m".to_owned(),
        hermes_providers::pricing::PricingEntry {
            prompt: "0.000001".to_owned(),
            ..Default::default()
        },
    );
    assert!(!persist_catalog_mirror(
        &cache,
        root.path(),
        "fireworks",
        "",
        "",
        &rows,
        10.0,
    ));
    assert!(!pricing_mirror_path(root.path()).exists());
    assert!(persist_catalog_mirror(
        &cache,
        root.path(),
        "openrouter",
        "https://openrouter-persist.example/api",
        "persist-key",
        &rows,
        10.0,
    ));
    let scope = pricing_cache_scope(
        "openrouter",
        "https://openrouter-persist.example/api/v1",
        "persist-key",
    )
    .unwrap();
    assert!(load_catalog(root.path(), &scope, "persist-key", 11.0).is_some());
    // The process cache was untouched by persist; only the disk mirror was written.
    assert!(cache.get(&scope, "persist-key", 11.0).is_none());
}
