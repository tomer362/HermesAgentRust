//! Deterministic tests for models.dev ETag/SWR refresh, manifest SWR, live pricing prewarm and
//! account-usage background warming. No sleeps or external network: loopback scripted HTTP,
//! fake clock, injectable background worker and fake fetch/source seams.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use hermes_providers::background::ManualWorker;
use hermes_providers::catalog_manifest::{
    self, CatalogManifestSource, DEFAULT_CATALOG_URL, FixtureManifestSource,
};
use hermes_providers::live_pricing::{
    DAILY_PRICING_REFRESH_SECONDS, PricingJsonSource, PricingPrewarmTarget, PricingPrewarmer,
};
use hermes_providers::models_dev::{
    self, HttpModelsDevSource, MODELS_DEV_CACHE_TTL_SECONDS, MODELS_DEV_RETRY_DELAY_SECONDS,
    ModelsDevSource,
};
use hermes_providers::pricing::PricingCache;
use hermes_providers::registry::{
    PluginProviderProfile, register_plugin_profiles, unregister_plugin_profiles,
};
use hermes_providers::usage_windows::fetch::{
    BuiltinUsageFetcher, HttpUsageJsonSource, UsageJsonSource, parse_anthropic_usage_payload,
    parse_codex_usage_payload, parse_openrouter_usage_payload,
};
use hermes_providers::usage_windows::hooks::{AccountUsageHookRunner, HookUsageFetcher};
use hermes_providers::usage_windows::warm::{
    USAGE_REFRESH_AFTER_SECONDS, UsageFetcher, UsageWarmRequest, UsageWarmer, has_account_usage,
    pooled_usage_requests,
};
use hermes_providers::usage_windows::{self, UsageSnapshot, UsageWindow, load_usage_cache};
use hermes_runtime::clock::{Clock, FakeClock};
use serde_json::{Value, json};
use tempfile::tempdir;

struct HttpReply {
    status: u16,
    body: String,
    etag: Option<String>,
}

fn json_reply(status: u16, value: &Value, etag: Option<&str>) -> HttpReply {
    HttpReply {
        status,
        body: value.to_string(),
        etag: etag.map(str::to_owned),
    }
}

fn not_modified_reply() -> HttpReply {
    HttpReply {
        status: 304,
        body: String::new(),
        etag: None,
    }
}

type CapturedHeaders = Arc<Mutex<Vec<BTreeMap<String, String>>>>;
type ScriptedHttp = (String, CapturedHeaders, JoinHandle<()>);

/// Minimal loopback HTTP server for blocking clients: one scripted reply per request, capturing
/// lowercased request headers in arrival order.
fn scripted_http(replies: Vec<HttpReply>) -> ScriptedHttp {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let captured = Arc::new(Mutex::new(Vec::new()));
    let captured_for_task = Arc::clone(&captured);
    let handle = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        for reply in replies {
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && Instant::now() < deadline =>
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("loopback server accept failed: {error}"),
                }
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0_u8; 4096];
            let header_end = loop {
                let count = stream.read(&mut chunk).unwrap();
                assert!(count > 0, "client closed before sending request headers");
                bytes.extend_from_slice(&chunk[..count]);
                if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                    break index + 4;
                }
            };
            let head = String::from_utf8_lossy(&bytes[..header_end]);
            let mut headers = BTreeMap::new();
            for line in head.lines().skip(1) {
                if let Some((name, value)) = line.split_once(':') {
                    headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
                }
            }
            captured_for_task.lock().unwrap().push(headers);
            let reason = match reply.status {
                200 => "OK",
                304 => "Not Modified",
                500 => "Internal Server Error",
                _ => "Status",
            };
            let mut response = format!(
                "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
                reply.status,
                reason,
                reply.body.len()
            );
            if let Some(etag) = reply.etag {
                response.push_str(&format!("ETag: {etag}\r\n"));
            }
            response.push_str("\r\n");
            response.push_str(&reply.body);
            stream.write_all(response.as_bytes()).unwrap();
            stream.flush().unwrap();
        }
    });
    (format!("http://{address}"), captured, handle)
}

#[test]
fn models_dev_swr_uses_etag_conditional_get_and_dedupes_background_refreshes() {
    let first = json!({"openai": {"models": {"gpt-a": {"id": "gpt-a", "tool_call": true}}}});
    let second = json!({"openai": {"models": {"gpt-b": {"id": "gpt-b", "tool_call": true}}}});
    let (base, captured, server) = scripted_http(vec![
        json_reply(200, &first, Some("\"v1\"")),
        not_modified_reply(),
        json_reply(200, &second, Some("\"v2\"")),
        json_reply(500, &json!({"error": "down"}), None),
    ]);
    let root = tempdir().unwrap();
    let fake = Arc::new(FakeClock::new(1_700_000_000.0));
    let clock: Arc<dyn Clock> = fake.clone();
    let worker = ManualWorker::new();
    let source: Arc<dyn ModelsDevSource> =
        Arc::new(HttpModelsDevSource::new(format!("{base}/api.json")).unwrap());

    // Cold cache blocks on one unconditional fetch and commits body + ETag together.
    let loaded = models_dev::load_models_dev_swr(
        root.path(),
        Some(Arc::clone(&source)),
        &clock,
        &worker,
        false,
    );
    assert_eq!(loaded, first);
    assert_eq!(captured.lock().unwrap().len(), 1);
    assert!(!captured.lock().unwrap()[0].contains_key("if-none-match"));
    assert_eq!(
        models_dev::read_models_dev_etag(root.path()).as_deref(),
        Some("\"v1\"")
    );
    assert_eq!(worker.pending(), 0);

    // Stale read returns stale immediately, starts exactly one background worker.
    fake.advance(MODELS_DEV_CACHE_TTL_SECONDS + 5.0);
    let stale = models_dev::load_models_dev_swr(
        root.path(),
        Some(Arc::clone(&source)),
        &clock,
        &worker,
        false,
    );
    assert_eq!(stale, first);
    assert_eq!(captured.lock().unwrap().len(), 1);
    assert_eq!(worker.pending(), 1);
    assert_eq!(worker.pending_names(), ["models-dev-refresh"]);
    let _ = models_dev::load_models_dev_swr(
        root.path(),
        Some(Arc::clone(&source)),
        &clock,
        &worker,
        false,
    );
    assert_eq!(
        worker.pending(),
        1,
        "in-flight refresh is deduped per profile"
    );

    // Background conditional GET sends If-None-Match; 304 re-confirms freshness without body.
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(captured.lock().unwrap().len(), 2);
    assert_eq!(
        captured.lock().unwrap()[1]
            .get("if-none-match")
            .map(String::as_str),
        Some("\"v1\"")
    );
    assert_eq!(
        models_dev::read_models_dev_cache(root.path()),
        Some(first.clone())
    );
    assert_eq!(worker.pending(), 0);
    fake.advance(10.0);
    let fresh = models_dev::load_models_dev_swr(
        root.path(),
        Some(Arc::clone(&source)),
        &clock,
        &worker,
        false,
    );
    assert_eq!(fresh, first, "304 touched freshness marker");
    assert_eq!(worker.pending(), 0);

    // Next stale refresh gets 200 with a new body + ETag and commits both.
    fake.advance(MODELS_DEV_CACHE_TTL_SECONDS + 10.0);
    let _ = models_dev::load_models_dev_swr(
        root.path(),
        Some(Arc::clone(&source)),
        &clock,
        &worker,
        false,
    );
    assert_eq!(worker.pending(), 1);
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(captured.lock().unwrap().len(), 3);
    assert_eq!(
        captured.lock().unwrap()[2]
            .get("if-none-match")
            .map(String::as_str),
        Some("\"v1\"")
    );
    assert_eq!(
        models_dev::read_models_dev_cache(root.path()),
        Some(second.clone())
    );
    assert_eq!(
        models_dev::read_models_dev_etag(root.path()).as_deref(),
        Some("\"v2\"")
    );

    // A failed background refresh keeps the stale registry and arms the 5 min backoff.
    fake.advance(MODELS_DEV_CACHE_TTL_SECONDS + 1.0);
    let stale = models_dev::load_models_dev_swr(
        root.path(),
        Some(Arc::clone(&source)),
        &clock,
        &worker,
        false,
    );
    assert_eq!(stale, second);
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(captured.lock().unwrap().len(), 4);
    assert_eq!(
        captured.lock().unwrap()[3]
            .get("if-none-match")
            .map(String::as_str),
        Some("\"v2\"")
    );
    fake.advance(100.0);
    let backed_off = models_dev::load_models_dev_swr(
        root.path(),
        Some(Arc::clone(&source)),
        &clock,
        &worker,
        false,
    );
    assert_eq!(backed_off, second);
    assert_eq!(worker.pending(), 0, "backoff suppresses automatic refresh");
    fake.advance(MODELS_DEV_RETRY_DELAY_SECONDS);
    let _ = models_dev::load_models_dev_swr(
        root.path(),
        Some(Arc::clone(&source)),
        &clock,
        &worker,
        false,
    );
    assert_eq!(worker.pending(), 1, "refresh resumes past the retry window");
    server.join().unwrap();
    // Leave the queued task unexecuted: the temp profile is dropped with the test.
    let _ = source.identity();
}

#[test]
fn models_dev_corrupt_cache_is_quarantined_and_clears_etag_sidecar() {
    let root = tempdir().unwrap();
    std::fs::write(models_dev::models_dev_cache_path(root.path()), "{not json").unwrap();
    std::fs::write(models_dev::models_dev_etag_path(root.path()), "\"stale\"").unwrap();
    assert_eq!(models_dev::read_models_dev_cache(root.path()), None);
    assert!(!models_dev::models_dev_cache_path(root.path()).exists());
    assert!(models_dev::models_dev_corrupt_cache_path(root.path()).exists());
    assert!(!models_dev::models_dev_etag_path(root.path()).exists());

    // Empty object is rejected the same way.
    std::fs::write(models_dev::models_dev_cache_path(root.path()), "{}").unwrap();
    std::fs::write(models_dev::models_dev_etag_path(root.path()), "\"again\"").unwrap();
    assert_eq!(models_dev::read_models_dev_cache(root.path()), None);
    assert!(!models_dev::models_dev_etag_path(root.path()).exists());
}

struct SwapManifestSource {
    value: Mutex<Value>,
    calls: AtomicUsize,
    fail: AtomicBool,
}

impl CatalogManifestSource for SwapManifestSource {
    fn fetch_manifest(&self) -> Result<Value, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err("offline".to_owned());
        }
        Ok(self.value.lock().unwrap().clone())
    }

    fn identity(&self) -> String {
        "swap".to_owned()
    }
}

fn manifest(model: &str) -> Value {
    json!({"version": 1, "providers": {"nous": {"models": [{"id": model}]}}})
}

#[test]
fn manifest_swr_serves_stale_and_refreshes_off_thread_with_config_ttl() {
    let root = tempdir().unwrap();
    let fake = Arc::new(FakeClock::new(50_000.0));
    let clock: Arc<dyn Clock> = fake.clone();
    let worker = ManualWorker::new();
    let source = Arc::new(SwapManifestSource {
        value: Mutex::new(manifest("hermes-one")),
        calls: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
    });
    let source_dyn: Arc<dyn CatalogManifestSource> = source.clone();

    let loaded = catalog_manifest::load_manifest_swr(
        root.path(),
        Some(Arc::clone(&source_dyn)),
        &clock,
        &worker,
        60.0,
        false,
    );
    assert_eq!(
        catalog_manifest::manifest_provider_ids(&loaded, "nous"),
        ["hermes-one"]
    );
    assert_eq!(source.calls.load(Ordering::SeqCst), 1);

    fake.advance(61.0);
    let stale = catalog_manifest::load_manifest_swr(
        root.path(),
        Some(Arc::clone(&source_dyn)),
        &clock,
        &worker,
        60.0,
        false,
    );
    assert_eq!(
        catalog_manifest::manifest_provider_ids(&stale, "nous"),
        ["hermes-one"]
    );
    assert_eq!(worker.pending_names(), ["model-catalog-swr"]);
    let _ = catalog_manifest::load_manifest_swr(
        root.path(),
        Some(Arc::clone(&source_dyn)),
        &clock,
        &worker,
        60.0,
        false,
    );
    assert_eq!(
        worker.pending(),
        1,
        "manifest refresh deduped per cache file"
    );
    *source.value.lock().unwrap() = manifest("hermes-two");
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);
    let refreshed = catalog_manifest::load_manifest_swr(
        root.path(),
        Some(Arc::clone(&source_dyn)),
        &clock,
        &worker,
        60.0,
        false,
    );
    assert_eq!(
        catalog_manifest::manifest_provider_ids(&refreshed, "nous"),
        ["hermes-two"]
    );

    // Failed background refresh keeps stale and backs off.
    source.fail.store(true, Ordering::SeqCst);
    fake.advance(61.0);
    let stale = catalog_manifest::load_manifest_swr(
        root.path(),
        Some(Arc::clone(&source_dyn)),
        &clock,
        &worker,
        60.0,
        false,
    );
    assert_eq!(
        catalog_manifest::manifest_provider_ids(&stale, "nous"),
        ["hermes-two"]
    );
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(source.calls.load(Ordering::SeqCst), 3);
    fake.advance(100.0);
    let _ = catalog_manifest::load_manifest_swr(
        root.path(),
        Some(Arc::clone(&source_dyn)),
        &clock,
        &worker,
        60.0,
        false,
    );
    assert_eq!(worker.pending(), 0);

    // Config TTL: ttl_minutes wins, legacy ttl_hours used only when minutes is default.
    assert_eq!(
        catalog_manifest::manifest_ttl_seconds(&json!({"model_catalog": {"ttl_minutes": 5}})),
        300.0
    );
    assert_eq!(
        catalog_manifest::manifest_ttl_seconds(&json!({"model_catalog": {"ttl_hours": 2}})),
        7200.0
    );
    assert_eq!(
        catalog_manifest::manifest_ttl_seconds(
            &json!({"model_catalog": {"ttl_minutes": 20, "ttl_hours": 1}})
        ),
        3600.0
    );
    // Default remote URL stays cache-only on read paths.
    let quiet = FixtureManifestSource::new(manifest("remote"));
    assert_eq!(quiet.fetch_manifest().unwrap()["version"], 1);
    let config = json!({"model_catalog": {"enabled": true, "url": DEFAULT_CATALOG_URL}});
    let _ = catalog_manifest::load_manifest_from_config_swr_default(root.path(), &config, false);
    assert_eq!(worker.pending(), 0);
}

#[derive(Default)]
struct FakePricingSource {
    calls: AtomicUsize,
    fail: AtomicBool,
}

#[async_trait]
impl PricingJsonSource for FakePricingSource {
    async fn get_json(
        &self,
        _url: &str,
        _headers: &[(String, String)],
        _timeout_seconds: f64,
    ) -> Result<Value, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err("offline".to_owned());
        }
        Ok(json!({
            "data": [{
                "id": "vendor/model",
                "pricing": {"prompt": "0.000001", "completion": "0.000003"}
            }]
        }))
    }
}

#[test]
fn pricing_prewarm_dedupes_in_flight_scopes_and_runs_daily_forced_refresh() {
    let fake = Arc::new(FakeClock::new(100_000.0));
    let clock: Arc<dyn Clock> = fake.clone();
    let worker = ManualWorker::new();
    let source = Arc::new(FakePricingSource::default());
    let cache = Arc::new(PricingCache::new());
    let prewarmer = Arc::new(PricingPrewarmer::new(
        cache,
        source.clone(),
        clock.clone(),
        Arc::new(worker.clone()),
    ));
    let target =
        PricingPrewarmTarget::new("openrouter", "https://openrouter.example/api", "secret-key");
    assert!(!format!("{target:?}").contains("secret-key"));

    // Non-blocking prewarm queues one worker; duplicate in-flight call reuses it.
    assert!(prewarmer.prewarm_async("profile-a", std::slice::from_ref(&target), false));
    assert_eq!(worker.pending_names(), ["hermes-picker-pricing-prewarm"]);
    assert_eq!(source.calls.load(Ordering::SeqCst), 0);
    assert!(prewarmer.prewarm_async("profile-a", std::slice::from_ref(&target), false));
    assert_eq!(worker.pending(), 1);
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(source.calls.load(Ordering::SeqCst), 1);
    assert!(prewarmer.cached(&target).contains_key("vendor/model"));
    assert_eq!(worker.pending(), 0);

    // Warm cache makes the next prewarm a cache hit (no fetch).
    assert!(prewarmer.prewarm_async("profile-a", std::slice::from_ref(&target), false));
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(source.calls.load(Ordering::SeqCst), 1);

    // Endpoint rotation has a distinct scope and starts a new worker while another is live.
    let other = PricingPrewarmTarget::new("openrouter", "https://other.example/api", "secret-key");
    assert!(prewarmer.prewarm_async("profile-a", std::slice::from_ref(&other), false));
    assert_eq!(worker.pending(), 1);
    assert!(prewarmer.prewarm_async("profile-a", std::slice::from_ref(&target), false));
    assert_eq!(worker.pending(), 2);
    assert_eq!(worker.run_pending(), 2);
    assert_eq!(source.calls.load(Ordering::SeqCst), 2);

    // Daily schedule: first due call forces refresh, next calls inside 24 h are no-ops.
    let daily_clock = Arc::new(FakeClock::new(200_000.0));
    let daily_clock_dyn: Arc<dyn Clock> = daily_clock.clone();
    let daily_worker = ManualWorker::new();
    let daily_source = Arc::new(FakePricingSource::default());
    let daily = Arc::new(PricingPrewarmer::new(
        Arc::new(PricingCache::new()),
        daily_source.clone(),
        daily_clock_dyn,
        Arc::new(daily_worker.clone()),
    ));
    assert!(daily.maybe_daily_prewarm("profile-a", std::slice::from_ref(&target)));
    assert_eq!(daily_worker.pending(), 1);
    assert_eq!(daily_worker.run_pending(), 1);
    assert_eq!(daily_source.calls.load(Ordering::SeqCst), 1);
    assert!(!daily.maybe_daily_prewarm("profile-a", std::slice::from_ref(&target)));
    assert_eq!(daily_worker.pending(), 0);
    daily_clock.advance(DAILY_PRICING_REFRESH_SECONDS - 60.0);
    assert!(!daily.maybe_daily_prewarm("profile-a", std::slice::from_ref(&target)));
    daily_clock.advance(120.0);
    assert!(daily.maybe_daily_prewarm("profile-a", std::slice::from_ref(&target)));
    assert_eq!(daily_worker.run_pending(), 1);
    assert_eq!(
        daily_source.calls.load(Ordering::SeqCst),
        2,
        "daily refresh forces a fetch even when the cache is warm"
    );

    // Failure is cached as an empty catalog and retried after the failure TTL.
    let fail_source = Arc::new(FakePricingSource::default());
    fail_source.fail.store(true, Ordering::SeqCst);
    let fail_worker = ManualWorker::new();
    let fail_prewarmer = Arc::new(PricingPrewarmer::new(
        Arc::new(PricingCache::new()),
        fail_source.clone(),
        clock,
        Arc::new(fail_worker.clone()),
    ));
    assert!(fail_prewarmer.prewarm_async("profile-b", std::slice::from_ref(&target), false));
    assert_eq!(fail_worker.run_pending(), 1);
    assert_eq!(fail_source.calls.load(Ordering::SeqCst), 1);
    assert!(fail_prewarmer.cached(&target).is_empty());
    assert!(fail_prewarmer.prewarm_async("profile-b", std::slice::from_ref(&target), false));
    assert_eq!(fail_worker.run_pending(), 1);
    assert_eq!(fail_source.calls.load(Ordering::SeqCst), 1);
    fake.advance(200.0);
    assert!(fail_prewarmer.prewarm_async("profile-b", std::slice::from_ref(&target), false));
    assert_eq!(fail_worker.run_pending(), 1);
    assert_eq!(fail_source.calls.load(Ordering::SeqCst), 2);
}

struct FakeUsageFetcher {
    calls: Mutex<Vec<UsageWarmRequest>>,
    used: Mutex<f64>,
    fail: AtomicBool,
}

impl FakeUsageFetcher {
    fn new(used: f64) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            used: Mutex::new(used),
            fail: AtomicBool::new(false),
        }
    }
}

impl UsageFetcher for FakeUsageFetcher {
    fn fetch(&self, request: &UsageWarmRequest, now: f64) -> Result<Option<UsageSnapshot>, String> {
        self.calls.lock().unwrap().push(request.clone());
        if self.fail.load(Ordering::SeqCst) {
            return Err("offline".to_owned());
        }
        let used = *self.used.lock().unwrap();
        let mut snapshot = UsageSnapshot {
            provider: request.provider.clone(),
            source: "test".to_owned(),
            title: "Account limits".to_owned(),
            plan: None,
            fetched_at: Some(now),
            windows: vec![UsageWindow {
                label: "Session".to_owned(),
                used_percent: Some(used),
                resets_at: None,
                scope: "account".to_owned(),
                detail: None,
            }],
            details: Vec::new(),
            unavailable_reason: None,
            identity: request.identity_id.clone(),
            plan_usage: None,
        };
        if let Some(identity) = request.identity_id.clone() {
            snapshot.identity = Some(identity);
        }
        Ok(Some(snapshot))
    }
}

#[test]
fn usage_warmer_persists_provider_and_account_slots_with_throttle_and_fake_clock() {
    let root = tempdir().unwrap();
    let fake = Arc::new(FakeClock::new(10_000.0));
    let clock: Arc<dyn Clock> = fake.clone();
    let worker = ManualWorker::new();
    let fetcher = Arc::new(FakeUsageFetcher::new(42.0));
    let fetcher_dyn: Arc<dyn UsageFetcher> = fetcher.clone();
    let warmer = Arc::new(UsageWarmer::new(
        root.path(),
        fetcher_dyn,
        clock,
        Arc::new(worker.clone()),
    ));

    // Provider-wide refresh is background, deduped within 120 s, and lands in the disk cache.
    assert_eq!(
        warmer.refresh_providers_async(&["openrouter".to_owned(), "openrouter".to_owned()]),
        1
    );
    assert_eq!(worker.pending(), 1);
    assert!(fetcher.calls.lock().unwrap().is_empty());
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(fetcher.calls.lock().unwrap().len(), 1);
    let cache = load_usage_cache(root.path());
    let snapshot = cache.provider("openrouter").unwrap();
    assert_eq!(snapshot.windows[0].used_percent, Some(42.0));
    assert_eq!(snapshot.fetched_at, Some(10_000.0));
    assert_eq!(
        warmer.cached_provider("openrouter").unwrap().windows[0].used_percent,
        Some(42.0)
    );
    assert_eq!(
        warmer.refresh_providers_async(&["openrouter".to_owned()]),
        0
    );
    assert_eq!(worker.pending(), 0);

    // After the refresh interval the snapshot is updated.
    *fetcher.used.lock().unwrap() = 77.0;
    fake.advance(USAGE_REFRESH_AFTER_SECONDS + 1.0);
    assert_eq!(
        warmer.refresh_providers_async(&["openrouter".to_owned()]),
        1
    );
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(fetcher.calls.lock().unwrap().len(), 2);
    let snapshot = load_usage_cache(root.path())
        .provider("openrouter")
        .cloned()
        .unwrap();
    assert_eq!(snapshot.windows[0].used_percent, Some(77.0));
    assert_eq!(snapshot.fetched_at, Some(10_121.0));

    // Failed fetch counts as a try, keeps the previous snapshot, and retries after 120 s.
    fetcher.fail.store(true, Ordering::SeqCst);
    fake.advance(USAGE_REFRESH_AFTER_SECONDS + 1.0);
    assert_eq!(
        warmer.refresh_providers_async(&["openrouter".to_owned()]),
        1
    );
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(fetcher.calls.lock().unwrap().len(), 3);
    assert_eq!(
        load_usage_cache(root.path())
            .provider("openrouter")
            .unwrap()
            .windows[0]
            .used_percent,
        Some(77.0)
    );
    assert_eq!(
        warmer.refresh_providers_async(&["openrouter".to_owned()]),
        0
    );
    fetcher.fail.store(false, Ordering::SeqCst);

    // Per-credential entries: one worker, read-only fetches, account slot only (no provider gauge).
    let req_one = UsageWarmRequest::entry(
        "openai-codex",
        "codex:acct-1:user-1",
        Some("http://127.0.0.1:9/backend-api/codex".to_owned()),
        "tok-secret-1",
    );
    let req_two =
        UsageWarmRequest::entry("openai-codex", "codex:acct-2:user-2", None, "tok-secret-2");
    assert!(!format!("{req_one:?}").contains("tok-secret-1"));
    *fetcher.used.lock().unwrap() = 66.0;
    assert!(warmer.refresh_entries_async(&[req_one.clone(), req_two.clone()]));
    assert_eq!(worker.pending(), 1);
    assert_eq!(worker.run_pending(), 1);
    let calls = fetcher.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 5);
    assert!(calls[3].read_only && calls[4].read_only);
    let cache = load_usage_cache(root.path());
    assert!(cache.provider("openai-codex").is_none());
    assert_eq!(
        cache
            .account("openai-codex", "codex:acct-1:user-1")
            .unwrap()
            .windows[0]
            .used_percent,
        Some(66.0)
    );
    assert_eq!(
        cache
            .account("openai-codex", "codex:acct-2:user-2")
            .unwrap()
            .windows[0]
            .used_percent,
        Some(66.0)
    );
    assert!(!warmer.refresh_entries_async(std::slice::from_ref(&req_one)));

    // Missing api_key entries are skipped without starting a worker.
    fake.advance(USAGE_REFRESH_AFTER_SECONDS + 1.0);
    let keyless = UsageWarmRequest {
        provider: "openai-codex".to_owned(),
        identity_id: Some("codex:acct-3:user-3".to_owned()),
        base_url: None,
        api_key: None,
        read_only: true,
    };
    assert!(!warmer.refresh_entries_async(&[keyless]));
    assert_eq!(worker.pending(), 0);

    // Pooled request builder emits per-account read-only requests and keeps single pools legacy.
    std::fs::write(
        root.path().join("auth.json"),
        json!({
            "version": 1,
            "credential_pool": {
                "openrouter": [
                    {"id": "c1", "label": "one", "auth_type": "api_key", "priority": 0, "source": "manual", "access_token": "tok-a"},
                    {"id": "c2", "label": "two", "auth_type": "api_key", "priority": 1, "source": "manual", "access_token": "tok-b"}
                ],
                "anthropic": [
                    {"id": "a1", "label": "only", "auth_type": "oauth", "priority": 0, "source": "manual", "access_token": "sk-ant-oat-1"}
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    let (providers, requests) = pooled_usage_requests(root.path());
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| {
        request.provider == "openrouter"
            && request.read_only
            && request
                .identity_id
                .as_deref()
                .is_some_and(|id| id.starts_with("fp:"))
    }));
    assert!(providers.contains(&"openrouter".to_owned()));
    assert!(providers.contains(&"anthropic".to_owned()));
    let cache_text = std::fs::read_to_string(usage_windows::usage_cache_path(root.path())).unwrap();
    assert!(!cache_text.contains("tok-secret-1"));
}

type HookCall = (String, Option<String>, Option<String>);

struct FakePluginUsageHooks {
    calls: Mutex<Vec<HookCall>>,
    fail: AtomicBool,
}

#[async_trait]
impl AccountUsageHookRunner for FakePluginUsageHooks {
    async fn fetch_account_usage(
        &self,
        provider: &str,
        base_url: Option<&str>,
        api_key: Option<&str>,
    ) -> Result<Vec<Value>, String> {
        self.calls.lock().unwrap().push((
            provider.to_owned(),
            base_url.map(str::to_owned),
            api_key.map(str::to_owned),
        ));
        if self.fail.load(Ordering::SeqCst) {
            return Err("RuntimeError: opaque-secret-marker".to_owned());
        }
        Ok(vec![json!({
            "provider": provider,
            "source": "plugin_usage_api",
            "title": "Plugin limits",
            "plan": "Pro",
            "windows": [{"label": "Weekly", "used_percent": 42.0, "scope": "account"}],
            "details": ["Plugin detail"]
        })])
    }
}

struct PluginProfileCleanup(&'static str);

impl Drop for PluginProfileCleanup {
    fn drop(&mut self) {
        unregister_plugin_profiles(self.0);
    }
}

#[test]
fn usage_warmer_falls_back_to_plugin_usage_hook_and_keeps_builtin_precedence() {
    const OWNER: &str = "usage-warmer-plugin-owner";
    let _cleanup = PluginProfileCleanup(OWNER);
    unregister_plugin_profiles(OWNER);
    register_plugin_profiles(
        OWNER,
        vec![PluginProviderProfile {
            owner: OWNER.to_owned(),
            name: "plugusage".to_owned(),
            base_url: "https://plugin.test/v1".to_owned(),
            key_env: Some("PLUG_USAGE_KEY".to_owned()),
            aliases: Vec::new(),
            api_mode: None,
            display_name: None,
            model: None,
        }],
    )
    .unwrap();
    assert!(has_account_usage("plugusage"));
    assert!(has_account_usage("openrouter"));
    assert!(!has_account_usage("not-a-provider"));

    let root = tempdir().unwrap();
    std::fs::write(root.path().join(".env"), "PLUG_USAGE_KEY=plugin-hook-key\n").unwrap();
    let fake = Arc::new(FakeClock::new(20_000.0));
    let clock: Arc<dyn Clock> = fake.clone();
    let worker = ManualWorker::new();
    let primary = Arc::new(FakeUsageFetcher::new(11.0));
    let primary_dyn: Arc<dyn UsageFetcher> = primary.clone();
    let hooks = Arc::new(FakePluginUsageHooks {
        calls: Mutex::new(Vec::new()),
        fail: AtomicBool::new(false),
    });
    let hook_fetcher: Arc<dyn UsageFetcher> =
        Arc::new(HookUsageFetcher::new(root.path(), hooks.clone()));
    let warmer = Arc::new(
        UsageWarmer::new(root.path(), primary_dyn, clock, Arc::new(worker.clone()))
            .with_hook_fetcher(hook_fetcher),
    );

    assert_eq!(
        warmer.refresh_providers_async(&["openrouter".to_owned(), "plugusage".to_owned()]),
        2
    );
    assert_eq!(worker.run_pending(), 2);
    let primary_calls: Vec<String> = primary
        .calls
        .lock()
        .unwrap()
        .iter()
        .map(|request| request.provider.clone())
        .collect();
    assert_eq!(primary_calls, ["openrouter"]);
    let hook_calls = hooks.calls.lock().unwrap().clone();
    assert_eq!(
        hook_calls,
        [(
            "plugusage".to_owned(),
            Some("https://plugin.test/v1".to_owned()),
            Some("plugin-hook-key".to_owned())
        )]
    );
    let cache = load_usage_cache(root.path());
    assert_eq!(
        cache.provider("openrouter").unwrap().windows[0].used_percent,
        Some(11.0)
    );
    let plugin = cache.provider("plugusage").unwrap();
    assert_eq!(plugin.source, "plugin_usage_api");
    assert_eq!(plugin.plan.as_deref(), Some("Pro"));
    assert_eq!(plugin.windows[0].used_percent, Some(42.0));
    assert_eq!(plugin.fetched_at, Some(20_000.0));

    // Hook failure counts as a try, keeps the previous snapshot, never stores an error payload.
    hooks.fail.store(true, Ordering::SeqCst);
    fake.advance(USAGE_REFRESH_AFTER_SECONDS + 1.0);
    assert_eq!(warmer.refresh_providers_async(&["plugusage".to_owned()]), 1);
    assert_eq!(worker.run_pending(), 1);
    assert_eq!(hooks.calls.lock().unwrap().len(), 2);
    assert_eq!(
        load_usage_cache(root.path())
            .provider("plugusage")
            .unwrap()
            .windows[0]
            .used_percent,
        Some(42.0)
    );
    assert_eq!(warmer.refresh_providers_async(&["plugusage".to_owned()]), 0);
    let cache_text = std::fs::read_to_string(usage_windows::usage_cache_path(root.path())).unwrap();
    assert!(!cache_text.contains("opaque-secret-marker"));
}

type SeenRequests = Mutex<Vec<(String, Vec<(String, String)>)>>;

struct FakeUsageJsonSource {
    responses: BTreeMap<String, Value>,
    seen: SeenRequests,
}

impl UsageJsonSource for FakeUsageJsonSource {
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

#[test]
fn builtin_usage_fetcher_parses_all_three_providers_through_injected_json_source() {
    use base64::Engine;
    let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#);
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        r#"{"sub":"user-1","https://api.openai.com/auth":{"chatgpt_account_id":"acct-1"}}"#,
    );
    let jwt = format!("{header}.{payload}.sig");
    let mut responses = BTreeMap::new();
    responses.insert(
        "https://openrouter.test/api/v1/credits".to_owned(),
        json!({"data": {"total_credits": 100.0, "total_usage": 37.5}}),
    );
    responses.insert(
        "https://openrouter.test/api/v1/key".to_owned(),
        json!({"data": {
            "limit": 50.0, "limit_remaining": 12.5, "limit_reset": "monthly",
            "usage": 20.0, "usage_daily": 3.0, "usage_weekly": 10.0, "usage_monthly": 20.0
        }}),
    );
    responses.insert(
        "https://chatgpt.com/backend-api/wham/usage".to_owned(),
        json!({
            "plan_type": "pro_lite",
            "rate_limit": {
                "primary_window": {"used_percent": 12.5, "reset_at": 1_900_000_000_i64, "limit_window_seconds": 604800},
                "secondary_window": {"used_percent": 80}
            },
            "rate_limit_reset_credits": {"available_count": 2},
            "credits": {"has_credits": true, "balance": 4.5}
        }),
    );
    responses.insert(
        "https://api.anthropic.com/api/oauth/usage".to_owned(),
        json!({
            "five_hour": {"utilization": 0.3, "resets_at": "2026-10-05T12:00:00Z"},
            "seven_day": {"utilization": 0.2, "resets_at": "2026-10-08T12:00:00Z"},
            "seven_day_opus": {"utilization": 1.0, "resets_at": "2026-10-09T12:00:00Z"},
            "seven_day_sonnet": {"utilization": 0.4, "resets_at": "2026-10-09T12:00:00Z"},
            "extra_usage": {"is_enabled": true, "used_credits": 1.5, "monthly_limit": 10.0, "currency": "USD"}
        }),
    );
    let source = Arc::new(FakeUsageJsonSource {
        responses,
        seen: Mutex::new(Vec::new()),
    });
    let root = tempdir().unwrap();
    let fetcher = BuiltinUsageFetcher::new(root.path(), source.clone());

    let openrouter = fetcher
        .fetch(
            &UsageWarmRequest {
                provider: "openrouter".to_owned(),
                identity_id: None,
                base_url: Some("https://openrouter.test/api/v1".to_owned()),
                api_key: Some("sk-test".to_owned()),
                read_only: false,
            },
            1_000.0,
        )
        .unwrap()
        .unwrap();
    assert_eq!(openrouter.provider, "openrouter");
    assert_eq!(openrouter.source, "credits_api");
    assert_eq!(openrouter.windows[0].label, "API key quota");
    assert_eq!(openrouter.windows[0].used_percent, Some(75.0));
    assert!(
        openrouter.details[0].contains("Credits balance: $62.50"),
        "{:?}",
        openrouter.details
    );
    assert!(
        openrouter.details[1].contains("API key usage: $20.00 total"),
        "{:?}",
        openrouter.details
    );
    let seen = source.seen.lock().unwrap().clone();
    assert_eq!(seen[0].0, "https://openrouter.test/api/v1/credits");
    assert_eq!(seen[1].0, "https://openrouter.test/api/v1/key");
    assert!(
        seen[0]
            .1
            .iter()
            .any(|(name, value)| name == "Authorization" && value == "Bearer sk-test")
    );

    let codex = fetcher
        .fetch(
            &UsageWarmRequest {
                provider: "openai-codex".to_owned(),
                identity_id: None,
                base_url: None,
                api_key: Some(jwt.clone()),
                read_only: false,
            },
            1_000.0,
        )
        .unwrap()
        .unwrap();
    assert_eq!(codex.plan.as_deref(), Some("Pro Lite"));
    assert_eq!(codex.identity.as_deref(), Some("codex:acct-1:user-1"));
    let labels: Vec<&str> = codex.windows.iter().map(|w| w.label.as_str()).collect();
    assert_eq!(labels, ["Weekly", "Weekly"]);
    assert_eq!(codex.windows[0].used_percent, Some(12.5));
    assert_eq!(
        codex.windows[0].resets_at.as_deref(),
        Some("2030-03-17T17:46:40+00:00")
    );
    assert!(
        codex
            .details
            .iter()
            .any(|line| line.contains("2 resets banked"))
    );
    assert!(
        codex
            .details
            .iter()
            .any(|line| line == "Credits balance: $4.50")
    );

    let anthropic = fetcher
        .fetch(
            &UsageWarmRequest {
                provider: "anthropic".to_owned(),
                identity_id: None,
                base_url: None,
                api_key: Some("sk-ant-oat01-test".to_owned()),
                read_only: false,
            },
            1_000.0,
        )
        .unwrap()
        .unwrap();
    let scopes: BTreeMap<&str, &str> = anthropic
        .windows
        .iter()
        .map(|window| (window.label.as_str(), window.scope.as_str()))
        .collect();
    assert_eq!(scopes["Current session"], "account");
    assert_eq!(scopes["Opus week"], "model");
    assert_eq!(scopes["Sonnet week"], "model");
    assert_eq!(anthropic.windows[0].used_percent, Some(30.0));
    assert_eq!(anthropic.windows[2].used_percent, Some(100.0));
    assert!(
        anthropic
            .details
            .iter()
            .any(|line| line.contains("Extra usage: 1.50 / 10.00 USD"))
    );

    // API keys get the upstream unavailable block (no windows) rather than hitting the API.
    let unavailable = fetcher
        .fetch(
            &UsageWarmRequest {
                provider: "anthropic".to_owned(),
                identity_id: None,
                base_url: None,
                api_key: Some("sk-ant-api03-x".to_owned()),
                read_only: false,
            },
            1_000.0,
        )
        .unwrap()
        .unwrap();
    assert!(unavailable.windows.is_empty());
    assert!(
        unavailable
            .unavailable_reason
            .as_deref()
            .unwrap()
            .contains("OAuth")
    );
    // Unsupported provider / missing credential returns None.
    assert!(
        fetcher
            .fetch(&UsageWarmRequest::provider("zai"), 1_000.0)
            .unwrap()
            .is_none()
    );
    assert!(
        fetcher
            .fetch(&UsageWarmRequest::provider("openrouter"), 1_000.0)
            .unwrap()
            .is_none()
    );

    // Pure parser helpers stay usable without HTTP.
    let parsed = parse_openrouter_usage_payload(
        &json!({"data": {"total_credits": 10.0, "total_usage": 2.0}}),
        &json!({"data": {"usage": 1.0}}),
        5.0,
    );
    assert_eq!(parsed.fetched_at, Some(5.0));
    assert!(parsed.windows.is_empty());
    let parsed = parse_codex_usage_payload(&json!({"rate_limit": {}}), 5.0);
    assert_eq!(parsed.provider, "openai-codex");
    let parsed = parse_anthropic_usage_payload(&json!({"five_hour": {"utilization": 0.5}}), 5.0);
    assert_eq!(parsed.windows[0].used_percent, Some(50.0));

    // HTTP source refuses non-loopback plain HTTP.
    let source = HttpUsageJsonSource;
    assert!(
        source
            .get_json("http://example.test/usage", &[], 1.0)
            .is_err()
    );
    let result = source.get_json(&format!("http://{}/usage", free_loopback_addr()), &[], 0.2);
    assert!(result.is_err());
}

fn free_loopback_addr() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    drop(listener);
    address
}

#[test]
fn provider_model_cache_updates_preserve_unrelated_rows() {
    use hermes_providers::live_catalog::{
        self, CatalogCacheEntry, clear_provider_models_cache, load_provider_cache,
        store_cache_entry,
    };
    let root = tempdir().unwrap();
    store_cache_entry(
        root.path(),
        "deepseek",
        CatalogCacheEntry {
            fp: "fp-d".to_owned(),
            at: 10.0,
            models: vec!["deepseek-chat".to_owned()],
            fallback: false,
        },
    );
    store_cache_entry(
        root.path(),
        "openrouter",
        CatalogCacheEntry {
            fp: "fp-o".to_owned(),
            at: 20.0,
            models: vec!["vendor/model".to_owned()],
            fallback: true,
        },
    );
    let cache = load_provider_cache(root.path());
    assert_eq!(cache.len(), 2);
    assert_eq!(cache["deepseek"].models, ["deepseek-chat"]);
    assert_eq!(cache["openrouter"].models, ["vendor/model"]);
    clear_provider_models_cache(root.path(), Some("deepseek"));
    let cache = load_provider_cache(root.path());
    assert!(!cache.contains_key("deepseek"));
    assert!(cache.contains_key("openrouter"));
    assert!(live_catalog::provider_cache_path(root.path()).exists());
}

#[test]
fn refresh_configured_catalogs_refreshes_local_mirrors_only() {
    let root = tempdir().unwrap();
    let profile = root.path().join("profile");
    std::fs::create_dir_all(&profile).unwrap();
    let manifest_path = root.path().join("manifest.json");
    let registry_path = root.path().join("registry.json");
    std::fs::write(&manifest_path, manifest("hermes-local").to_string()).unwrap();
    let registry =
        json!({"openai": {"models": {"local-model": {"id": "local-model", "tool_call": true}}}});
    std::fs::write(&registry_path, registry.to_string()).unwrap();
    let config = json!({
        "model_catalog": {"enabled": true, "url": manifest_path.to_string_lossy()},
        "models_dev": {"url": registry_path.to_string_lossy()}
    });
    assert!(catalog_manifest::refresh_configured_catalogs(
        &profile, &config
    ));
    let cached_manifest =
        catalog_manifest::load_manifest_from_config(&profile, &config, 1_000.0, false);
    assert_eq!(
        catalog_manifest::manifest_provider_ids(&cached_manifest, "nous"),
        ["hermes-local"]
    );
    let cached_registry =
        models_dev::load_models_dev_from_config(&profile, &config, 1_000.0, false);
    assert!(cached_registry.get("openai").is_some());

    // Unset URLs keep both read paths cache-only (no implicit remote dial).
    let default_config = json!({});
    assert!(!catalog_manifest::refresh_configured_catalogs(
        &root.path().join("empty-profile"),
        &default_config
    ));
}

#[test]
fn cache_writers_serialize_on_cross_process_lock_files() {
    use hermes_providers::live_catalog::{
        self, CatalogCacheEntry, load_provider_cache, store_cache_entry,
    };
    let root = tempdir().unwrap();
    let workers: Vec<_> = ["deepseek", "openrouter", "nous", "groq"]
        .into_iter()
        .map(|provider| {
            let path = root.path().to_path_buf();
            std::thread::spawn(move || {
                store_cache_entry(
                    &path,
                    provider,
                    CatalogCacheEntry {
                        fp: format!("fp-{provider}"),
                        at: 10.0,
                        models: vec![format!("{provider}-model")],
                        fallback: false,
                    },
                );
            })
        })
        .collect();
    for worker in workers {
        worker.join().unwrap();
    }
    let cache = load_provider_cache(root.path());
    assert_eq!(cache.len(), 4);
    let cache_path = live_catalog::provider_cache_path(root.path());
    let cache_lock = hermes_providers::auth_store::store_lock_path(&cache_path);
    assert!(cache_lock.exists(), "{}", cache_lock.display());

    let registry =
        json!({"openai": {"models": {"local-model": {"id": "local-model", "tool_call": true}}}});
    assert!(hermes_providers::models_dev::write_models_dev_cache(
        root.path(),
        &registry
    ));
    assert!(hermes_providers::models_dev::write_models_dev_etag(
        root.path(),
        "\"etag-1\""
    ));
    let models_lock = hermes_providers::auth_store::store_lock_path(
        &hermes_providers::models_dev::models_dev_cache_path(root.path()),
    );
    assert!(models_lock.exists(), "{}", models_lock.display());
    assert_eq!(
        hermes_providers::models_dev::read_models_dev_etag(root.path()).as_deref(),
        Some("\"etag-1\"")
    );
}
