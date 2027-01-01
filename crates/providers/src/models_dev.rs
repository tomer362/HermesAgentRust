//! models.dev registry integration (`agent/models_dev.py`).
//!
//! Bounded port of the registry layer: registry parsing, injectable fixture/file/HTTP sources,
//! disk caching with TTL and failure backoff, Hermes→models.dev provider mapping (including
//! configured `catalog_provider` aliases), exact/case-insensitive/suffix/routing-variant model
//! lookup, capability/context/pricing/model info resolution and `model_overrides` patching.
//! Hot paths (dashboard `/api/model/info` and `/api/model/options`, CLI display) read the disk
//! cache only and never perform network I/O; an explicit refresh or a configured `models_dev.url`
//! source is the only fetch path.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use hermes_runtime::clock::Clock;
use regex::Regex;
use serde_json::{Map, Value};

use crate::auth_store::AuthStoreLock;
use crate::background::{BackgroundWorker, ThreadWorker};
use crate::capabilities::{
    BUILTIN_MODEL_METADATA, PROVIDER_TO_MODELS_DEV, models_dev_id_for,
    relay_vision_marker_has_vision,
};
use crate::catalog::{MODELS_DEV_PREFERRED, normalize_provider};
use crate::provider_data::PROVIDER_DATA;

/// Default models.dev registry URL (`MODELS_DEV_URL`).
pub const MODELS_DEV_URL: &str = "https://models.dev/api.json";
/// Registry cache TTL (`_MODELS_DEV_CACHE_TTL`, 4 hours).
pub const MODELS_DEV_CACHE_TTL_SECONDS: f64 = 4.0 * 3600.0;
/// Failed-fetch retry window (`_MODELS_DEV_RETRY_DELAY`, 5 minutes).
pub const MODELS_DEV_RETRY_DELAY_SECONDS: f64 = 300.0;
/// Whole-download deadline (`_MODELS_DEV_FETCH_DEADLINE`).
pub const MODELS_DEV_FETCH_DEADLINE_SECONDS: f64 = 15.0;
/// Unknown-model capability context window (`ModelCapabilities.context_window` default).
pub const UNKNOWN_CONTEXT_WINDOW: u64 = 200_000;
const MAX_REGISTRY_DOWNLOAD_BYTES: u64 = 32 * 1024 * 1024;

/// Full metadata for one models.dev model entry (`ModelInfo`).
#[derive(Clone, Debug, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub family: String,
    pub provider_id: String,
    pub reasoning: bool,
    pub tool_call: bool,
    pub attachment: bool,
    pub temperature: bool,
    pub structured_output: bool,
    pub open_weights: bool,
    pub input_modalities: Vec<String>,
    pub output_modalities: Vec<String>,
    pub context_window: u64,
    pub max_output: u64,
    pub max_input: Option<u64>,
    pub cost_input: f64,
    pub cost_output: f64,
    pub cost_cache_read: Option<f64>,
    pub cost_cache_write: Option<f64>,
    pub knowledge_cutoff: String,
    pub release_date: String,
    pub status: String,
    pub interleaved: Value,
}

impl ModelInfo {
    pub fn has_cost_data(&self) -> bool {
        self.cost_input > 0.0 || self.cost_output > 0.0
    }

    pub fn supports_vision(&self) -> bool {
        self.attachment || self.input_modalities.iter().any(|item| item == "image")
    }

    pub fn supports_pdf(&self) -> bool {
        self.input_modalities.iter().any(|item| item == "pdf")
    }

    pub fn supports_audio_input(&self) -> bool {
        self.input_modalities.iter().any(|item| item == "audio")
    }

    /// Human-readable capabilities (`ModelInfo.format_capabilities`).
    pub fn format_capabilities(&self) -> String {
        let flags = [
            (self.reasoning, "reasoning"),
            (self.tool_call, "tools"),
            (self.supports_vision(), "vision"),
            (self.supports_pdf(), "PDF"),
            (self.supports_audio_input(), "audio"),
            (self.structured_output, "structured output"),
            (self.open_weights, "open weights"),
        ];
        let labels: Vec<&str> = flags
            .iter()
            .filter_map(|(on, label)| on.then_some(*label))
            .collect();
        if labels.is_empty() {
            "basic".to_owned()
        } else {
            labels.join(", ")
        }
    }
}

/// Provider metadata from models.dev (`ProviderInfo`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderInfo {
    pub id: String,
    pub name: String,
    pub env: Vec<String>,
    pub api: String,
    pub doc: String,
    pub model_count: usize,
}

/// Structured capability metadata (`ModelCapabilities` in `agent/models_dev.py`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelCapabilitiesInfo {
    pub supports_tools: bool,
    pub supports_vision: Option<bool>,
    pub supports_reasoning: Option<bool>,
    pub context_window: u64,
    pub max_output_tokens: Option<u64>,
    pub model_family: String,
}

/// Conditional-fetch result for one models.dev registry request (`_fetch_models_dev_from_network`).
#[derive(Clone, Debug, PartialEq)]
pub enum ModelsDevFetch {
    /// Server returned a full registry body (with optional `ETag` response header).
    Modified {
        registry: Value,
        etag: Option<String>,
    },
    /// Server answered `304 Not Modified`; the held registry remains valid.
    NotModified,
}

/// Injected models.dev source. Tests use [`FixtureModelsDevSource`] or
/// [`LocalFileModelsDevSource`]; production refresh can use [`HttpModelsDevSource`].
pub trait ModelsDevSource: Send + Sync {
    fn fetch(&self) -> Result<Value, String>;
    fn identity(&self) -> String;

    /// Conditional GET seam: sources that support `ETag`/`304` override this; simple fixture and
    /// file sources keep the default unconditional behavior with no ETag.
    fn fetch_conditional(&self, etag: Option<&str>) -> Result<ModelsDevFetch, String> {
        let _ = etag;
        Ok(ModelsDevFetch::Modified {
            registry: self.fetch()?,
            etag: None,
        })
    }
}

/// Deterministic in-memory fixture source.
#[derive(Clone, Debug)]
pub struct FixtureModelsDevSource {
    registry: Value,
    label: String,
}

impl FixtureModelsDevSource {
    pub fn new(registry: Value) -> Self {
        Self {
            registry,
            label: "fixture".to_owned(),
        }
    }

    pub fn named(registry: Value, label: impl Into<String>) -> Self {
        Self {
            registry,
            label: label.into(),
        }
    }
}

impl ModelsDevSource for FixtureModelsDevSource {
    fn fetch(&self) -> Result<Value, String> {
        Ok(self.registry.clone())
    }

    fn identity(&self) -> String {
        self.label.clone()
    }
}

/// Local JSON file source (offline mirror / test fixture path).
#[derive(Clone, Debug)]
pub struct LocalFileModelsDevSource {
    path: PathBuf,
}

impl LocalFileModelsDevSource {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }
}

impl ModelsDevSource for LocalFileModelsDevSource {
    fn fetch(&self) -> Result<Value, String> {
        let text = std::fs::read_to_string(&self.path)
            .map_err(|error| format!("could not read models.dev source: {error}"))?;
        serde_json::from_str(text.trim_start_matches('\u{feff}'))
            .map_err(|error| format!("models.dev source was not JSON: {error}"))
    }

    fn identity(&self) -> String {
        format!("file:{}", self.path.display())
    }
}

/// Blocking HTTP source with HTTPS-or-loopback validation, no redirects and a bounded timeout.
#[derive(Clone, Debug)]
pub struct HttpModelsDevSource {
    url: String,
    timeout_seconds: f64,
}

impl HttpModelsDevSource {
    pub fn new(url: impl Into<String>) -> Result<Self, String> {
        let url = url.into();
        validate_source_url(&url)?;
        Ok(Self {
            url,
            timeout_seconds: MODELS_DEV_FETCH_DEADLINE_SECONDS,
        })
    }

    pub fn with_timeout(mut self, seconds: f64) -> Self {
        if seconds.is_finite() && seconds > 0.0 {
            self.timeout_seconds = seconds;
        }
        self
    }
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_matches(['[', ']']);
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn validate_source_url(url: &str) -> Result<(), String> {
    let parsed =
        reqwest::Url::parse(url.trim()).map_err(|_| "invalid models.dev URL".to_owned())?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("models.dev URL must not embed credentials".to_owned());
    }
    let host = parsed.host_str().unwrap_or("");
    if parsed.scheme() == "https" {
        return Ok(());
    }
    if parsed.scheme() == "http" && is_loopback_host(host) {
        return Ok(());
    }
    Err("models.dev URL must use https (or loopback http)".to_owned())
}

impl ModelsDevSource for HttpModelsDevSource {
    fn fetch(&self) -> Result<Value, String> {
        match self.fetch_conditional(None)? {
            ModelsDevFetch::Modified { registry, .. } => Ok(registry),
            ModelsDevFetch::NotModified => {
                Err("models.dev returned 304 Not Modified for an unconditional fetch".to_owned())
            }
        }
    }

    fn fetch_conditional(&self, etag: Option<&str>) -> Result<ModelsDevFetch, String> {
        validate_source_url(&self.url)?;
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs_f64(self.timeout_seconds))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| format!("models.dev client error: {error}"))?;
        let mut request = client
            .get(&self.url)
            .header("Accept", "application/json")
            .header(
                "User-Agent",
                format!("hermes-cli/{}", env!("CARGO_PKG_VERSION")),
            );
        if let Some(etag) = etag.map(str::trim).filter(|etag| !etag.is_empty()) {
            request = request.header("If-None-Match", etag);
        }
        let response = request
            .send()
            .map_err(|error| format!("models.dev fetch failed: {error}"))?;
        if response.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(ModelsDevFetch::NotModified);
        }
        if !response.status().is_success() {
            return Err(format!(
                "models.dev fetch returned HTTP {}",
                response.status().as_u16()
            ));
        }
        let response_etag = response
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        if response
            .content_length()
            .is_some_and(|length| length > MAX_REGISTRY_DOWNLOAD_BYTES)
        {
            return Err("models.dev registry is too large".to_owned());
        }
        let bytes = response
            .bytes()
            .map_err(|error| format!("models.dev body read failed: {error}"))?;
        if bytes.len() as u64 > MAX_REGISTRY_DOWNLOAD_BYTES {
            return Err("models.dev registry is too large".to_owned());
        }
        let registry: Value = serde_json::from_slice(&bytes)
            .map_err(|error| format!("models.dev registry was not JSON: {error}"))?;
        Ok(ModelsDevFetch::Modified {
            registry,
            etag: response_etag,
        })
    }

    fn identity(&self) -> String {
        format!("url:{}", self.url)
    }
}

/// Build a source from a configured `models_dev.url`: `http(s)://` uses the HTTP source, any
/// other non-empty value is treated as a local fixture/mirror path.
pub fn source_for_url(url: &str) -> Result<Box<dyn ModelsDevSource>, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("empty models.dev source URL".to_owned());
    }
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        Ok(Box::new(HttpModelsDevSource::new(trimmed)?))
    } else {
        let path = trimmed.strip_prefix("file://").unwrap_or(trimmed);
        Ok(Box::new(LocalFileModelsDevSource::new(path)))
    }
}

/// Shared-ownership variant of [`source_for_url`] used by background SWR refreshes.
pub fn source_for_url_shared(url: &str) -> Result<Arc<dyn ModelsDevSource>, String> {
    source_for_url(url).map(Arc::from)
}

/// `<profile>/models_dev_cache.json` (`_get_cache_path`).
pub fn models_dev_cache_path(profile_root: &Path) -> PathBuf {
    profile_root.join("models_dev_cache.json")
}

/// `<profile>/models_dev_cache.etag` (`_get_etag_path`): last-known ETag sidecar.
pub fn models_dev_etag_path(profile_root: &Path) -> PathBuf {
    profile_root.join("models_dev_cache.etag")
}

/// Quarantine destination for a rejected/empty disk cache (`_quarantine_corrupt_cache`).
pub fn models_dev_corrupt_cache_path(profile_root: &Path) -> PathBuf {
    profile_root.join("models_dev_cache.json.corrupt")
}

fn empty_registry() -> Value {
    Value::Object(Map::new())
}

/// Non-empty JSON object registry validation (`_validate_registry`).
pub fn validate_registry(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|object| !object.is_empty() && object.values().all(Value::is_object))
}

fn clear_etag_quietly(profile_root: &Path) {
    let _ = std::fs::remove_file(models_dev_etag_path(profile_root));
}

fn cache_lock(profile_root: &Path) -> Option<AuthStoreLock> {
    AuthStoreLock::acquire_path(&models_dev_cache_path(profile_root)).ok()
}

fn quarantine_corrupt_cache(profile_root: &Path) {
    let _lock = cache_lock(profile_root);
    let path = models_dev_cache_path(profile_root);
    let corrupt = models_dev_corrupt_cache_path(profile_root);
    let _ = std::fs::remove_file(&corrupt);
    if std::fs::rename(&path, &corrupt).is_err() {
        let _ = std::fs::remove_file(&path);
    }
    clear_etag_quietly(profile_root);
}

fn read_disk_cache(profile_root: &Path) -> Option<(Value, f64)> {
    let path = models_dev_cache_path(profile_root);
    let metadata = std::fs::metadata(&path).ok()?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs_f64())?;
    let Ok(text) = std::fs::read_to_string(&path) else {
        quarantine_corrupt_cache(profile_root);
        return None;
    };
    let parsed = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok();
    match parsed.filter(validate_registry) {
        Some(value) => Some((value, modified)),
        None => {
            quarantine_corrupt_cache(profile_root);
            None
        }
    }
}

fn set_file_modified(path: &Path, modified_at: Option<f64>) {
    let Some(modified_at) = modified_at.filter(|value| value.is_finite() && *value >= 0.0) else {
        return;
    };
    let Ok(file) = std::fs::OpenOptions::new().write(true).open(path) else {
        return;
    };
    let system = std::time::UNIX_EPOCH + Duration::from_secs_f64(modified_at);
    let _ = file.set_modified(system);
}

fn write_json_atomic_at(path: &Path, value: &Value, modified_at: Option<f64>) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(mut file) = tempfile::NamedTempFile::new_in(parent) else {
        return false;
    };
    if serde_json::to_writer(&mut file, value).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = &mut file;
    if file.persist(path).is_err() {
        return false;
    }
    set_file_modified(path, modified_at);
    true
}

fn write_json_atomic(path: &Path, value: &Value) -> bool {
    write_json_atomic_at(path, value, None)
}

fn write_text_atomic(path: &Path, text: &str) -> bool {
    let Some(parent) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(mut file) = tempfile::NamedTempFile::new_in(parent) else {
        return false;
    };
    if file.write_all(text.as_bytes()).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = &mut file;
    file.persist(path).is_ok()
}

/// Persist a validated registry to the profile disk cache. Writers take the cross-process
/// sibling `.lock` beside the cache file so concurrent API/CLI/dashboard processes cannot
/// interleave a cache body and its ETag sidecar.
pub fn write_models_dev_cache(profile_root: &Path, registry: &Value) -> bool {
    if !validate_registry(registry) {
        return false;
    }
    let _lock = cache_lock(profile_root);
    write_json_atomic(&models_dev_cache_path(profile_root), registry)
}

/// Last-known models.dev ETag from the disk sidecar, or `None` if missing/empty.
pub fn read_models_dev_etag(profile_root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(models_dev_etag_path(profile_root)).ok()?;
    let etag = text.trim_start_matches('\u{feff}').trim();
    (!etag.is_empty()).then(|| etag.to_owned())
}

/// Persist the ETag sidecar atomically (owner-only on Unix).
pub fn write_models_dev_etag(profile_root: &Path, etag: &str) -> bool {
    let _lock = cache_lock(profile_root);
    let etag = etag.trim();
    if etag.is_empty() {
        clear_etag_quietly(profile_root);
        return true;
    }
    write_text_atomic(&models_dev_etag_path(profile_root), etag)
}

/// Remove the ETag sidecar (next fetch is unconditional).
pub fn clear_models_dev_etag(profile_root: &Path) {
    let _lock = cache_lock(profile_root);
    clear_etag_quietly(profile_root);
}

fn write_models_dev_cache_with_etag(
    profile_root: &Path,
    registry: &Value,
    etag: Option<&str>,
    modified_at: Option<f64>,
) -> bool {
    if !validate_registry(registry) {
        return false;
    }
    let _lock = cache_lock(profile_root);
    if !write_json_atomic_at(&models_dev_cache_path(profile_root), registry, modified_at) {
        return false;
    }
    match etag.map(str::trim).filter(|etag| !etag.is_empty()) {
        Some(etag) => write_models_dev_etag(profile_root, etag),
        None => {
            clear_etag_quietly(profile_root);
            true
        }
    }
}

/// Read the validated disk cache, if present (no TTL applied).
pub fn read_models_dev_cache(profile_root: &Path) -> Option<Value> {
    read_disk_cache(profile_root).map(|(value, _)| value)
}

fn backoff_map() -> &'static Mutex<BTreeMap<String, f64>> {
    static BACKOFF: OnceLock<Mutex<BTreeMap<String, f64>>> = OnceLock::new();
    BACKOFF.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn backoff_key(profile_root: &Path) -> String {
    models_dev_cache_path(profile_root).display().to_string()
}

fn fetch_lock() -> &'static Mutex<()> {
    static FETCH_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    FETCH_LOCK.get_or_init(|| Mutex::new(()))
}

fn refresh_in_flight() -> &'static Mutex<BTreeSet<String>> {
    static IN_FLIGHT: OnceLock<Mutex<BTreeSet<String>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(BTreeSet::new()))
}

struct InFlightGuard(String);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        refresh_in_flight()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// Forget in-memory fetch backoff for one profile (all sources) or every profile when `None`.
pub fn clear_models_dev_backoff(profile_root: Option<&Path>) {
    let mut map = backoff_map()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match profile_root {
        Some(root) => {
            let key = backoff_key(root);
            map.remove(&key);
            let prefix = format!("{key}|");
            map.retain(|entry, _| !entry.starts_with(&prefix));
        }
        None => map.clear(),
    }
}

/// Remove the profile's models.dev disk cache, ETag sidecar and reset fetch backoff.
pub fn clear_models_dev_cache(profile_root: &Path) {
    let _lock = cache_lock(profile_root);
    let _ = std::fs::remove_file(models_dev_cache_path(profile_root));
    clear_etag_quietly(profile_root);
    clear_models_dev_backoff(Some(profile_root));
}

/// Load the registry with an optional injected source and disk cache.
///
/// * fresh valid disk cache and `force_refresh == false` → cached registry, no fetch;
/// * no source (cache-only hot path) → stale cache when present (even past TTL), else `{}`;
/// * source present and cache missing/stale/forced → fetch (conditional GET with the ETag
///   sidecar whenever a servable cache is held), validate and persist; `304 Not Modified`
///   re-confirms the held cache freshness; on failure serve any stale cache, else `{}`. Failed
///   fetches back off for [`MODELS_DEV_RETRY_DELAY_SECONDS`] unless forced.
pub fn load_models_dev(
    profile_root: &Path,
    source: Option<&dyn ModelsDevSource>,
    now: f64,
    force_refresh: bool,
) -> Value {
    let disk = read_disk_cache(profile_root);
    let fresh = disk.as_ref().is_some_and(|(_, modified)| {
        now >= *modified && (now - *modified) < MODELS_DEV_CACHE_TTL_SECONDS
    });
    if !force_refresh && fresh {
        return disk.map(|(value, _)| value).unwrap_or_else(empty_registry);
    }
    let Some(source) = source else {
        return disk.map(|(value, _)| value).unwrap_or_else(empty_registry);
    };
    if !force_refresh {
        let retry_after = backoff_map()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&backoff_key(profile_root))
            .copied()
            .unwrap_or(f64::NEG_INFINITY);
        if now < retry_after {
            return disk.map(|(value, _)| value).unwrap_or_else(empty_registry);
        }
    }
    let _guard = fetch_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Re-read after taking the fetch lock: a concurrent refresh may have committed.
    let disk = read_disk_cache(profile_root);
    if !force_refresh {
        let fresh = disk.as_ref().is_some_and(|(_, modified)| {
            now >= *modified && (now - *modified) < MODELS_DEV_CACHE_TTL_SECONDS
        });
        if fresh {
            return disk.map(|(value, _)| value).unwrap_or_else(empty_registry);
        }
    }
    let conditional_etag = disk.as_ref().and(read_models_dev_etag(profile_root));
    let fetched = source.fetch_conditional(conditional_etag.as_deref());
    match fetched {
        Ok(ModelsDevFetch::Modified { registry, etag }) if validate_registry(&registry) => {
            write_models_dev_cache_with_etag(profile_root, &registry, etag.as_deref(), Some(now));
            backoff_map()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&backoff_key(profile_root));
            registry
        }
        Ok(ModelsDevFetch::NotModified) => {
            if let Some((value, _)) = disk {
                let _lock = cache_lock(profile_root);
                set_file_modified(&models_dev_cache_path(profile_root), Some(now));
                backoff_map()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .remove(&backoff_key(profile_root));
                value
            } else {
                // Defense in depth: an ETag sidecar without a servable cache must never mark an
                // empty registry fresh. Drop it and arm the backoff so the next fetch is
                // unconditional.
                clear_etag_quietly(profile_root);
                backoff_map()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(
                        backoff_key(profile_root),
                        now + MODELS_DEV_RETRY_DELAY_SECONDS,
                    );
                empty_registry()
            }
        }
        _ => {
            backoff_map()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    backoff_key(profile_root),
                    now + MODELS_DEV_RETRY_DELAY_SECONDS,
                );
            disk.map(|(value, _)| value).unwrap_or_else(empty_registry)
        }
    }
}

/// Load the registry with stale-while-revalidate semantics and injectable clock/worker seams.
///
/// * fresh disk cache → served directly;
/// * stale disk cache with a source → served now, and one background worker is started to run a
///   conditional GET (deduped per profile cache path, suppressed during the failure backoff);
/// * cold cache → synchronous fetch (blocking cold start);
/// * `force_refresh` → synchronous conditional GET regardless of backoff.
///
/// With no source the read stays cache-only, matching the hot-path/no-implicit-network rule.
pub fn load_models_dev_swr(
    profile_root: &Path,
    source: Option<Arc<dyn ModelsDevSource>>,
    clock: &Arc<dyn Clock>,
    worker: &dyn BackgroundWorker,
    force_refresh: bool,
) -> Value {
    let now = clock.now();
    let disk = read_disk_cache(profile_root);
    let fresh = disk.as_ref().is_some_and(|(_, modified)| {
        now >= *modified && (now - *modified) < MODELS_DEV_CACHE_TTL_SECONDS
    });
    if !force_refresh && fresh {
        return disk.map(|(value, _)| value).unwrap_or_else(empty_registry);
    }
    let Some(source) = source else {
        return disk.map(|(value, _)| value).unwrap_or_else(empty_registry);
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
        let mut in_flight = refresh_in_flight()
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
            "models-dev-refresh",
            Box::new(move || {
                let _guard = InFlightGuard(guard_key);
                let now = clock_for_task.now();
                let _ = load_models_dev(&profile_path, Some(source_for_task.as_ref()), now, true);
            }),
        );
        if !spawned {
            refresh_in_flight()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&backoff_key(profile_root));
        }
        return cached;
    }
    load_models_dev(profile_root, Some(source.as_ref()), now, force_refresh)
}

fn configured_models_dev_url(config: &Value) -> &str {
    config
        .get("models_dev")
        .and_then(|section| section.get("url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

/// Load registry for a profile using the `models_dev.url` config override when configured.
/// An unset URL stays cache-only (no network I/O on hot/read paths).
pub fn load_models_dev_from_config(
    profile_root: &Path,
    config: &Value,
    now: f64,
    force_refresh: bool,
) -> Value {
    let url = configured_models_dev_url(config);
    if url.is_empty() {
        return load_models_dev(profile_root, None, now, false);
    }
    match source_for_url(url) {
        Ok(source) => load_models_dev(profile_root, Some(source.as_ref()), now, force_refresh),
        Err(_) => load_models_dev(profile_root, None, now, false),
    }
}

/// Config-aware SWR variant: stale configured mirrors refresh in the background through the
/// injected worker while hot reads return the held disk copy; an unset URL remains cache-only.
pub fn load_models_dev_from_config_swr(
    profile_root: &Path,
    config: &Value,
    clock: &Arc<dyn Clock>,
    worker: &dyn BackgroundWorker,
    force_refresh: bool,
) -> Value {
    let url = configured_models_dev_url(config);
    if url.is_empty() {
        return load_models_dev(profile_root, None, clock.now(), false);
    }
    match source_for_url_shared(url) {
        Ok(source) => load_models_dev_swr(profile_root, Some(source), clock, worker, force_refresh),
        Err(_) => load_models_dev(profile_root, None, clock.now(), false),
    }
}

/// Production default seams for hot-path config-aware SWR (system clock, detached thread worker).
pub fn load_models_dev_from_config_swr_default(
    profile_root: &Path,
    config: &Value,
    force_refresh: bool,
) -> Value {
    static CLOCK: OnceLock<Arc<dyn Clock>> = OnceLock::new();
    let clock = CLOCK.get_or_init(|| Arc::new(hermes_runtime::clock::SystemClock));
    load_models_dev_from_config_swr(profile_root, config, clock, &ThreadWorker, force_refresh)
}

/// Reverse map helpers (`_models_dev_to_hermes_ids`).
pub fn models_dev_to_hermes_ids(mdev_id: &str) -> Vec<&'static str> {
    let mut ids: Vec<&'static str> = PROVIDER_TO_MODELS_DEV
        .iter()
        .filter(|(_, mapped)| *mapped == mdev_id)
        .map(|(hermes, _)| *hermes)
        .collect();
    for row in PROVIDER_DATA {
        if row.models_dev_id == Some(mdev_id) && !ids.contains(&row.name) {
            ids.push(row.name);
        }
    }
    ids
}

fn configured_catalog_provider(provider: &str, config: Option<&Value>) -> Option<String> {
    let config = config?;
    let raw = provider.trim();
    let name = raw
        .strip_prefix("custom:")
        .or_else(|| raw.strip_prefix("CUSTOM:"))
        .unwrap_or(raw);
    if name.is_empty() {
        return None;
    }
    let direct = config
        .get("providers")
        .and_then(|providers| providers.get(name))
        .and_then(|entry| entry.get("catalog_provider"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|alias| !alias.is_empty())
        .map(str::to_owned);
    if direct.is_some() {
        return direct;
    }
    config
        .get("custom_providers")
        .and_then(Value::as_array)
        .and_then(|entries| {
            entries.iter().find_map(|entry| {
                let entry_name = entry.get("name").and_then(Value::as_str)?.trim();
                (entry_name == name).then(|| {
                    entry
                        .get("catalog_provider")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|alias| !alias.is_empty())
                        .map(str::to_owned)
                })?
            })
        })
}

/// models.dev provider id for a Hermes provider, including configured `catalog_provider`
/// aliases for custom providers.
pub fn provider_models_dev_id(provider: &str, config: Option<&Value>) -> Option<String> {
    let key = provider.trim();
    if key.is_empty() {
        return None;
    }
    if let Some(id) = models_dev_id_for(key) {
        return Some(id.to_owned());
    }
    if let Some(alias) = configured_catalog_provider(key, config) {
        if let Some(id) = models_dev_id_for(&alias) {
            return Some(id.to_owned());
        }
        return Some(alias);
    }
    None
}

/// Raw registry block for a Hermes/models.dev provider.
pub fn registry_provider<'a>(
    registry: &'a Value,
    provider: &str,
    config: Option<&Value>,
) -> Option<&'a Map<String, Value>> {
    let id = provider_models_dev_id(provider, config)
        .or_else(|| (!provider.trim().is_empty()).then(|| provider.trim().to_owned()))?;
    registry.get(&id)?.as_object()
}

/// Raw models map for a Hermes/models.dev provider.
pub fn registry_models<'a>(
    registry: &'a Value,
    provider: &str,
    config: Option<&Value>,
) -> Option<&'a Map<String, Value>> {
    let id = provider_models_dev_id(provider, config)
        .or_else(|| (!provider.trim().is_empty()).then(|| provider.trim().to_owned()))?;
    registry.get(&id)?.get("models")?.as_object()
}

fn positive_u64(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| {
                let float = number.as_f64()?;
                (float.is_finite() && float > 0.0 && float.fract() == 0.0).then_some(float as u64)
            })
            .filter(|value| *value > 0),
        Value::String(text) => text.trim().parse::<u64>().ok().filter(|value| *value > 0),
        _ => None,
    }
}

fn extract_limit(entry: &Value, key: &str) -> Option<u64> {
    positive_u64(entry.get("limit")?.get(key))
}

fn iter_model_entries<'a>(
    models: &'a Map<String, Value>,
    model: &str,
    provider: &str,
    suffix_fallback: bool,
) -> Vec<(String, &'a Value)> {
    let mut candidates: Vec<String> = vec![model.to_owned()];
    if suffix_fallback {
        candidates.push(format!("{model}:cloud"));
        candidates.push(format!("{model}-cloud"));
    }
    let mut out: Vec<(String, &'a Value)> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    let mut push = |name: &str, value: &'a Value| {
        if !seen
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(name))
        {
            seen.push(name.to_owned());
            out.push((name.to_owned(), value));
        }
    };
    for name in &candidates {
        if let Some(value) = models.get(name).filter(|value| value.is_object()) {
            push(name, value);
        }
        let lower = name.to_lowercase();
        for (key, value) in models {
            if value.is_object() && key.to_lowercase() == lower {
                push(key, value);
            }
        }
    }
    if normalize_provider(provider) == "openrouter"
        && let Some(base) = crate::context_lengths::openrouter_variant_base(model)
    {
        for (name, value) in iter_model_entries(models, base, "", suffix_fallback) {
            push(&name, value);
        }
    }
    out
}

fn find_model_entry<'a>(
    registry: &'a Value,
    provider: &str,
    model: &str,
    config: Option<&Value>,
    suffix_fallback: bool,
) -> Option<(String, String, &'a Value)> {
    let id = provider_models_dev_id(provider, config)
        .or_else(|| (!provider.trim().is_empty()).then(|| provider.trim().to_owned()))?;
    let models = registry.get(&id)?.get("models")?.as_object()?;
    let (mid, entry) = iter_model_entries(models, model.trim(), provider, suffix_fallback)
        .into_iter()
        .next()?;
    Some((mid, id, entry))
}

fn parse_model_info(model_id: &str, raw: &Value, provider_id: &str) -> ModelInfo {
    let cost = raw.get("cost").and_then(Value::as_object);
    let cost_value = |key: &str| cost.and_then(|cost| cost.get(key));
    let modalities = raw.get("modalities").and_then(Value::as_object);
    let mods = |key: &str| -> Vec<String> {
        modalities
            .and_then(|modalities| modalities.get(key))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    };
    let bool_field = |key: &str| raw.get(key).and_then(Value::as_bool).unwrap_or(false);
    let cost_f64 = |value: Option<&Value>| -> Option<f64> {
        match value? {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => text.trim().parse::<f64>().ok(),
            _ => None,
        }
        .filter(|value| value.is_finite())
    };
    let cost_number = |key: &str| cost_f64(cost_value(key));
    ModelInfo {
        id: model_id.to_owned(),
        name: raw
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or(model_id)
            .to_owned(),
        family: raw
            .get("family")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        provider_id: provider_id.to_owned(),
        reasoning: bool_field("reasoning"),
        tool_call: bool_field("tool_call"),
        attachment: bool_field("attachment"),
        temperature: bool_field("temperature"),
        structured_output: bool_field("structured_output"),
        open_weights: bool_field("open_weights"),
        input_modalities: mods("input"),
        output_modalities: mods("output"),
        context_window: extract_limit(raw, "context").unwrap_or(0),
        max_output: extract_limit(raw, "output").unwrap_or(0),
        max_input: extract_limit(raw, "input"),
        cost_input: cost_number("input").unwrap_or(0.0),
        cost_output: cost_number("output").unwrap_or(0.0),
        cost_cache_read: cost_number("cache_read"),
        cost_cache_write: cost_number("cache_write"),
        knowledge_cutoff: raw
            .get("knowledge")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        release_date: raw
            .get("release_date")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        status: raw
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        interleaved: raw
            .get("interleaved")
            .cloned()
            .unwrap_or(Value::Bool(false)),
    }
}

fn parse_provider_info(provider_id: &str, raw: &Value) -> ProviderInfo {
    let env = raw
        .get("env")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    ProviderInfo {
        id: provider_id.to_owned(),
        name: raw
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or(provider_id)
            .to_owned(),
        env,
        api: raw
            .get("api")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        doc: raw
            .get("doc")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        model_count: raw
            .get("models")
            .and_then(Value::as_object)
            .map_or(0, Map::len),
    }
}

fn override_int(override_value: &Map<String, Value>, key: &str) -> Option<u64> {
    positive_u64(override_value.get(key))
}

fn provider_override_section<'a>(
    provider: &str,
    config: Option<&'a Value>,
) -> Option<&'a Map<String, Value>> {
    let overrides = config?.get("model_overrides")?.as_object()?;
    let key = provider.trim();
    if key.is_empty() {
        return None;
    }
    let mut candidates: Vec<String> = vec![key.to_owned()];
    if let Some(id) = models_dev_id_for(key) {
        candidates.push(id.to_owned());
    }
    for id in models_dev_to_hermes_ids(key) {
        candidates.push(id.to_owned());
    }
    if let Some(id) = provider_models_dev_id(key, None) {
        candidates.push(id);
    }
    candidates
        .into_iter()
        .find_map(|candidate| overrides.get(&candidate).and_then(Value::as_object))
}

fn explicit_model_override<'a>(
    provider: &str,
    model: &str,
    config: Option<&'a Value>,
) -> Option<&'a Map<String, Value>> {
    let section = provider_override_section(provider, config)?;
    let model_key = model.trim();
    if model_key.is_empty() {
        return None;
    }
    if let Some(entry) = section.get(model_key).and_then(Value::as_object) {
        return Some(entry);
    }
    let lower = model_key.to_lowercase();
    section.iter().find_map(|(key, value)| {
        (key != "_default" && key.to_lowercase() == lower)
            .then(|| value.as_object())
            .flatten()
    })
}

fn default_model_override<'a>(
    provider: &str,
    config: Option<&'a Value>,
) -> Option<&'a Map<String, Value>> {
    if let Some(section) = provider_override_section(provider, config)
        && let Some(default) = section.get("_default").and_then(Value::as_object)
    {
        return Some(default);
    }
    config?.get("model_overrides")?.get("_default")?.as_object()
}

fn override_for<'a>(
    provider: &str,
    model: &str,
    catalog_hit: bool,
    config: Option<&'a Value>,
) -> Option<&'a Map<String, Value>> {
    let explicit = explicit_model_override(provider, model, config);
    if explicit.is_some() || catalog_hit {
        explicit
    } else {
        default_model_override(provider, config)
    }
}

fn builtin_entry(
    provider: &str,
    model: &str,
) -> Option<&'static crate::capabilities::BuiltinModelMetadata> {
    let model = model.trim().to_ascii_lowercase();
    let provider_key = models_dev_id_for(provider).unwrap_or(provider.trim());
    BUILTIN_MODEL_METADATA
        .iter()
        .find(|entry| entry.provider_models_dev_id == provider_key && entry.model == model)
}

fn builtin_model_info(provider: &str, model: &str) -> Option<ModelInfo> {
    let entry = builtin_entry(provider, model)?;
    Some(ModelInfo {
        id: entry.model.to_owned(),
        name: entry.model.to_owned(),
        family: entry.family.to_owned(),
        provider_id: entry.provider_models_dev_id.to_owned(),
        reasoning: entry.reasoning,
        tool_call: entry.tool_call,
        attachment: entry.input_modalities.contains(&"image"),
        temperature: entry.temperature.unwrap_or(false),
        structured_output: entry.structured_output,
        open_weights: false,
        input_modalities: entry
            .input_modalities
            .iter()
            .map(|item| (*item).to_owned())
            .collect(),
        output_modalities: entry
            .output_modalities
            .iter()
            .map(|item| (*item).to_owned())
            .collect(),
        context_window: entry.context_window,
        max_output: entry.max_output.unwrap_or(0),
        max_input: entry.max_input,
        cost_input: 0.0,
        cost_output: 0.0,
        cost_cache_read: None,
        cost_cache_write: None,
        knowledge_cutoff: String::new(),
        release_date: String::new(),
        status: String::new(),
        interleaved: Value::Bool(false),
    })
}

fn apply_override_to_info(info: &mut ModelInfo, patch: &Map<String, Value>) {
    if let Some(context) = override_int(patch, "context_window") {
        info.context_window = context;
    }
    if let Some(value) = patch.get("supports_tools").and_then(Value::as_bool) {
        info.tool_call = value;
    }
    if let Some(value) = patch.get("supports_vision").and_then(Value::as_bool) {
        info.attachment = value;
        if value && !info.input_modalities.iter().any(|item| item == "image") {
            info.input_modalities.push("image".to_owned());
        } else if !value {
            info.input_modalities.retain(|item| item != "image");
        }
    }
    if let Some(value) = patch.get("supports_reasoning").and_then(Value::as_bool) {
        info.reasoning = value;
    }
    if let Some(family) = patch.get("model_family").and_then(Value::as_str) {
        info.family = family.to_owned();
    }
}

/// `get_provider_info`: provider metadata by Hermes or models.dev id.
pub fn get_provider_info(
    registry: &Value,
    provider: &str,
    config: Option<&Value>,
) -> Option<ProviderInfo> {
    let id = provider_models_dev_id(provider, config)
        .or_else(|| (!provider.trim().is_empty()).then(|| provider.trim().to_owned()))?;
    let raw = registry.get(&id)?;
    raw.is_object().then(|| parse_provider_info(&id, raw))
}

/// `get_model_info`: full metadata by provider+model, including builtin metadata and
/// `model_overrides` (explicit patches win; `_default` fills gaps only).
pub fn get_model_info(
    registry: &Value,
    provider: &str,
    model: &str,
    config: Option<&Value>,
) -> Option<ModelInfo> {
    let provider_id = provider_models_dev_id(provider, config)
        .or_else(|| (!provider.trim().is_empty()).then(|| provider.trim().to_owned()))?;
    let found = find_model_entry(registry, provider, model, config, false);
    let catalog_hit = found.is_some();
    let (mid, found_provider_id, raw) = match found {
        Some((mid, id, raw)) => (mid, id, Some(raw)),
        None => (model.to_owned(), provider_id.clone(), None),
    };
    let override_patch = override_for(provider, model, catalog_hit, config);
    let constructed;
    let mut info = if let Some(raw) = raw {
        parse_model_info(&mid, raw, &found_provider_id)
    } else if let Some(builtin) = builtin_model_info(provider, model) {
        constructed = builtin;
        constructed
    } else if override_patch.is_some() {
        ModelInfo {
            id: model.to_owned(),
            name: model.to_owned(),
            family: String::new(),
            provider_id: provider_id.clone(),
            reasoning: false,
            tool_call: true,
            attachment: false,
            temperature: false,
            structured_output: false,
            open_weights: false,
            input_modalities: vec!["text".to_owned()],
            output_modalities: vec!["text".to_owned()],
            context_window: UNKNOWN_CONTEXT_WINDOW,
            max_output: 0,
            max_input: None,
            cost_input: 0.0,
            cost_output: 0.0,
            cost_cache_read: None,
            cost_cache_write: None,
            knowledge_cutoff: String::new(),
            release_date: String::new(),
            status: String::new(),
            interleaved: Value::Bool(false),
        }
    } else if relay_vision_marker_has_vision(provider, model) {
        ModelInfo {
            id: model.to_owned(),
            name: model.to_owned(),
            family: String::new(),
            provider_id: provider_id.clone(),
            reasoning: false,
            tool_call: true,
            attachment: true,
            temperature: false,
            structured_output: false,
            open_weights: false,
            input_modalities: vec!["text".to_owned(), "image".to_owned()],
            output_modalities: vec!["text".to_owned()],
            context_window: UNKNOWN_CONTEXT_WINDOW,
            max_output: 0,
            max_input: None,
            cost_input: 0.0,
            cost_output: 0.0,
            cost_cache_read: None,
            cost_cache_write: None,
            knowledge_cutoff: String::new(),
            release_date: String::new(),
            status: String::new(),
            interleaved: Value::Bool(false),
        }
    } else {
        return None;
    };
    if let Some(patch) = override_patch {
        apply_override_to_info(&mut info, patch);
    }
    Some(info)
}

/// `get_model_capabilities`: capability metadata from models.dev, builtin metadata, relay
/// vision markers and `model_overrides`. Returns `None` when neither catalog nor builtin knows
/// the model and no override applies.
pub fn get_model_capabilities(
    registry: &Value,
    provider: &str,
    model: &str,
    config: Option<&Value>,
) -> Option<ModelCapabilitiesInfo> {
    let _provider_id = provider_models_dev_id(provider, config)
        .or_else(|| (!provider.trim().is_empty()).then(|| provider.trim().to_owned()))?;
    let found = find_model_entry(registry, provider, model, config, true);
    let catalog_hit = found.is_some();
    let builtin = builtin_entry(provider, model);
    let unknown_base = !catalog_hit && builtin.is_none();
    let override_patch = override_for(provider, model, catalog_hit, config);

    // Raw catalog shape, or synthesize from builtin metadata.
    let mut raw: Map<String, Value> = if let Some((_, _, raw)) = &found {
        raw.as_object().cloned().unwrap_or_default()
    } else if let Some(entry) = builtin {
        let mut limit = Map::new();
        limit.insert("context".to_owned(), Value::from(entry.context_window));
        if let Some(output) = entry.max_output {
            limit.insert("output".to_owned(), Value::from(output));
        }
        if let Some(input) = entry.max_input {
            limit.insert("input".to_owned(), Value::from(input));
        }
        let mut modalities = Map::new();
        modalities.insert(
            "input".to_owned(),
            Value::Array(
                entry
                    .input_modalities
                    .iter()
                    .map(|item| Value::String((*item).to_owned()))
                    .collect(),
            ),
        );
        modalities.insert(
            "output".to_owned(),
            Value::Array(
                entry
                    .output_modalities
                    .iter()
                    .map(|item| Value::String((*item).to_owned()))
                    .collect(),
            ),
        );
        let mut object = Map::new();
        object.insert("limit".to_owned(), Value::Object(limit));
        object.insert("modalities".to_owned(), Value::Object(modalities));
        object.insert("tool_call".to_owned(), Value::Bool(entry.tool_call));
        object.insert("reasoning".to_owned(), Value::Bool(entry.reasoning));
        object.insert("family".to_owned(), Value::String(entry.family.to_owned()));
        object
    } else if override_patch.is_some() || relay_vision_marker_has_vision(provider, model) {
        let mut object = Map::new();
        object.insert(
            "limit".to_owned(),
            serde_json::json!({"context": UNKNOWN_CONTEXT_WINDOW}),
        );
        object.insert("tool_call".to_owned(), Value::Bool(true));
        if relay_vision_marker_has_vision(provider, model) {
            object.insert(
                "modalities".to_owned(),
                serde_json::json!({"input": ["text", "image"], "output": ["text"]}),
            );
        }
        object
    } else {
        return None;
    };
    let mut has_attachment_field = raw.contains_key("attachment");
    let mut has_modalities_field = raw.get("modalities").and_then(Value::as_object).is_some();
    let mut has_reasoning_field = raw.contains_key("reasoning");
    if let Some(patch) = override_patch {
        if let Some(context) = override_int(patch, "context_window") {
            raw.entry("limit".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(limit) = raw.get_mut("limit").and_then(Value::as_object_mut) {
                limit.insert("context".to_owned(), Value::from(context));
            }
        }
        if let Some(value) = patch.get("supports_tools").and_then(Value::as_bool) {
            raw.insert("tool_call".to_owned(), Value::Bool(value));
        }
        if let Some(value) = patch.get("supports_reasoning").and_then(Value::as_bool) {
            raw.insert("reasoning".to_owned(), Value::Bool(value));
            has_reasoning_field = true;
        }
        if let Some(value) = patch.get("supports_vision").and_then(Value::as_bool) {
            has_attachment_field = true;
            raw.insert("attachment".to_owned(), Value::Bool(value));
            let modalities = raw
                .entry("modalities".to_owned())
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(modalities_obj) = modalities.as_object_mut() {
                let mut inputs: Vec<Value> = modalities_obj
                    .get("input")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_else(|| vec![Value::String("text".to_owned())]);
                if value {
                    if !inputs.iter().any(|item| item.as_str() == Some("image")) {
                        inputs.push(Value::String("image".to_owned()));
                    }
                } else {
                    inputs.retain(|item| item.as_str() != Some("image"));
                }
                modalities_obj.insert("input".to_owned(), Value::Array(inputs));
                has_modalities_field = true;
            }
        }
        if let Some(family) = patch.get("model_family").and_then(Value::as_str) {
            raw.insert("family".to_owned(), Value::String(family.to_owned()));
        }
    }
    let raw_value = Value::Object(raw);
    let supports_tools = raw_value
        .get("tool_call")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_vision = if unknown_base && !has_attachment_field && !has_modalities_field {
        None
    } else {
        let from_modalities = raw_value
            .get("modalities")
            .and_then(Value::as_object)
            .and_then(|modalities| modalities.get("input"))
            .and_then(Value::as_array)
            .map(|items| items.iter().any(|item| item.as_str() == Some("image")));
        Some(from_modalities.unwrap_or_else(|| {
            raw_value
                .get("attachment")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        }))
    };
    let supports_reasoning = if unknown_base && !has_reasoning_field {
        None
    } else {
        Some(
            raw_value
                .get("reasoning")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )
    };
    Some(ModelCapabilitiesInfo {
        supports_tools,
        supports_vision,
        supports_reasoning,
        context_window: extract_limit(&raw_value, "context").unwrap_or(UNKNOWN_CONTEXT_WINDOW),
        max_output_tokens: extract_limit(&raw_value, "output"),
        model_family: raw_value
            .get("family")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    })
}

/// `lookup_models_dev_context`: explicit `model_overrides.context_window` wins; catalog
/// context (skipping zero) next; `_default` fills catalog misses.
pub fn lookup_context(
    registry: &Value,
    provider: &str,
    model: &str,
    config: Option<&Value>,
) -> Option<u64> {
    if let Some(patch) = explicit_model_override(provider, model, config)
        && let Some(context) = override_int(patch, "context_window")
    {
        return Some(context);
    }
    let catalog_ctx = find_model_entry(registry, provider, model, config, true)
        .and_then(|(_, _, raw)| extract_limit(raw, "context"));
    if catalog_ctx.is_some() {
        return catalog_ctx;
    }
    if builtin_entry(provider, model).is_some() {
        return builtin_model_info(provider, model).map(|info| info.context_window);
    }
    default_model_override(provider, config).and_then(|patch| override_int(patch, "context_window"))
}

fn should_hide_from_provider_catalog(provider: &str, model_id: &str) -> bool {
    let provider = provider.trim().to_lowercase();
    let id = model_id.trim().to_lowercase();
    matches!(provider.as_str(), "gemini" | "google")
        && matches!(
            id.as_str(),
            "gemma-4-31b-it"
                | "gemma-4-26b-it"
                | "gemma-4-26b-a4b-it"
                | "gemma-3-1b"
                | "gemma-3-1b-it"
                | "gemma-3-2b"
                | "gemma-3-2b-it"
                | "gemma-3-4b"
                | "gemma-3-4b-it"
                | "gemma-3-12b"
                | "gemma-3-12b-it"
                | "gemma-3-27b"
                | "gemma-3-27b-it"
                | "gemini-1.5-flash"
                | "gemini-1.5-pro"
                | "gemini-1.5-flash-8b"
                | "gemini-2.0-flash"
                | "gemini-2.0-flash-lite"
        )
}

fn noise_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)-tts\b|embedding|live-|-(preview|exp)-\d{2,4}[-_]|-image\b|-image-preview\b|-customtools\b",
        )
        .expect("valid noise regex")
    })
}

/// `list_provider_models`: registry model ids minus hidden/noise rows.
pub fn list_provider_models(
    registry: &Value,
    provider: &str,
    config: Option<&Value>,
) -> Vec<String> {
    let Some(models) = registry_models(registry, provider, config) else {
        return Vec::new();
    };
    models
        .iter()
        .filter(|(id, entry)| entry.is_object() && !should_hide_from_provider_catalog(provider, id))
        .map(|(id, _)| id.clone())
        .collect()
}

/// `list_agentic_models`: tool-calling, non-noise, non-hidden model ids.
pub fn list_agentic_models(
    registry: &Value,
    provider: &str,
    config: Option<&Value>,
) -> Vec<String> {
    let Some(models) = registry_models(registry, provider, config) else {
        return Vec::new();
    };
    models
        .iter()
        .filter(|(id, entry)| {
            entry.is_object()
                && !should_hide_from_provider_catalog(provider, id)
                && entry.get("tool_call").and_then(Value::as_bool) == Some(true)
                && !noise_regex().is_match(id)
        })
        .map(|(id, _)| id.clone())
        .collect()
}

/// Merge a provider's curated list with its models.dev agentic models when the provider is in
/// [`MODELS_DEV_PREFERRED`]; other providers stay curated-only.
pub fn merge_provider_catalog(
    registry: &Value,
    provider: &str,
    curated: &[String],
    config: Option<&Value>,
) -> Vec<String> {
    let provider_key = normalize_provider(provider);
    if !MODELS_DEV_PREFERRED.contains(&provider_key.as_str()) {
        return curated.to_vec();
    }
    let models_dev = list_agentic_models(registry, &provider_key, config);
    if models_dev.is_empty() {
        return curated.to_vec();
    }
    crate::catalog::merge_with_models_dev(curated, &models_dev)
}

/// `provider_models_dev_id` convenience used by dashboard rows.
pub fn provider_metadata(
    registry: &Value,
    provider: &str,
    config: Option<&Value>,
) -> Option<ProviderInfo> {
    get_provider_info(registry, provider, config)
}

/// Lookup helper exposed for pricing metadata: returns raw model entry value.
pub fn model_entry<'a>(
    registry: &'a Value,
    provider: &str,
    model: &str,
    config: Option<&Value>,
) -> Option<&'a Value> {
    find_model_entry(registry, provider, model, config, true).map(|(_, _, value)| value)
}

/// The parser used by callers that already hold a model id and raw entry.
pub fn parse_model_entry(model_id: &str, raw: &Value, provider_id: &str) -> ModelInfo {
    parse_model_info(model_id, raw, provider_id)
}

/// Provider parser exposed for callers holding a provider id and raw block.
pub fn parse_provider_entry(provider_id: &str, raw: &Value) -> ProviderInfo {
    parse_provider_info(provider_id, raw)
}
