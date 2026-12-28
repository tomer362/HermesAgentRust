//! Remote model-catalog manifest cache/fetch (`hermes_cli/model_catalog.py`).
//!
//! The manifest is the curated OpenRouter/Nous model list plus optional descriptions. This
//! module adds the bounded fetch/cache lifecycle over the manifest cache primitives in
//! [`crate::live_catalog`]: injectable fixture/local-file/HTTP sources, TTL freshness, stale
//! fallback and failure backoff. Default remote URLs are never dialed implicitly by read paths
//! or tests; callers supply a source explicitly or configure a non-default `model_catalog.url`.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use hermes_runtime::clock::Clock;
use serde_json::Value;

use crate::background::{BackgroundWorker, ThreadWorker};
use crate::live_catalog::{
    CATALOG_MANIFEST_TTL_SECONDS, manifest_cache_path, read_manifest_cache, validate_manifest,
    write_manifest_cache,
};

/// Default manifest URL (`DEFAULT_CATALOG_URL`).
pub const DEFAULT_CATALOG_URL: &str =
    "https://hermes-agent.nousresearch.com/docs/api/model-catalog.json";
/// Raw-GitHub fallback URL (`DEFAULT_CATALOG_FALLBACK_URLS`).
pub const DEFAULT_CATALOG_FALLBACK_URLS: &[&str] = &[
    "https://raw.githubusercontent.com/NousResearch/hermes-agent/main/website/static/api/model-catalog.json",
];
/// Failed fetch retry window (`FETCH_RETRY_DELAY_SECONDS`).
pub const FETCH_RETRY_DELAY_SECONDS: f64 = 300.0;
pub const DEFAULT_FETCH_TIMEOUT_SECONDS: f64 = 8.0;
const MAX_MANIFEST_DOWNLOAD_BYTES: u64 = 8 * 1024 * 1024;

/// Injectable manifest source.
pub trait CatalogManifestSource: Send + Sync {
    fn fetch_manifest(&self) -> Result<Value, String>;
    fn identity(&self) -> String;
}

/// Deterministic in-memory fixture source.
#[derive(Clone, Debug)]
pub struct FixtureManifestSource {
    manifest: Value,
}

impl FixtureManifestSource {
    pub fn new(manifest: Value) -> Self {
        Self { manifest }
    }
}

impl CatalogManifestSource for FixtureManifestSource {
    fn fetch_manifest(&self) -> Result<Value, String> {
        Ok(self.manifest.clone())
    }

    fn identity(&self) -> String {
        "fixture".to_owned()
    }
}

/// Local JSON file manifest source.
#[derive(Clone, Debug)]
pub struct LocalFileManifestSource {
    path: std::path::PathBuf,
}

impl LocalFileManifestSource {
    pub fn new(path: impl Into<std::path::PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl CatalogManifestSource for LocalFileManifestSource {
    fn fetch_manifest(&self) -> Result<Value, String> {
        let text = std::fs::read_to_string(&self.path)
            .map_err(|error| format!("could not read catalog manifest: {error}"))?;
        serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .map_err(|error| format!("catalog manifest was not JSON: {error}"))
    }

    fn identity(&self) -> String {
        format!("file:{}", self.path.display())
    }
}

/// Blocking HTTP manifest source (HTTPS or loopback HTTP, no redirects).
#[derive(Clone, Debug)]
pub struct HttpManifestSource {
    url: String,
    timeout_seconds: f64,
}

impl HttpManifestSource {
    pub fn new(url: impl Into<String>) -> Result<Self, String> {
        let url = url.into();
        validate_url(&url)?;
        Ok(Self {
            url,
            timeout_seconds: DEFAULT_FETCH_TIMEOUT_SECONDS,
        })
    }

    pub fn with_timeout(mut self, seconds: f64) -> Self {
        if seconds.is_finite() && seconds > 0.0 {
            self.timeout_seconds = seconds;
        }
        self
    }
}

fn validate_url(url: &str) -> Result<(), String> {
    let parsed = reqwest::Url::parse(url.trim()).map_err(|_| "invalid catalog URL".to_owned())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("catalog URL must not embed credentials".to_owned());
    }
    let host = parsed.host_str().unwrap_or("");
    if parsed.scheme() == "https"
        || (parsed.scheme() == "http"
            && (host == "localhost"
                || host
                    .trim_matches(['[', ']'])
                    .parse::<std::net::IpAddr>()
                    .is_ok_and(|address| address.is_loopback())))
    {
        return Ok(());
    }
    Err("catalog URL must use https (or loopback http)".to_owned())
}

impl CatalogManifestSource for HttpManifestSource {
    fn fetch_manifest(&self) -> Result<Value, String> {
        validate_url(&self.url)?;
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs_f64(self.timeout_seconds))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| format!("catalog client error: {error}"))?;
        let response = client
            .get(&self.url)
            .header("Accept", "application/json")
            .header(
                "User-Agent",
                format!("hermes-cli/{}", env!("CARGO_PKG_VERSION")),
            )
            .send()
            .map_err(|error| format!("catalog fetch failed: {error}"))?;
        if !response.status().is_success() {
            return Err(format!(
                "catalog fetch returned HTTP {}",
                response.status().as_u16()
            ));
        }
        if response
            .content_length()
            .is_some_and(|length| length > MAX_MANIFEST_DOWNLOAD_BYTES)
        {
            return Err("catalog manifest is too large".to_owned());
        }
        let bytes = response
            .bytes()
            .map_err(|error| format!("catalog body read failed: {error}"))?;
        if bytes.len() as u64 > MAX_MANIFEST_DOWNLOAD_BYTES {
            return Err("catalog manifest is too large".to_owned());
        }
        serde_json::from_slice(&bytes)
            .map_err(|error| format!("catalog manifest was not JSON: {error}"))
    }

    fn identity(&self) -> String {
        format!("url:{}", self.url)
    }
}

/// Build a source from a configured URL: http(s) → HTTP source; anything else is a local path.
pub fn source_for_url(url: &str) -> Result<Box<dyn CatalogManifestSource>, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("empty catalog URL".to_owned());
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Ok(Box::new(HttpManifestSource::new(trimmed)?))
    } else {
        let path = trimmed.strip_prefix("file://").unwrap_or(trimmed);
        Ok(Box::new(LocalFileManifestSource::new(path)))
    }
}

/// Shared-ownership variant used by background SWR refreshes.
pub fn source_for_url_shared(url: &str) -> Result<Arc<dyn CatalogManifestSource>, String> {
    source_for_url(url).map(Arc::from)
}

/// Effective manifest TTL from config (`model_catalog.ttl_minutes`, legacy `ttl_hours`), clamped
/// to the upstream default when missing/non-positive.
pub fn manifest_ttl_seconds(config: &Value) -> f64 {
    let section = config.get("model_catalog");
    let parsed = |name: &str| {
        section
            .and_then(|section| section.get(name))
            .and_then(|value| match value {
                Value::Number(number) => number.as_f64(),
                Value::String(text) => text.trim().parse::<f64>().ok(),
                _ => None,
            })
    };
    let mut minutes = parsed("ttl_minutes").unwrap_or(20.0);
    if minutes == 20.0
        && let Some(hours) = parsed("ttl_hours")
        && hours.is_finite()
    {
        minutes = hours * 60.0;
    }
    if !minutes.is_finite() || minutes <= 0.0 {
        minutes = 20.0;
    }
    minutes * 60.0
}

/// Gateway poll cadence (`refresh_interval_seconds`): configured TTL, at least one minute.
pub fn refresh_interval_seconds(config: &Value) -> f64 {
    manifest_ttl_seconds(config).max(60.0)
}

fn backoff_map() -> &'static Mutex<std::collections::BTreeMap<String, f64>> {
    static BACKOFF: OnceLock<Mutex<std::collections::BTreeMap<String, f64>>> = OnceLock::new();
    BACKOFF.get_or_init(|| Mutex::new(std::collections::BTreeMap::new()))
}

fn backoff_key(profile_root: &Path) -> String {
    manifest_cache_path(profile_root).display().to_string()
}

/// Clear manifest fetch backoff for one profile or all profiles.
pub fn clear_manifest_backoff(profile_root: Option<&Path>) {
    let mut map = backoff_map()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match profile_root {
        Some(root) => {
            map.remove(&backoff_key(root));
        }
        None => map.clear(),
    }
}

/// Remove the manifest disk cache and clear backoff.
pub fn clear_manifest_cache(profile_root: &Path) {
    let _ = std::fs::remove_file(manifest_cache_path(profile_root));
    clear_manifest_backoff(Some(profile_root));
}

fn disk_manifest(profile_root: &Path) -> Option<(Value, f64)> {
    let metadata = std::fs::metadata(manifest_cache_path(profile_root)).ok()?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs_f64())?;
    let manifest = read_manifest_cache(profile_root)?;
    Some((manifest, modified))
}

fn touch_manifest_mtime(profile_root: &Path, now: f64) {
    if !now.is_finite() || now < 0.0 {
        return;
    }
    let path = manifest_cache_path(profile_root);
    let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) else {
        return;
    };
    let _ = file.set_modified(std::time::UNIX_EPOCH + Duration::from_secs_f64(now));
}

fn load_manifest_with_ttl(
    profile_root: &Path,
    source: Option<&dyn CatalogManifestSource>,
    now: f64,
    force_refresh: bool,
    ttl_seconds: f64,
) -> Value {
    let empty = || Value::Object(serde_json::Map::new());
    let ttl_seconds = if ttl_seconds.is_finite() && ttl_seconds > 0.0 {
        ttl_seconds
    } else {
        CATALOG_MANIFEST_TTL_SECONDS
    };
    let disk = disk_manifest(profile_root);
    let fresh = disk
        .as_ref()
        .is_some_and(|(_, modified)| now >= *modified && (now - *modified) < ttl_seconds);
    if !force_refresh && fresh {
        return disk.map(|(value, _)| value).unwrap_or_else(empty);
    }
    let Some(source) = source else {
        return disk.map(|(value, _)| value).unwrap_or_else(empty);
    };
    if !force_refresh {
        let retry_after = backoff_map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&backoff_key(profile_root))
            .copied()
            .unwrap_or(f64::NEG_INFINITY);
        if now < retry_after {
            return disk.map(|(value, _)| value).unwrap_or_else(empty);
        }
    }
    match source.fetch_manifest() {
        Ok(manifest)
            if validate_manifest(&manifest) && write_manifest_cache(profile_root, &manifest) =>
        {
            touch_manifest_mtime(profile_root, now);
            backoff_map()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&backoff_key(profile_root));
            manifest
        }
        _ => {
            backoff_map()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(backoff_key(profile_root), now + FETCH_RETRY_DELAY_SECONDS);
            disk.map(|(value, _)| value).unwrap_or_else(empty)
        }
    }
}

/// Load the manifest with an optional injected source and disk cache.
/// Fresh cache (within TTL) wins without a fetch; without a source, stale cache is still served;
/// failed fetches fall back to stale cache and back off for [`FETCH_RETRY_DELAY_SECONDS`].
pub fn load_manifest(
    profile_root: &Path,
    source: Option<&dyn CatalogManifestSource>,
    now: f64,
    force_refresh: bool,
) -> Value {
    load_manifest_with_ttl(
        profile_root,
        source,
        now,
        force_refresh,
        CATALOG_MANIFEST_TTL_SECONDS,
    )
}

fn manifest_swr_in_flight() -> &'static Mutex<BTreeSet<String>> {
    static IN_FLIGHT: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(BTreeSet::new()))
}

struct ManifestInFlightGuard(String);

impl Drop for ManifestInFlightGuard {
    fn drop(&mut self) {
        manifest_swr_in_flight()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// Stale-while-revalidate manifest load (`model_catalog.get_catalog`): a stale disk copy is
/// served immediately while one deduped background worker refreshes it for the next read.
/// A cold cache still blocks; failed refreshes back off and keep serving the stale copy.
pub fn load_manifest_swr(
    profile_root: &Path,
    source: Option<Arc<dyn CatalogManifestSource>>,
    clock: &Arc<dyn Clock>,
    worker: &dyn BackgroundWorker,
    ttl_seconds: f64,
    force_refresh: bool,
) -> Value {
    let now = clock.now();
    let empty = || Value::Object(serde_json::Map::new());
    let ttl_seconds = if ttl_seconds.is_finite() && ttl_seconds > 0.0 {
        ttl_seconds
    } else {
        CATALOG_MANIFEST_TTL_SECONDS
    };
    let disk = disk_manifest(profile_root);
    let fresh = disk
        .as_ref()
        .is_some_and(|(_, modified)| now >= *modified && (now - *modified) < ttl_seconds);
    if !force_refresh && fresh {
        return disk.map(|(value, _)| value).unwrap_or_else(empty);
    }
    let Some(source) = source else {
        return disk.map(|(value, _)| value).unwrap_or_else(empty);
    };
    if !force_refresh && let Some((cached, _)) = disk {
        let retry_after = backoff_map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&backoff_key(profile_root))
            .copied()
            .unwrap_or(f64::NEG_INFINITY);
        if now < retry_after {
            return cached;
        }
        let key = backoff_key(profile_root);
        let mut in_flight = manifest_swr_in_flight()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if in_flight.contains(&key) {
            return cached;
        }
        in_flight.insert(key.clone());
        drop(in_flight);
        let guard_key = key;
        let profile_path = profile_root.to_path_buf();
        let clock_for_task = Arc::clone(clock);
        let source_for_task = Arc::clone(&source);
        let spawned = worker.spawn(
            "model-catalog-swr",
            Box::new(move || {
                let _guard = ManifestInFlightGuard(guard_key);
                let now = clock_for_task.now();
                let _ = load_manifest_with_ttl(
                    &profile_path,
                    Some(source_for_task.as_ref()),
                    now,
                    true,
                    ttl_seconds,
                );
            }),
        );
        if !spawned {
            manifest_swr_in_flight()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&backoff_key(profile_root));
        }
        return cached;
    }
    load_manifest_with_ttl(
        profile_root,
        Some(source.as_ref()),
        now,
        force_refresh,
        ttl_seconds,
    )
}

/// Load the manifest honoring `model_catalog.enabled` / `model_catalog.url`. A default remote URL
/// stays cache-only on read paths; a configured override (local fixture or custom URL) is fetched
/// when the cache is missing/stale or `force_refresh` is set.
pub fn load_manifest_from_config(
    profile_root: &Path,
    config: &Value,
    now: f64,
    force_refresh: bool,
) -> Value {
    let section = config.get("model_catalog");
    let enabled = section
        .and_then(|section| section.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !enabled {
        return Value::Object(serde_json::Map::new());
    }
    let url = section
        .and_then(|section| section.get("url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let ttl_seconds = manifest_ttl_seconds(config);
    if url.is_empty() || url == DEFAULT_CATALOG_URL {
        return load_manifest_with_ttl(profile_root, None, now, false, ttl_seconds);
    }
    match source_for_url(url) {
        Ok(source) => load_manifest_with_ttl(
            profile_root,
            Some(source.as_ref()),
            now,
            force_refresh,
            ttl_seconds,
        ),
        Err(_) => load_manifest_with_ttl(profile_root, None, now, false, ttl_seconds),
    }
}

/// Config-aware SWR variant: stale configured overrides refresh off-thread via `worker` while
/// hot reads return the stale manifest; an unset/default remote URL stays cache-only.
pub fn load_manifest_from_config_swr(
    profile_root: &Path,
    config: &Value,
    clock: &Arc<dyn Clock>,
    worker: &dyn BackgroundWorker,
    force_refresh: bool,
) -> Value {
    let section = config.get("model_catalog");
    let enabled = section
        .and_then(|section| section.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let now = clock.now();
    let ttl_seconds = manifest_ttl_seconds(config);
    if !enabled {
        return Value::Object(serde_json::Map::new());
    }
    let url = section
        .and_then(|section| section.get("url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if url.is_empty() || url == DEFAULT_CATALOG_URL {
        return load_manifest_with_ttl(profile_root, None, now, false, ttl_seconds);
    }
    match source_for_url_shared(url) {
        Ok(source) => load_manifest_swr(
            profile_root,
            Some(source),
            clock,
            worker,
            ttl_seconds,
            force_refresh,
        ),
        Err(_) => load_manifest_with_ttl(profile_root, None, now, false, ttl_seconds),
    }
}

/// Production default seams for hot-path config-aware manifest SWR.
pub fn load_manifest_from_config_swr_default(
    profile_root: &Path,
    config: &Value,
    force_refresh: bool,
) -> Value {
    static CLOCK: OnceLock<Arc<dyn Clock>> = OnceLock::new();
    let clock = CLOCK.get_or_init(|| Arc::new(hermes_runtime::clock::SystemClock));
    load_manifest_from_config_swr(profile_root, config, clock, &ThreadWorker, force_refresh)
}

/// Force-refresh every remote catalog the picker reads (configured manifest / models.dev mirror
/// only; unconfigured default remote URLs stay off the network). Returns whether a manifest was
/// available after the refresh.
pub fn refresh_configured_catalogs(profile_root: &Path, config: &Value) -> bool {
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let manifest = load_manifest_from_config(profile_root, config, now, true);
    let manifest_present = manifest
        .as_object()
        .is_some_and(|object| !object.is_empty());
    let _ = crate::models_dev::load_models_dev_from_config(profile_root, config, now, true);
    manifest_present
}

fn provider_entries_of(manifest: &Value, provider: &str) -> Vec<(String, String, bool)> {
    let Some(models) = manifest
        .get("providers")
        .and_then(|providers| providers.get(provider))
        .and_then(|block| block.get("models"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for model in models {
        let Some(id) = model
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        if !seen.insert(id.to_ascii_lowercase()) {
            continue;
        }
        let description = model
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let is_default = model
            .get("default")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        rows.push((id.to_owned(), description, is_default));
    }
    rows
}

/// Curated `(id, description)` rows for a provider from a parsed manifest.
pub fn manifest_provider_rows(manifest: &Value, provider: &str) -> Vec<(String, String)> {
    provider_entries_of(manifest, provider)
        .into_iter()
        .map(|(id, description, _)| (id, description))
        .collect()
}

/// Curated model ids for a provider from a parsed manifest.
pub fn manifest_provider_ids(manifest: &Value, provider: &str) -> Vec<String> {
    provider_entries_of(manifest, provider)
        .into_iter()
        .map(|(id, _, _)| id)
        .collect()
}

/// The manifest entry labeled `"default": true` for a provider (`get_default_model_from_cache`).
pub fn manifest_default_model(manifest: &Value, provider: &str) -> Option<String> {
    provider_entries_of(manifest, provider)
        .into_iter()
        .find_map(|(id, _, is_default)| is_default.then_some(id))
}

/// Read the fresh disk cache only (no fetch) and return `(id, description)` rows.
pub fn cached_provider_rows(
    profile_root: &Path,
    provider: &str,
    now: f64,
) -> Option<Vec<(String, String)>> {
    let (manifest, modified) = disk_manifest(profile_root)?;
    if now < modified || now - modified > CATALOG_MANIFEST_TTL_SECONDS {
        return None;
    }
    let rows = manifest_provider_rows(&manifest, provider);
    (!rows.is_empty()).then_some(rows)
}

/// Read the fresh disk cache only and return a provider's default-labeled model.
pub fn cached_default_model(profile_root: &Path, provider: &str, now: f64) -> Option<String> {
    let (manifest, modified) = disk_manifest(profile_root)?;
    if now < modified || now - modified > CATALOG_MANIFEST_TTL_SECONDS {
        return None;
    }
    manifest_default_model(&manifest, provider)
}

/// Merge manifest-curated ids with another curated list (manifest first, case-insensitive dedup).
pub fn merge_manifest_catalog(manifest_ids: &[String], curated: &[String]) -> Vec<String> {
    crate::catalog::merge_with_models_dev(curated, manifest_ids)
}
