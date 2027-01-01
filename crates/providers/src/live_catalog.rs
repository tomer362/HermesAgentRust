//! Live `/v1/models` discovery, provider-model disk cache and static fallback catalogs.
//!
//! Mirrors the bounded portion of `hermes_cli/models.py` (`provider_model_ids`,
//! `cached_provider_model_ids`, `fetch_api_models`, the provider models disk cache) and the
//! `model_catalog.py` manifest cache lifecycle. Live results are merged with the curated static
//! catalog through [`crate::catalog::merge_profile_catalog`]; an absent credential never probes,
//! an empty or failed probe never pins over a healthy cache, and entries are keyed by a credential
//! fingerprint so rotating a key invalidates the row.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use async_trait::async_trait;

use crate::auth_store::AuthStoreLock;
use crate::catalog;
use crate::models_dev;
use crate::provider_data;

/// Default provider-model cache TTL (upstream `_PROVIDER_MODELS_CACHE_TTL`).
pub const PROVIDER_MODELS_CACHE_TTL_SECONDS: f64 = 3600.0;
/// Manifest cache TTL (upstream `DEFAULT_TTL_MINUTES = 20`).
pub const CATALOG_MANIFEST_TTL_SECONDS: f64 = 20.0 * 60.0;
/// Stale entries older than this are not served when a live probe fails.
pub const PROVIDER_MODELS_STALE_MAX_SECONDS: f64 = 7.0 * 24.0 * 3600.0;
pub const DEFAULT_FETCH_TIMEOUT_SECONDS: f64 = 8.0;

/// One provider's cached model list.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct CatalogCacheEntry {
    pub fp: String,
    pub at: f64,
    pub models: Vec<String>,
    /// A curated fallback row is a placeholder for an outage, not an authoritative catalog.
    #[serde(default, skip_serializing_if = "is_false")]
    pub fallback: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Where the rows in a [`ProviderCatalogResult`] came from.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogSource {
    Live,
    Cache,
    Static,
}

impl CatalogSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Cache => "cache",
            Self::Static => "static",
        }
    }
}

/// Result of resolving one provider's model catalog.
#[derive(Clone, Debug, PartialEq)]
pub struct ProviderCatalogResult {
    pub provider: String,
    pub models: Vec<String>,
    pub source: CatalogSource,
    /// The live probe failed and a static/curated fallback is being served.
    pub fallback: bool,
    pub error: Option<String>,
}

/// `<profile>/provider_models_cache.json` (upstream `_provider_models_cache_path`).
pub fn provider_cache_path(profile_root: &Path) -> PathBuf {
    profile_root.join("provider_models_cache.json")
}

/// `<profile>/cache/model_catalog.json` (upstream `model_catalog._cache_path`).
pub fn manifest_cache_path(profile_root: &Path) -> PathBuf {
    profile_root.join("cache").join("model_catalog.json")
}

fn provider_cache_lock() -> &'static std::sync::Mutex<()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
}

fn load_provider_cache_unlocked(
    profile_root: &Path,
) -> std::collections::BTreeMap<String, CatalogCacheEntry> {
    let Ok(text) = std::fs::read_to_string(provider_cache_path(profile_root)) else {
        return Default::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

/// Read the whole provider-model cache, or an empty map on any error.
pub fn load_provider_cache(
    profile_root: &Path,
) -> std::collections::BTreeMap<String, CatalogCacheEntry> {
    let _guard = provider_cache_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    load_provider_cache_unlocked(profile_root)
}

fn save_provider_cache_unlocked(
    profile_root: &Path,
    cache: &std::collections::BTreeMap<String, CatalogCacheEntry>,
) {
    let path = provider_cache_path(profile_root);
    let Some(parent) = path.parent() else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(mut file) = tempfile::NamedTempFile::new_in(parent) else {
        return;
    };
    if serde_json::to_writer(&mut file, cache).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600));
    }
    let _ = file.persist(&path);
}

fn provider_cache_file_lock(profile_root: &Path) -> Option<AuthStoreLock> {
    AuthStoreLock::acquire_path(&provider_cache_path(profile_root)).ok()
}

/// Best-effort atomic save of the provider-model cache (owner-only on Unix). Serialized across
/// processes on the sibling `.lock` file beside `provider_models_cache.json`.
pub fn save_provider_cache(
    profile_root: &Path,
    cache: &std::collections::BTreeMap<String, CatalogCacheEntry>,
) {
    let _guard = provider_cache_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _file_lock = provider_cache_file_lock(profile_root);
    save_provider_cache_unlocked(profile_root, cache);
}

/// Store one cache row (read-modify-write under the shared provider-cache lock so concurrent
/// discovery workers cannot drop each other's rows).
pub fn store_cache_entry(profile_root: &Path, provider: &str, entry: CatalogCacheEntry) {
    let _guard = provider_cache_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _file_lock = provider_cache_file_lock(profile_root);
    let mut cache = load_provider_cache_unlocked(profile_root);
    cache.insert(provider.to_owned(), entry);
    save_provider_cache_unlocked(profile_root, &cache);
}

/// Clear the whole provider-model cache, or one provider's row (`clear_provider_models_cache`).
pub fn clear_provider_models_cache(profile_root: &Path, provider: Option<&str>) {
    let _guard = provider_cache_lock()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _file_lock = provider_cache_file_lock(profile_root);
    let Some(provider) = provider else {
        let _ = std::fs::remove_file(provider_cache_path(profile_root));
        return;
    };
    let mut cache = load_provider_cache_unlocked(profile_root);
    let normalized = normalized_cache_slug(provider);
    if cache.remove(&normalized).is_some() {
        save_provider_cache_unlocked(profile_root, &cache);
    }
}

/// A manifest cache entry `{version, providers}` validation (`_validate_manifest`).
pub fn validate_manifest(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let Some(version) = object
        .get("version")
        .and_then(|value| value.as_i64().filter(|_| !value.is_f64()))
    else {
        return false;
    };
    if version > 1 {
        return false;
    }
    let Some(providers) = object.get("providers").and_then(Value::as_object) else {
        return false;
    };
    providers.iter().all(|(_, block)| {
        block
            .get("models")
            .and_then(Value::as_array)
            .is_some_and(|models| {
                models.iter().all(|model| {
                    model
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !id.trim().is_empty())
                })
            })
    })
}

/// Read the manifest disk cache if it exists and is valid.
pub fn read_manifest_cache(profile_root: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(manifest_cache_path(profile_root)).ok()?;
    let value: Value = serde_json::from_str(&text).ok()?;
    validate_manifest(&value).then_some(value)
}

/// Write a validated manifest to `<profile>/cache/model_catalog.json` atomically.
pub fn write_manifest_cache(profile_root: &Path, manifest: &Value) -> bool {
    if !validate_manifest(manifest) {
        return false;
    }
    let path = manifest_cache_path(profile_root);
    let Some(parent) = path.parent() else {
        return false;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return false;
    }
    let Ok(mut file) = tempfile::NamedTempFile::new_in(parent) else {
        return false;
    };
    if serde_json::to_writer(&mut file, manifest).is_err() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = &mut file;
    file.persist(&path).is_ok()
}

/// Curated manifest ids for `provider` (`get_curated_nous_models` / OpenRouter rows).
pub fn manifest_provider_models(
    profile_root: &Path,
    provider: &str,
    mtime_now: f64,
) -> Option<Vec<String>> {
    let path = manifest_cache_path(profile_root);
    let metadata = std::fs::metadata(&path).ok()?;
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs_f64())?;
    if mtime_now - modified > CATALOG_MANIFEST_TTL_SECONDS {
        return None;
    }
    let manifest = read_manifest_cache(profile_root)?;
    let block = manifest.get("providers")?.get(provider)?;
    let models = block.get("models")?.as_array()?;
    let ids: Vec<String> = models
        .iter()
        .filter_map(|model| {
            model
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        })
        .collect();
    (!ids.is_empty()).then_some(ids)
}

fn normalized_cache_slug(provider: &str) -> String {
    if provider.trim().eq_ignore_ascii_case("ollama") {
        "ollama".to_owned()
    } else {
        catalog::normalize_provider(provider)
    }
}

fn sha256_prefix(text: &str) -> String {
    use sha2::Digest;
    let bytes = sha2::Sha256::digest(text.as_bytes());
    bytes[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn profile_env_secret(root: &Path, name: &str) -> Option<String> {
    let profile_env = hermes_config::credentials::ProfileEnv::load(root);
    profile_env
        .resolve(name, |variable| std::env::var(variable).ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Resolve a provider's catalog endpoint and credential for model discovery.
pub fn catalog_credentials(profile_root: &Path, provider: &str) -> (String, String, String) {
    let canonical = normalized_cache_slug(provider);
    let data = provider_data::resolve_provider_data(&canonical);
    let profile =
        crate::registry::route_profile(&canonical).or_else(|| crate::registry::profile(&canonical));
    let mut base_url = data
        .map(|data| data.base_url.to_owned())
        .or_else(|| profile.map(|profile| profile.base_url.to_owned()))
        .unwrap_or_default();
    if let Some(profile) = profile
        && let Some(url) = profile
            .route_base_url_env
            .and_then(|name| profile_env_secret(profile_root, name))
            .or_else(|| {
                profile
                    .aux_base_url_env
                    .and_then(|name| profile_env_secret(profile_root, name))
            })
    {
        base_url = url.trim_end_matches('/').to_owned();
    }
    match canonical.as_str() {
        "xai-oauth" => {
            if let Some(url) = profile_env_secret(profile_root, "HERMES_XAI_BASE_URL")
                .or_else(|| profile_env_secret(profile_root, "XAI_BASE_URL"))
            {
                base_url = url.trim_end_matches('/').to_owned();
            }
        }
        "qwen-oauth" => {
            if let Some(url) = profile_env_secret(profile_root, "HERMES_QWEN_BASE_URL") {
                base_url = url.trim_end_matches('/').to_owned();
            }
        }
        "minimax-oauth" => {
            if let Some(url) = profile_env_secret(profile_root, "HERMES_MINIMAX_BASE_URL") {
                base_url = url.trim_end_matches('/').to_owned();
            }
        }
        "nous" => {
            if let Some(url) = profile_env_secret(profile_root, "NOUS_INFERENCE_BASE_URL") {
                base_url = url.trim_end_matches('/').to_owned();
            }
        }
        "openai-codex" => {
            if let Some(url) = profile_env_secret(profile_root, "HERMES_CODEX_BASE_URL") {
                base_url = url.trim_end_matches('/').to_owned();
            }
        }
        _ => {}
    }
    let mut key = String::new();
    // 1. A pooled credential (read-only peek).
    if let Ok(pool) = crate::pool::Pool::load(
        profile_root,
        &canonical,
        crate::pool::Strategy::for_profile(profile_root, &canonical),
    ) && let Some(entry) = pool.peek(crate::pool::now())
    {
        key = entry.runtime_key().trim().to_owned();
        if let Some(url) = entry
            .inference_base_url
            .as_deref()
            .or(entry.base_url.as_deref())
            .map(str::trim)
            .filter(|url| !url.is_empty())
        {
            base_url = url.trim_end_matches('/').to_owned();
        }
    }
    // 2. Provider credentials in the flat auth store.
    if key.is_empty()
        && let Ok(document) = crate::oauth::store::read_document(profile_root)
        && let Some(state) = document
            .get("providers")
            .and_then(|providers| providers.get(&canonical))
    {
        let field = |object: &Value, names: &[&str]| {
            names.iter().find_map(|name| {
                object
                    .get(*name)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            })
        };
        key = field(
            state.get("tokens").unwrap_or(&Value::Null),
            &["access_token"],
        )
        .or_else(|| field(state, &["access_token", "agent_key"]))
        .unwrap_or_default();
    }
    // 3. Qwen CLI's borrowed token file (the pool/auth-store may hold only routing metadata).
    if key.is_empty() && canonical == "qwen-oauth" {
        let path = crate::oauth::qwen::auth_path();
        if let Ok(tokens) = crate::oauth::qwen::read_tokens(&path) {
            key = tokens
                .get("access_token")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .unwrap_or_default();
        }
    }
    // 4. Environment variables (`key_env` per profile data plus registry extras).
    if key.is_empty() {
        let mut variables: Vec<&str> = Vec::new();
        if let Some(profile) = profile {
            variables.push(profile.key_env);
            variables.extend(crate::registry::credential_envs(profile));
        }
        if let Some(data) = data {
            for name in data.env_vars {
                if (name.ends_with("_API_KEY")
                    || name.ends_with("_KEY")
                    || name.ends_with("_TOKEN"))
                    && !variables.contains(name)
                {
                    variables.push(name);
                }
            }
        }
        key = variables
            .into_iter()
            .find_map(|name| profile_env_secret(profile_root, name))
            .unwrap_or_default();
    }
    (base_url, key, canonical)
}

/// Credential fingerprint: values are hashed (never stored), so rotation invalidates the cache.
pub fn credential_fingerprint(profile_root: &Path, provider: &str) -> String {
    let (base_url, key, canonical) = catalog_credentials(profile_root, provider);
    sha256_prefix(&format!("{canonical}|{base_url}|{key}"))
}

/// The endpoint `/models` is fetched from.
fn confirmed_kimi_coding_url(base_url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(base_url) else {
        return false;
    };
    let path = url.path().trim_end_matches('/');
    url.scheme() == "https"
        && url.host_str() == Some("api.kimi.com")
        && matches!(url.port(), None | Some(443))
        && url.username().is_empty()
        && url.password().is_none()
        && matches!(path, "/coding" | "/coding/v1")
        && url.query().is_none()
        && url.fragment().is_none()
}

pub fn models_endpoint(provider: &str, base_url: &str, api_key: &str) -> Option<String> {
    let canonical = normalized_cache_slug(provider);
    let base = base_url.trim().trim_end_matches('/');
    if let Some(data) = provider_data::resolve_provider_data(&canonical)
        && !data.models_url.is_empty()
    {
        if matches!(canonical.as_str(), "commandcode" | "commandcode-anthropic")
            && !base.is_empty()
            && base != data.base_url.trim_end_matches('/')
        {
            return Some(format!("{base}/models"));
        }
        return Some(data.models_url.to_owned());
    }
    if base.is_empty() {
        return None;
    }
    let _ = api_key;
    if matches!(canonical.as_str(), "kimi-coding" | "kimi-coding-cn") {
        if confirmed_kimi_coding_url(base) {
            let base = if base.ends_with("/coding") {
                format!("{base}/v1")
            } else {
                base.to_owned()
            };
            return Some(format!("{base}/models"));
        }
        return Some(format!("{base}/models"));
    }
    let path = reqwest::Url::parse(base)
        .ok()
        .map(|url| url.path().trim_end_matches('/').to_owned());
    if path
        .as_deref()
        .is_some_and(|path| path.ends_with("/v1") || path.ends_with("/v4"))
        || canonical == "anthropic"
    {
        if canonical == "anthropic" && path.as_deref().is_some_and(|path| path.is_empty()) {
            return Some(format!("{base}/v1/models"));
        }
        return Some(format!("{base}/models"));
    }
    // A base URL rooted at an Anthropic-compatible `/anthropic` endpoint still serves a
    // root-level model listing; default to the OpenAI-style `{base}/models` otherwise.
    Some(format!("{base}/models"))
}

/// Provider-specific live model filters (`CommandCodeAnthropicProfile`, `MetaAIProfile`,
/// `KimiProfile.fetch_models`).
pub fn filter_models_for_provider(
    provider: &str,
    base_url: &str,
    models: Vec<String>,
) -> Vec<String> {
    let canonical = normalized_cache_slug(provider);
    match canonical.as_str() {
        "meta-ai" => models
            .into_iter()
            .filter(|model| !model.starts_with("muse-image-") && !model.starts_with("muse-voice-"))
            .collect(),
        "commandcode-anthropic" => models
            .into_iter()
            .filter(|model| model.starts_with("claude-"))
            .collect(),
        "kimi-coding" | "kimi-coding-cn" => {
            if confirmed_kimi_coding_url(base_url.trim().trim_end_matches('/')) {
                models
            } else {
                models
                    .into_iter()
                    .filter(|model| !model.trim().eq_ignore_ascii_case("k3"))
                    .collect()
            }
        }
        _ => models,
    }
}

fn next_anthropic_cursor(
    payload: &Value,
    seen: &mut std::collections::BTreeSet<String>,
) -> Option<String> {
    if payload.get("has_more").and_then(Value::as_bool) != Some(true) {
        return None;
    }
    let last_id = payload
        .get("last_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|id| !id.is_empty())?
        .to_owned();
    seen.insert(last_id.clone()).then_some(last_id)
}

async fn fetch_anthropic_models(
    client: &reqwest::Client,
    endpoint: &str,
    api_key: &str,
) -> Result<Vec<String>, String> {
    const MAX_PAGES: usize = 12;
    let mut ids: Vec<String> = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_PAGES {
        let mut url = reqwest::Url::parse(endpoint)
            .map_err(|_| "invalid model listing endpoint".to_owned())?;
        if let Some(cursor) = cursor.as_deref() {
            url.query_pairs_mut().append_pair("after_id", cursor);
        }
        let mut request = client
            .get(url)
            .header("Accept", "application/json")
            .header("anthropic-version", "2023-06-01");
        if !api_key.trim().is_empty() {
            request = request.header("x-api-key", api_key.trim());
        }
        let response = request.send().await.map_err(|error| {
            let mut text = error.to_string();
            if let Some(url) = error.url() {
                text = text.replace(url.as_str(), "<provider>");
            }
            text
        })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(format!("model listing returned HTTP {status}"));
        }
        let body = response.text().await.map_err(|error| error.to_string())?;
        let payload: Value =
            serde_json::from_str(&body).map_err(|_| "model listing was not JSON".to_owned())?;
        for id in parse_models_payload(&payload) {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        cursor = next_anthropic_cursor(&payload, &mut seen);
        if cursor.is_none() {
            break;
        }
    }
    Ok(ids)
}

/// Parse a `/models` payload into chat model ids.
///
/// Accepts the OpenAI/OpenRouter `{data: [{id}]}`, Anthropic `{data: [{id}]}`, `{models: [...]}`
/// and bare-array shapes; generation models are filtered through the shared catalog helper.
pub fn parse_models_payload(payload: &Value) -> Vec<String> {
    let rows: Vec<Value> = if let Some(data) = payload.get("data").and_then(Value::as_array) {
        data.clone()
    } else if let Some(models) = payload.get("models").and_then(Value::as_array) {
        models.clone()
    } else if let Some(items) = payload.as_array() {
        items.clone()
    } else {
        Vec::new()
    };
    let mut ids = Vec::new();
    for row in rows {
        let item = match &row {
            Value::String(id) => serde_json::json!({"id": id}),
            Value::Object(_) => row,
            _ => continue,
        };
        let id = item
            .get("id")
            .or_else(|| item.get("name"))
            .or_else(|| item.get("slug"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        let Some(id) = id else {
            continue;
        };
        if catalog::catalog_item_is_generation(&item) || catalog::is_known_non_chat_model(&id) {
            continue;
        }
        if !ids
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(&id))
        {
            ids.push(id);
        }
    }
    ids
}

fn client(timeout_seconds: f64) -> Result<reqwest::Client, String> {
    let seconds = if timeout_seconds.is_finite() && timeout_seconds > 0.0 {
        timeout_seconds
    } else {
        DEFAULT_FETCH_TIMEOUT_SECONDS
    };
    reqwest::Client::builder()
        .timeout(Duration::from_secs_f64(seconds))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| error.to_string())
}

/// `fetch_api_models`: GET the provider's model listing and parse ids.
pub async fn fetch_api_models(
    provider: &str,
    base_url: &str,
    api_key: &str,
    timeout_seconds: f64,
) -> Result<Vec<String>, String> {
    let Some(endpoint) = models_endpoint(provider, base_url, api_key) else {
        return Err("no base URL for model discovery".to_owned());
    };
    let client = client(timeout_seconds)?;
    let canonical = normalized_cache_slug(provider);
    if canonical == "anthropic" {
        let ids = filter_models_for_provider(
            &canonical,
            base_url,
            fetch_anthropic_models(&client, &endpoint, api_key).await?,
        );
        if ids.is_empty() {
            return Err("model listing carried no chat models".to_owned());
        }
        return Ok(ids);
    }
    let mut request = client.get(&endpoint).header("Accept", "application/json");
    if !api_key.trim().is_empty()
        && !matches!(canonical.as_str(), "commandcode" | "commandcode-anthropic")
    {
        request = request.bearer_auth(api_key.trim());
    }
    let response = request.send().await.map_err(|error| {
        let mut text = error.to_string();
        if let Some(url) = error.url() {
            text = text.replace(url.as_str(), "<provider>");
        }
        text
    })?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("model listing returned HTTP {status}"));
    }
    let body = response.text().await.map_err(|error| error.to_string())?;
    let payload: Value =
        serde_json::from_str(&body).map_err(|_| "model listing was not JSON".to_owned())?;
    let ids = parse_models_payload(&payload);
    // The Router profile's live listing also seeds the Responses reasoning-effort map.
    if canonical == "router" {
        let _ = crate::request_policy::seed_router_efforts(&payload);
    }
    let ids = filter_models_for_provider(&canonical, base_url, ids);
    if ids.is_empty() {
        return Err("model listing carried no chat models".to_owned());
    }
    Ok(ids)
}

/// Injectable live provider model-listing probe seam. Tests inject a deterministic fixture or
/// loopback probe; production uses [`HttpModelListingProbe`].
#[async_trait]
pub trait ModelListingProbe: Send + Sync {
    async fn fetch(
        &self,
        provider: &str,
        base_url: &str,
        api_key: &str,
        timeout_seconds: f64,
    ) -> Result<Vec<String>, String>;
}

/// Default HTTP `/models` probe.
#[derive(Clone, Copy, Debug, Default)]
pub struct HttpModelListingProbe;

#[async_trait]
impl ModelListingProbe for HttpModelListingProbe {
    async fn fetch(
        &self,
        provider: &str,
        base_url: &str,
        api_key: &str,
        timeout_seconds: f64,
    ) -> Result<Vec<String>, String> {
        fetch_api_models(provider, base_url, api_key, timeout_seconds).await
    }
}

/// Curated fallback list for a provider (static catalog row, else profile fallback models).
pub fn static_fallback_models(provider: &str) -> Vec<String> {
    let canonical = catalog::normalize_provider(provider);
    let curated = catalog::static_catalog(&canonical);
    if !curated.is_empty() {
        return curated.iter().map(|model| (*model).to_owned()).collect();
    }
    catalog::fallback_models(&canonical)
        .iter()
        .map(|model| (*model).to_owned())
        .collect()
}

/// Resolve and cache one provider's model catalog using the HTTP probe.
pub async fn provider_model_ids(
    profile_root: &Path,
    provider: &str,
    force_refresh: bool,
) -> ProviderCatalogResult {
    provider_model_ids_with_probe(
        profile_root,
        provider,
        force_refresh,
        &HttpModelListingProbe,
    )
    .await
}

/// Resolve and cache one provider's model catalog with an injected probe. Static/fallback
/// results are merged with the profile's cached models.dev registry for preferred providers
/// (no network I/O; the cache-only load returns `{}` when absent).
pub async fn provider_model_ids_with_probe(
    profile_root: &Path,
    provider: &str,
    force_refresh: bool,
    probe: &dyn ModelListingProbe,
) -> ProviderCatalogResult {
    let canonical = normalized_cache_slug(provider);
    let fingerprint = credential_fingerprint(profile_root, provider);
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    let cache = load_provider_cache(profile_root);
    let existing = cache.get(&canonical).cloned();

    if !force_refresh
        && let Some(entry) = &existing
        && entry.fp == fingerprint
    {
        let age = now - entry.at;
        let ttl = if entry.fallback {
            60.0
        } else {
            PROVIDER_MODELS_CACHE_TTL_SECONDS
        };
        if (0.0..ttl).contains(&age) {
            return ProviderCatalogResult {
                provider: canonical,
                models: entry.models.clone(),
                source: CatalogSource::Cache,
                fallback: entry.fallback,
                error: None,
            };
        }
    }

    let (base_url, key, _) = catalog_credentials(profile_root, provider);
    let supports_listing = provider_data::resolve_provider_data(&canonical)
        .is_some_and(|data| data.capabilities.supports_model_listing);
    let maybe_skip = matches!(canonical.as_str(), "openai-codex" | "custom") || !supports_listing;
    let live = if maybe_skip || key.trim().is_empty() || base_url.trim().is_empty() {
        None
    } else {
        match probe
            .fetch(&canonical, &base_url, &key, DEFAULT_FETCH_TIMEOUT_SECONDS)
            .await
        {
            Ok(models) => Some(models),
            Err(error) => {
                let curated = static_fallback_models(&canonical);
                if let Some(entry) = &existing
                    && entry.fp == fingerprint
                    && now - entry.at <= PROVIDER_MODELS_STALE_MAX_SECONDS
                {
                    return ProviderCatalogResult {
                        provider: canonical,
                        models: entry.models.clone(),
                        source: CatalogSource::Cache,
                        fallback: true,
                        error: Some(error),
                    };
                }
                let registry = models_dev::load_models_dev(profile_root, None, now, false);
                let curated =
                    models_dev::merge_provider_catalog(&registry, &canonical, &curated, None);
                if !curated.is_empty() {
                    store_cache_entry(
                        profile_root,
                        &canonical,
                        CatalogCacheEntry {
                            fp: fingerprint.clone(),
                            at: now,
                            models: curated.clone(),
                            fallback: true,
                        },
                    );
                }
                return ProviderCatalogResult {
                    provider: canonical,
                    models: curated,
                    source: CatalogSource::Static,
                    fallback: true,
                    error: Some(error),
                };
            }
        }
    };

    let curated = static_fallback_models(&canonical);
    let curated_refs: Vec<&str> = curated.iter().map(String::as_str).collect();
    let live_ref = live.as_deref();
    let merged = catalog::merge_profile_catalog(&canonical, &curated_refs, live_ref);
    let mut models = merged.unwrap_or_else(|| {
        if let Some(entry) = &existing
            && entry.fp == fingerprint
            && now - entry.at <= PROVIDER_MODELS_STALE_MAX_SECONDS
        {
            entry.models.clone()
        } else {
            curated.clone()
        }
    });
    if live.is_none() {
        let registry = models_dev::load_models_dev(profile_root, None, now, false);
        models = models_dev::merge_provider_catalog(&registry, &canonical, &models, None);
    }
    let source = if live.is_some() {
        CatalogSource::Live
    } else {
        CatalogSource::Static
    };
    let fallback = live.is_none();
    if !models.is_empty() {
        store_cache_entry(
            profile_root,
            &canonical,
            CatalogCacheEntry {
                fp: fingerprint,
                at: now,
                models: models.clone(),
                fallback,
            },
        );
    }
    ProviderCatalogResult {
        provider: canonical,
        models,
        source,
        fallback,
        error: None,
    }
}

#[cfg(test)]
mod tests;
