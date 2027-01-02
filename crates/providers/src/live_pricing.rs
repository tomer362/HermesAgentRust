//! Live model-catalog pricing fetchers (`hermes_cli/models_pricing.py`).
//!
//! OpenRouter-compatible `/v1/models` pricing (OpenRouter + Nous Portal sale chrome), Vercel AI
//! Gateway, Kilo Gateway, Novita and DeepInfra catalog adapters share the process-local
//! [`PricingCache`] (per endpoint + credential fingerprint, bounded failed-fetch TTL). Network
//! fetching is behind the injectable [`PricingJsonSource`] seam; tests use fixtures or loopback
//! HTTP. Fireworks pricing comes from the models.dev registry (`pricing::models_dev_pricing`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use hermes_runtime::clock::{Clock, SystemClock};
use serde_json::Value;

use crate::background::{BackgroundWorker, ThreadWorker};
pub use crate::pricing::UsageBasis;
use crate::pricing::{self, PricingCache, PricingEntry};

/// Default live catalog fetch timeout (`fetch_models_with_pricing(timeout=8.0)`).
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 8.0;
/// How long an authenticated Nous catalog stays trusted (`_NOUS_CATALOG_TTL_SECONDS`).
pub const NOUS_CATALOG_TTL_SECONDS: f64 = 300.0;
/// Daily background pricing refresh cadence.
pub const DAILY_PRICING_REFRESH_SECONDS: f64 = 24.0 * 3600.0;

/// Providers with a live pricing fetcher (Fireworks is served from models.dev).
pub const LIVE_PRICING_PROVIDERS: &[&str] = &[
    "openrouter",
    "nous",
    "ai-gateway",
    "novita",
    "kilocode",
    "deepinfra",
];

pub fn supports_live_pricing(provider: &str) -> bool {
    let normalized = crate::catalog::normalize_provider(provider);
    LIVE_PRICING_PROVIDERS.contains(&normalized.as_str())
}

/// Injectable JSON GET seam for live pricing catalogs.
#[async_trait]
pub trait PricingJsonSource: Send + Sync {
    async fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout_seconds: f64,
    ) -> Result<Value, String>;
}

/// Default bounded HTTP JSON source (no redirects, timeout, HTTPS or loopback HTTP only).
#[derive(Clone, Copy, Debug, Default)]
pub struct HttpPricingJsonSource;

fn url_allowed(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else {
        return false;
    };
    if parsed.scheme() == "https" {
        return parsed.host_str().is_some();
    }
    if parsed.scheme() != "http" {
        return false;
    }
    parsed.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    })
}

#[async_trait]
impl PricingJsonSource for HttpPricingJsonSource {
    async fn get_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        timeout_seconds: f64,
    ) -> Result<Value, String> {
        if !url_allowed(url) {
            return Err("pricing catalog URL must be HTTPS or loopback HTTP".to_owned());
        }
        let timeout = if timeout_seconds.is_finite() && timeout_seconds > 0.0 {
            timeout_seconds
        } else {
            DEFAULT_TIMEOUT_SECONDS
        };
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs_f64(timeout))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| error.to_string())?;
        let mut request = client.get(url).header("Accept", "application/json");
        for (name, value) in headers {
            request = request.header(name, value);
        }
        let response = request.send().await.map_err(|error| {
            let error = error.without_url();
            let mut text = error.to_string();
            if let Some(source) = std::error::Error::source(&error) {
                text.push_str(&format!(": {source}"));
            }
            text
        })?;
        let status = response.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(format!("pricing catalog returned HTTP {status}"));
        }
        let body = response.bytes().await.map_err(|error| error.to_string())?;
        serde_json::from_slice(&body).map_err(|_| "pricing catalog was not JSON".to_owned())
    }
}

/// OpenRouter `/v1/models` pricing (`prompt`/`completion` per-token strings).
pub fn parse_openrouter_payload(payload: &Value) -> BTreeMap<String, PricingEntry> {
    pricing::parse_pricing_payload(payload, "prompt", "completion", false)
}

/// Nous Portal `/v1/models` pricing with sale chrome (`pricing.original`, `billing_mode`,
/// `usage_multiplier`, display name, tools/generation flags).
pub fn parse_nous_payload(payload: &Value) -> BTreeMap<String, PricingEntry> {
    pricing::parse_pricing_payload(payload, "prompt", "completion", true)
}

/// Top-level `usage_basis` (`{"model_id", "name"}`) on a Nous Portal catalog payload, sanitized
/// for display. Only Nous catalogs carry one; malformed/absent values return `None`.
pub fn parse_nous_usage_basis(payload: &Value) -> Option<UsageBasis> {
    payload
        .get("usage_basis")
        .and_then(pricing::sanitize_usage_basis)
}

/// Vercel AI Gateway `/v1/models` pricing (`input`/`output` translated to prompt/completion).
pub fn parse_ai_gateway_payload(payload: &Value) -> BTreeMap<String, PricingEntry> {
    pricing::parse_pricing_payload(payload, "input", "output", false)
}

/// Kilo Gateway pricing: free rows zero their rates, `-1` "varies" sentinels drop the row.
pub fn parse_kilocode_payload(payload: &Value) -> BTreeMap<String, PricingEntry> {
    let mut result = BTreeMap::new();
    for item in payload
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(id) = object
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(pricing) = object.get("pricing").and_then(Value::as_object) else {
            continue;
        };
        let mut entry =
            pricing::pricing_entry(&Value::Object(pricing.clone()), "prompt", "completion");
        if object.get("isFree").and_then(Value::as_bool) == Some(true) {
            entry.prompt = "0".to_owned();
            entry.completion = "0".to_owned();
            entry.input_cache_read = None;
            entry.is_free = Some(true);
        }
        if pricing::price_float(&Value::String(entry.prompt.clone()), false).is_none()
            || pricing::price_float(&Value::String(entry.completion.clone()), false).is_none()
        {
            continue;
        }
        result.insert(id.to_owned(), entry);
    }
    result
}

/// Novita `/v1/models` pricing: `input_token_price_per_m` / `output_token_price_per_m` are in
/// units of 0.0001 USD per million tokens.
pub fn parse_novita_payload(payload: &Value) -> BTreeMap<String, PricingEntry> {
    let mut result = BTreeMap::new();
    for item in payload
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(id) = object
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let input = object
            .get("input_token_price_per_m")
            .and_then(Value::as_f64);
        let output = object
            .get("output_token_price_per_m")
            .and_then(Value::as_f64);
        if input.is_none() && output.is_none() {
            continue;
        }
        let per_mtok = |value: Option<f64>| pricing::per_token(value.unwrap_or(0.0) / 10_000.0);
        result.insert(
            id.to_owned(),
            PricingEntry {
                prompt: per_mtok(input),
                completion: per_mtok(output),
                ..PricingEntry::default()
            },
        );
    }
    result
}

/// DeepInfra catalog pricing from `metadata.pricing` (`input_tokens`/`output_tokens`/
/// `cache_read_tokens` are USD per million tokens). Only chat-surface rows are kept.
pub fn parse_deepinfra_payload(payload: &Value) -> BTreeMap<String, PricingEntry> {
    const EXCLUDES: &[&str] = &[
        "embed",
        "rerank",
        "whisper",
        "stable-diffusion",
        "flux",
        "sdxl",
        "tts",
        "bark",
        "speech",
        "image-gen",
        "clip",
        "vit-",
        "dpt-",
    ];
    let rows = payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.as_array())
        .cloned()
        .unwrap_or_default();
    let mut result = BTreeMap::new();
    for item in rows {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(id) = object
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(metadata) = object.get("metadata").and_then(Value::as_object) else {
            continue;
        };
        let tags: Vec<String> = metadata
            .get("tags")
            .and_then(Value::as_array)
            .map(|tags| {
                tags.iter()
                    .filter_map(Value::as_str)
                    .map(|tag| tag.trim().to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();
        let surface_tags = ["chat", "embed", "image-gen", "tts", "stt", "video-gen"];
        let has_surface = tags.iter().any(|tag| surface_tags.contains(&tag.as_str()));
        if has_surface {
            if !tags.iter().any(|tag| tag == "chat") {
                continue;
            }
        } else {
            let lower = id.to_ascii_lowercase();
            if EXCLUDES.iter().any(|needle| lower.contains(needle)) {
                continue;
            }
        }
        let Some(cost) = metadata.get("pricing").and_then(Value::as_object) else {
            continue;
        };
        let text = |key: &str| {
            cost.get(key)
                .and_then(|value| match value {
                    Value::Number(number) => number.as_f64(),
                    Value::String(text) => text.trim().parse::<f64>().ok(),
                    _ => None,
                })
                .filter(|value| value.is_finite() && *value >= 0.0)
                .map(pricing::per_token)
        };
        let prompt = text("input_tokens");
        let completion = text("output_tokens");
        if prompt.is_none() && completion.is_none() {
            continue;
        }
        let input_cache_read = text("cache_read_tokens");
        result.insert(
            id.to_owned(),
            PricingEntry {
                prompt: prompt.unwrap_or_default(),
                completion: completion.unwrap_or_default(),
                input_cache_read,
                ..PricingEntry::default()
            },
        );
    }
    result
}

fn strip_trailing_v1(url: &str) -> &str {
    let trimmed = url.trim().trim_end_matches('/');
    trimmed.strip_suffix("/v1").unwrap_or(trimmed)
}

fn catalog_request(
    provider: &str,
    base_url: &str,
    api_key: &str,
) -> Option<(String, Vec<(String, String)>)> {
    let base = base_url.trim().trim_end_matches('/');
    let mut headers = vec![("Accept".to_owned(), "application/json".to_owned())];
    let key = api_key.trim();
    let url = match provider {
        "openrouter" => {
            if !key.is_empty() {
                headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
            }
            let base = if base.is_empty() {
                "https://openrouter.ai/api"
            } else {
                base
            };
            let root = strip_trailing_v1(base);
            format!("{root}/v1/models")
        }
        "nous" => {
            if !key.is_empty() {
                headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
            }
            let base = if base.is_empty() {
                "https://inference-api.nousresearch.com"
            } else {
                base
            };
            format!("{}/v1/models", strip_trailing_v1(base))
        }
        "ai-gateway" => {
            let base = if base.is_empty() {
                "https://ai-gateway.vercel.sh/v1"
            } else {
                base
            };
            format!("{base}/models")
        }
        "novita" => {
            if key.is_empty() {
                return None;
            }
            headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
            let base = if base.is_empty() {
                "https://api.novita.ai/openai/v1"
            } else {
                base
            };
            format!("{base}/models")
        }
        "kilocode" => {
            if !key.is_empty() {
                headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
            }
            let base = if base.is_empty() {
                "https://api.kilo.ai/api/gateway"
            } else {
                base
            };
            format!("{base}/models")
        }
        "deepinfra" => {
            if !key.is_empty() {
                headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
            }
            let base = if base.is_empty() {
                "https://api.deepinfra.com/v1/openai"
            } else {
                base
            };
            format!("{base}/models?filter=true&sort_by=hermes")
        }
        _ => return None,
    };
    Some((url, headers))
}

fn parse_for_provider(provider: &str, payload: &Value) -> BTreeMap<String, PricingEntry> {
    match provider {
        "openrouter" => parse_openrouter_payload(payload),
        "nous" => parse_nous_payload(payload),
        "ai-gateway" => parse_ai_gateway_payload(payload),
        "novita" => parse_novita_payload(payload),
        "kilocode" => parse_kilocode_payload(payload),
        "deepinfra" => parse_deepinfra_payload(payload),
        _ => BTreeMap::new(),
    }
}

/// Fetch-or-cache one provider's live pricing catalog through an injected JSON source and cache.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_provider_pricing_with(
    source: &dyn PricingJsonSource,
    cache: &PricingCache,
    provider: &str,
    base_url: &str,
    api_key: &str,
    timeout_seconds: f64,
    force_refresh: bool,
    now: f64,
) -> BTreeMap<String, PricingEntry> {
    let canonical = crate::catalog::normalize_provider(provider);
    if !supports_live_pricing(&canonical) {
        return BTreeMap::new();
    }
    let Some((url, headers)) = catalog_request(&canonical, base_url, api_key) else {
        return BTreeMap::new();
    };
    // Cache identity is the request root (endpoint origin/path) plus credential fingerprint.
    let scope = url
        .split('?')
        .next()
        .unwrap_or(&url)
        .trim_end_matches("/models")
        .to_owned();
    if !force_refresh && let Some(cached) = cache.get(&scope, api_key, now) {
        return cached;
    }
    let (rows, usage_basis) = match source.get_json(&url, &headers, timeout_seconds).await {
        Ok(payload) => {
            let rows = parse_for_provider(&canonical, &payload);
            let usage_basis = (canonical == "nous")
                .then(|| parse_nous_usage_basis(&payload))
                .flatten();
            (rows, usage_basis)
        }
        Err(_) => (BTreeMap::new(), None),
    };
    let ttl = (canonical == "nous").then_some(NOUS_CATALOG_TTL_SECONDS);
    cache.store_with_usage_basis(&scope, api_key, rows, usage_basis, now, ttl)
}

/// Nous Portal org-policy JWT claim (`policy_present`): `None` when the token is absent,
/// unreadable or an older mint without the claim (unknown must not read as "no policy").
pub fn nous_policy_present_from_state(state: Option<&Value>) -> Option<bool> {
    let token = state?
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|token| !token.is_empty())?;
    let payload = token.split('.').nth(1)?;
    let bytes =
        base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, payload).ok()?;
    let claims: Value = serde_json::from_slice(&bytes).ok()?;
    match claims.get("policy_present")? {
        Value::Bool(value) => Some(*value),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" => Some(true),
            "false" | "0" | "no" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

/// `nous_policy_present`: the profile's stored Nous Portal OAuth block decides whether the org's
/// model/provider policy filter applies.
pub fn nous_policy_present(profile_root: &Path) -> Option<bool> {
    let state = crate::oauth::store::load_provider_state(profile_root, "nous")?;
    nous_policy_present_from_state(Some(&state))
}

/// `restrict_to_nous_policy`: narrow `model_ids` to the org allowlist preserving order; a
/// `:free` sibling stays when its base id is allowed. `rescue_empty` returns the sorted allowlist
/// itself when the curated manifest lacks every allowed id (an empty allowlist read means "no
/// filter", not "nothing reachable").
pub fn restrict_to_nous_policy(
    model_ids: &[String],
    allowed: Option<&BTreeSet<String>>,
    rescue_empty: bool,
) -> Vec<String> {
    let Some(allowed) = allowed.filter(|allowed| !allowed.is_empty()) else {
        return model_ids.to_vec();
    };
    let kept: Vec<String> = model_ids
        .iter()
        .filter(|id| {
            allowed.contains(id.as_str())
                || id
                    .split_once(':')
                    .is_some_and(|(base, _)| allowed.contains(base))
        })
        .cloned()
        .collect();
    if rescue_empty && kept.is_empty() && allowed.len() <= 64 {
        return allowed.iter().cloned().collect();
    }
    kept
}

/// Mirror a successful provider catalog into `<profile>/cache/live_pricing_cache.json` (keyed by
/// endpoint scope + credential fingerprint). Empty/failed catalogs and dead profile homes are
/// skipped; Nous catalogs retain their top-level `usage_basis` and 300 s TTL.
pub fn persist_catalog_mirror(
    cache: &PricingCache,
    profile_root: &Path,
    provider: &str,
    base_url: &str,
    api_key: &str,
    rows: &BTreeMap<String, PricingEntry>,
    now: f64,
) -> bool {
    if rows.is_empty() {
        return false;
    }
    let canonical = crate::catalog::normalize_provider(provider);
    let Some(scope) = pricing_cache_scope(&canonical, base_url, api_key) else {
        return false;
    };
    let basis = (canonical == "nous")
        .then(|| cache.get_usage_basis(&scope, api_key, now))
        .flatten();
    let ttl = (canonical == "nous").then_some(NOUS_CATALOG_TTL_SECONDS);
    crate::pricing_mirror::store_catalog(
        profile_root,
        &scope,
        api_key,
        rows,
        basis.as_ref(),
        now,
        ttl,
    )
}

/// Fetch-or-cache one provider's live pricing catalog and mirror a successful non-empty result
/// into the profile's cross-process disk cache.
#[allow(clippy::too_many_arguments)]
pub async fn fetch_provider_pricing_for_profile_with(
    source: &dyn PricingJsonSource,
    cache: &PricingCache,
    profile_root: &Path,
    provider: &str,
    base_url: &str,
    api_key: &str,
    timeout_seconds: f64,
    force_refresh: bool,
    now: f64,
) -> BTreeMap<String, PricingEntry> {
    let rows = fetch_provider_pricing_with(
        source,
        cache,
        provider,
        base_url,
        api_key,
        timeout_seconds,
        force_refresh,
        now,
    )
    .await;
    if !rows.is_empty() {
        persist_catalog_mirror(cache, profile_root, provider, base_url, api_key, &rows, now);
    }
    rows
}

fn hydrate_from_mirror(
    cache: &PricingCache,
    profile_root: &Path,
    scope: &str,
    api_key: &str,
    now: f64,
) -> Option<crate::pricing_mirror::MirroredCatalog> {
    let mirrored = crate::pricing_mirror::load_catalog(profile_root, scope, api_key, now)?;
    cache.store_with_usage_basis(
        scope,
        api_key,
        mirrored.rows.clone(),
        mirrored.usage_basis.clone(),
        now,
        Some(mirrored.ttl_remaining),
    );
    Some(mirrored)
}

/// Cached-only live pricing for a provider without any network I/O, falling back to the
/// profile's cross-process disk mirror on a process-cache miss and hydrating the process cache
/// with the mirrored entry's remaining lifetime.
pub fn peek_provider_pricing_for_profile_with(
    cache: &PricingCache,
    profile_root: &Path,
    provider: &str,
    base_url: &str,
    api_key: &str,
    now: f64,
) -> BTreeMap<String, PricingEntry> {
    let canonical = crate::catalog::normalize_provider(provider);
    if !supports_live_pricing(&canonical) {
        return BTreeMap::new();
    }
    let Some(scope) = pricing_cache_scope(&canonical, base_url, api_key) else {
        return BTreeMap::new();
    };
    if let Some(rows) = cache.get(&scope, api_key, now) {
        // Includes cached failed (empty) fetches: respect their failure TTL over stale disk rows.
        return rows;
    }
    if let Some(mirrored) = hydrate_from_mirror(cache, profile_root, &scope, api_key, now) {
        return mirrored.rows;
    }
    BTreeMap::new()
}

/// Cached-only live pricing for a provider using the shared process cache plus the profile's
/// disk mirror.
pub fn peek_provider_pricing_for_profile(
    profile_root: &Path,
    provider: &str,
    base_url: &str,
    api_key: &str,
    now: f64,
) -> BTreeMap<String, PricingEntry> {
    peek_provider_pricing_for_profile_with(
        global_cache(),
        profile_root,
        provider,
        base_url,
        api_key,
        now,
    )
}

/// Cached-only top-level `usage_basis` for a provider with process-cache + disk-mirror fallback.
/// Only the Nous catalog retains one.
pub fn peek_provider_usage_basis_for_profile_with(
    cache: &PricingCache,
    profile_root: &Path,
    provider: &str,
    base_url: &str,
    api_key: &str,
    now: f64,
) -> Option<UsageBasis> {
    if crate::catalog::normalize_provider(provider) != "nous" {
        return None;
    }
    let scope = pricing_cache_scope("nous", base_url, api_key)?;
    if cache.get(&scope, api_key, now).is_some() {
        return cache.get_usage_basis(&scope, api_key, now);
    }
    hydrate_from_mirror(cache, profile_root, &scope, api_key, now)
        .and_then(|entry| entry.usage_basis)
}

/// Profile-aware cached-only Nous catalog `usage_basis` using the shared process cache.
pub fn peek_provider_usage_basis_for_profile(
    profile_root: &Path,
    provider: &str,
    base_url: &str,
    api_key: &str,
    now: f64,
) -> Option<UsageBasis> {
    peek_provider_usage_basis_for_profile_with(
        global_cache(),
        profile_root,
        provider,
        base_url,
        api_key,
        now,
    )
}

/// Remove the profile's live pricing disk mirror (explicit `--refresh` cache bust).
pub fn clear_pricing_disk_mirror(profile_root: &Path) -> bool {
    crate::pricing_mirror::clear_catalog(profile_root)
}

/// Fetch the Nous Portal catalog with a credential and return the allowed model ids when the
/// org policy is present (`nous_policy_allowed_ids`). The catalog is cached under the same
/// endpoint+credential scope and 300s TTL as live pricing; on a process-cache miss the profile's
/// disk mirror answers without dialing unless `force_refresh` is set.
#[allow(clippy::too_many_arguments)]
pub async fn nous_policy_allowed_ids_with(
    source: &dyn PricingJsonSource,
    cache: &PricingCache,
    profile_root: &Path,
    base_url: &str,
    api_key: &str,
    timeout_seconds: f64,
    force_refresh: bool,
    now: f64,
) -> Option<BTreeSet<String>> {
    if nous_policy_present(profile_root) != Some(true) {
        return None;
    }
    let rows = if force_refresh {
        fetch_provider_pricing_for_profile_with(
            source,
            cache,
            profile_root,
            "nous",
            base_url,
            api_key,
            timeout_seconds,
            true,
            now,
        )
        .await
    } else {
        let cached = peek_provider_pricing_for_profile_with(
            cache,
            profile_root,
            "nous",
            base_url,
            api_key,
            now,
        );
        if cached.is_empty() {
            fetch_provider_pricing_for_profile_with(
                source,
                cache,
                profile_root,
                "nous",
                base_url,
                api_key,
                timeout_seconds,
                false,
                now,
            )
            .await
        } else {
            cached
        }
    };
    let ids: BTreeSet<String> = rows.into_keys().collect();
    (!ids.is_empty()).then_some(ids)
}

/// Fetch the Nous Portal catalog for the active profile with the default HTTP source and
/// process pricing cache, returning the org allowlist only when the stored token carries
/// `policy_present: true` (`nous_policy_allowed_ids`). Callers narrow picker model ids with
/// [`restrict_to_nous_policy`].
pub async fn nous_policy_allowed_ids(profile_root: &Path) -> Option<BTreeSet<String>> {
    if nous_policy_present(profile_root) != Some(true) {
        return None;
    }
    let (base_url, api_key, _) = crate::live_catalog::catalog_credentials(profile_root, "nous");
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    nous_policy_allowed_ids_with(
        &HttpPricingJsonSource,
        global_cache(),
        profile_root,
        &base_url,
        &api_key,
        DEFAULT_TIMEOUT_SECONDS,
        false,
        now,
    )
    .await
}

/// Cached-only org allowlist read: like [`nous_policy_allowed_ids_with`] but never dials the
/// network. Returns `None` when no policy is present or neither the process pricing cache nor
/// the profile's disk mirror holds a fresh authenticated Nous catalog (hot dashboard reads fail
/// open rather than block).
pub fn nous_policy_allowed_ids_cached_with(
    cache: &PricingCache,
    profile_root: &Path,
    base_url: &str,
    api_key: &str,
    now: f64,
) -> Option<BTreeSet<String>> {
    if nous_policy_present(profile_root) != Some(true) || api_key.trim().is_empty() {
        return None;
    }
    let scope = pricing_cache_scope("nous", base_url, api_key)?;
    let rows = match cache.get(&scope, api_key, now) {
        Some(rows) => rows,
        None => hydrate_from_mirror(cache, profile_root, &scope, api_key, now)?.rows,
    };
    let ids: BTreeSet<String> = rows.into_keys().collect();
    (!ids.is_empty()).then_some(ids)
}

/// Cached-only org allowlist for the active profile using the process pricing cache and the
/// profile's stored Nous credentials. No network I/O.
pub fn nous_policy_allowed_ids_cached(profile_root: &Path) -> Option<BTreeSet<String>> {
    if nous_policy_present(profile_root) != Some(true) {
        return None;
    }
    let (base_url, api_key, _) = crate::live_catalog::catalog_credentials(profile_root, "nous");
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    nous_policy_allowed_ids_cached_with(global_cache(), profile_root, &base_url, &api_key, now)
}

/// Injectable org-policy allowlist source for picker/dashboard read paths.
pub trait NousPolicyAllowlist: Send + Sync {
    fn allowed_ids(&self, profile_root: &Path) -> Option<BTreeSet<String>>;
}

/// Default picker source: cached-only, no network I/O ([`nous_policy_allowed_ids_cached`]).
#[derive(Clone, Copy, Debug, Default)]
pub struct CachedNousPolicyAllowlist;

impl NousPolicyAllowlist for CachedNousPolicyAllowlist {
    fn allowed_ids(&self, profile_root: &Path) -> Option<BTreeSet<String>> {
        nous_policy_allowed_ids_cached(profile_root)
    }
}

fn global_cache_cell() -> &'static Arc<PricingCache> {
    static CACHE: OnceLock<Arc<PricingCache>> = OnceLock::new();
    CACHE.get_or_init(|| Arc::new(PricingCache::new()))
}

fn global_cache() -> &'static PricingCache {
    global_cache_cell().as_ref()
}

/// Process-resident pricing cache shared by CLI/dashboard refreshes and background prewarm.
pub fn global_pricing_cache() -> Arc<PricingCache> {
    Arc::clone(global_cache_cell())
}

/// Process-resident live pricing cache used by CLI/dashboard refreshes.
pub fn clear_live_pricing_cache() {
    global_cache().clear();
}

/// Endpoint cache root for one provider request (`root` from the catalog URL, query stripped,
/// trailing `/models` removed); `None` when the provider has no live pricing fetcher or the
/// request is not buildable (e.g. Novita without a key).
pub fn pricing_cache_scope(provider: &str, base_url: &str, api_key: &str) -> Option<String> {
    let canonical = crate::catalog::normalize_provider(provider);
    if !supports_live_pricing(&canonical) {
        return None;
    }
    let (url, _) = catalog_request(&canonical, base_url, api_key)?;
    Some(
        url.split('?')
            .next()
            .unwrap_or(&url)
            .trim_end_matches("/models")
            .to_owned(),
    )
}

/// Cached-only live pricing for a provider without any I/O (hot paths: dashboard rows).
pub fn peek_provider_pricing(
    provider: &str,
    base_url: &str,
    api_key: &str,
    now: f64,
) -> BTreeMap<String, PricingEntry> {
    let canonical = crate::catalog::normalize_provider(provider);
    if !supports_live_pricing(&canonical) {
        return BTreeMap::new();
    }
    let Some((url, _)) = catalog_request(&canonical, base_url, api_key) else {
        return BTreeMap::new();
    };
    let scope = url
        .split('?')
        .next()
        .unwrap_or(&url)
        .trim_end_matches("/models")
        .to_owned();
    global_cache().get(&scope, api_key, now).unwrap_or_default()
}

/// Cached-only top-level `usage_basis` for a provider without any I/O (hot paths: dashboard
/// plan chrome). Only the Nous catalog retains one.
pub fn peek_provider_usage_basis(
    provider: &str,
    base_url: &str,
    api_key: &str,
    now: f64,
) -> Option<UsageBasis> {
    if crate::catalog::normalize_provider(provider) != "nous" {
        return None;
    }
    let scope = pricing_cache_scope("nous", base_url, api_key)?;
    global_cache().get_usage_basis(&scope, api_key, now)
}

/// Cached-only Nous catalog `usage_basis` against an explicit cache instance.
pub fn nous_usage_basis_cached_with(
    cache: &PricingCache,
    base_url: &str,
    api_key: &str,
    now: f64,
) -> Option<UsageBasis> {
    let scope = pricing_cache_scope("nous", base_url, api_key)?;
    cache.get_usage_basis(&scope, api_key, now)
}

/// Cached-only Nous catalog `usage_basis` against an explicit cache + profile disk mirror.
pub fn nous_usage_basis_cached_with_profile(
    cache: &PricingCache,
    profile_root: &Path,
    base_url: &str,
    api_key: &str,
    now: f64,
) -> Option<UsageBasis> {
    peek_provider_usage_basis_for_profile_with(cache, profile_root, "nous", base_url, api_key, now)
}

/// `nous_usage_basis`: the `{"model_id", "name"}` the profile's cached Nous catalog was priced
/// against, or `None`. Cache-only: reads the last `/v1/models` fetch for the stored credential
/// from the process cache or its cross-process disk mirror without dialing.
pub fn nous_usage_basis_cached(profile_root: &Path) -> Option<UsageBasis> {
    let (base_url, api_key, _) = crate::live_catalog::catalog_credentials(profile_root, "nous");
    let now = chrono::Utc::now().timestamp_millis() as f64 / 1000.0;
    nous_usage_basis_cached_with_profile(global_cache(), profile_root, &base_url, &api_key, now)
}

/// Fetch-or-cache one provider's live pricing catalog with the default HTTP source.
pub async fn provider_pricing(
    provider: &str,
    base_url: &str,
    api_key: &str,
    force_refresh: bool,
    now: f64,
) -> BTreeMap<String, PricingEntry> {
    fetch_provider_pricing_with(
        &HttpPricingJsonSource,
        global_cache(),
        provider,
        base_url,
        api_key,
        DEFAULT_TIMEOUT_SECONDS,
        force_refresh,
        now,
    )
    .await
}

/// Fetch-or-cache one provider's live pricing catalog with the default HTTP source and mirror
/// successful results into the profile's cross-process disk cache.
pub async fn provider_pricing_for_profile(
    profile_root: &Path,
    provider: &str,
    base_url: &str,
    api_key: &str,
    force_refresh: bool,
    now: f64,
) -> BTreeMap<String, PricingEntry> {
    fetch_provider_pricing_for_profile_with(
        &HttpPricingJsonSource,
        global_cache(),
        profile_root,
        provider,
        base_url,
        api_key,
        DEFAULT_TIMEOUT_SECONDS,
        force_refresh,
        now,
    )
    .await
}

/// One provider endpoint to warm in the background. `api_key` is never printed by `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct PricingPrewarmTarget {
    pub provider: String,
    pub base_url: String,
    pub api_key: String,
}

impl PricingPrewarmTarget {
    pub fn new(
        provider: impl Into<String>,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Self {
        Self {
            provider: provider.into(),
            base_url: base_url.into(),
            api_key: api_key.into(),
        }
    }
}

impl std::fmt::Debug for PricingPrewarmTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PricingPrewarmTarget")
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("api_key", &"<redacted>")
            .finish()
    }
}

/// Build prewarm targets for the profile's live-pricing providers that actually have a
/// credential (or an explicitly configured loopback endpoint, for local fixtures). Unconfigured
/// first-party cloud providers are never dialed.
pub fn prewarm_targets_for_profile(profile_root: &Path) -> Vec<PricingPrewarmTarget> {
    let mut targets = Vec::new();
    for entry in crate::catalog::canonical_providers() {
        if !supports_live_pricing(entry.slug) {
            continue;
        }
        let (base_url, key, canonical) =
            crate::live_catalog::catalog_credentials(profile_root, entry.slug);
        let loopback = url_allowed(&base_url) && base_url.starts_with("http://");
        if key.trim().is_empty() && !loopback {
            continue;
        }
        if catalog_request(&canonical, &base_url, &key).is_none() {
            continue;
        }
        targets.push(PricingPrewarmTarget::new(canonical, base_url, key));
    }
    targets
}

struct PricingPrewarmGuard {
    state: Arc<PricingPrewarmer>,
    key: String,
}

impl Drop for PricingPrewarmGuard {
    fn drop(&mut self) {
        self.state
            .in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.key);
    }
}

/// Single-flight pricing cache prewarmer with injectable cache/source/clock/worker seams and an
/// optional once-per-day forced refresh schedule.
pub struct PricingPrewarmer {
    cache: Arc<PricingCache>,
    source: Arc<dyn PricingJsonSource>,
    clock: Arc<dyn Clock>,
    worker: Arc<dyn BackgroundWorker>,
    in_flight: Mutex<BTreeSet<String>>,
    last_daily: Mutex<BTreeMap<String, f64>>,
}

impl PricingPrewarmer {
    pub fn new(
        cache: Arc<PricingCache>,
        source: Arc<dyn PricingJsonSource>,
        clock: Arc<dyn Clock>,
        worker: Arc<dyn BackgroundWorker>,
    ) -> Self {
        Self {
            cache,
            source,
            clock,
            worker,
            in_flight: Mutex::new(BTreeSet::new()),
            last_daily: Mutex::new(BTreeMap::new()),
        }
    }

    /// Fresh cache rows for a prewarm target without I/O.
    pub fn cached(&self, target: &PricingPrewarmTarget) -> BTreeMap<String, PricingEntry> {
        let Some(scope) = pricing_cache_scope(&target.provider, &target.base_url, &target.api_key)
        else {
            return BTreeMap::new();
        };
        self.cache
            .get(&scope, &target.api_key, self.clock.now())
            .unwrap_or_default()
    }

    fn prewarm_key(profile_key: &str, targets: &[PricingPrewarmTarget]) -> String {
        let mut scopes: Vec<String> = targets
            .iter()
            .filter_map(|target| {
                let scope =
                    pricing_cache_scope(&target.provider, &target.base_url, &target.api_key)?;
                Some(format!(
                    "{}|{}|{}",
                    crate::catalog::normalize_provider(&target.provider),
                    scope,
                    pricing::pricing_auth_fingerprint(&target.api_key)
                ))
            })
            .collect();
        scopes.sort();
        scopes.dedup();
        format!("{profile_key}\0{}", scopes.join("\u{1f}"))
    }

    /// Warm picker pricing caches without blocking the caller: at most one live worker per
    /// profile + endpoint-scope set. Returns `true` when a worker was started (or reused).
    pub fn prewarm_async(
        self: &Arc<Self>,
        profile_key: &str,
        targets: &[PricingPrewarmTarget],
        force_refresh: bool,
    ) -> bool {
        self.prewarm_async_inner(None, profile_key, targets, force_refresh)
    }

    /// Profile-aware prewarm: successful fetches also mirror into the profile's cross-process
    /// disk pricing cache.
    pub fn prewarm_async_for_profile(
        self: &Arc<Self>,
        profile_root: &Path,
        profile_key: &str,
        targets: &[PricingPrewarmTarget],
        force_refresh: bool,
    ) -> bool {
        self.prewarm_async_inner(Some(profile_root), profile_key, targets, force_refresh)
    }

    fn prewarm_async_inner(
        self: &Arc<Self>,
        profile_root: Option<&Path>,
        profile_key: &str,
        targets: &[PricingPrewarmTarget],
        force_refresh: bool,
    ) -> bool {
        if targets.is_empty() {
            return false;
        }
        let key = format!(
            "{}\0{}",
            Self::prewarm_key(profile_key, targets),
            if force_refresh { "force" } else { "warm" }
        );
        {
            let mut in_flight = self
                .in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !in_flight.insert(key.clone()) {
                return true;
            }
        }
        let state = Arc::clone(self);
        let task_key = key.clone();
        let targets = targets.to_vec();
        let profile_root = profile_root.map(Path::to_path_buf);
        let spawned = self.worker.spawn(
            "hermes-picker-pricing-prewarm",
            Box::new(move || {
                let _guard = PricingPrewarmGuard {
                    state: Arc::clone(&state),
                    key: task_key,
                };
                let task = move || {
                    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return;
                    };
                    runtime.block_on(async move {
                        for target in &targets {
                            let now = state.clock.now();
                            if let Some(profile_root) = &profile_root {
                                let _ = fetch_provider_pricing_for_profile_with(
                                    state.source.as_ref(),
                                    state.cache.as_ref(),
                                    profile_root,
                                    &target.provider,
                                    &target.base_url,
                                    &target.api_key,
                                    DEFAULT_TIMEOUT_SECONDS,
                                    force_refresh,
                                    now,
                                )
                                .await;
                            } else {
                                let _ = fetch_provider_pricing_with(
                                    state.source.as_ref(),
                                    state.cache.as_ref(),
                                    &target.provider,
                                    &target.base_url,
                                    &target.api_key,
                                    DEFAULT_TIMEOUT_SECONDS,
                                    force_refresh,
                                    now,
                                )
                                .await;
                            }
                        }
                    });
                };
                if tokio::runtime::Handle::try_current().is_ok() {
                    // Called from inside an async runtime (tests/manual worker): run the
                    // blocking worker on its own OS thread so runtimes are never nested.
                    let _ = std::thread::Builder::new()
                        .name("hermes-pricing-prewarm-worker".to_owned())
                        .spawn(task)
                        .and_then(|handle| {
                            handle.join().map_err(|_| {
                                std::io::Error::other("pricing prewarm worker panicked")
                            })
                        });
                } else {
                    task();
                }
            }),
        );
        if !spawned {
            self.in_flight
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&key);
        }
        spawned
    }

    /// Run the forced prewarm at most once per [`DAILY_PRICING_REFRESH_SECONDS`] per profile.
    /// Returns `true` when this call launched/reused a worker, `false` when not yet due.
    pub fn maybe_daily_prewarm(
        self: &Arc<Self>,
        profile_key: &str,
        targets: &[PricingPrewarmTarget],
    ) -> bool {
        self.maybe_daily_prewarm_inner(None, profile_key, targets)
    }

    /// Profile-aware daily forced prewarm (mirrors refreshed catalogs to disk).
    pub fn maybe_daily_prewarm_for_profile(
        self: &Arc<Self>,
        profile_root: &Path,
        profile_key: &str,
        targets: &[PricingPrewarmTarget],
    ) -> bool {
        self.maybe_daily_prewarm_inner(Some(profile_root), profile_key, targets)
    }

    fn maybe_daily_prewarm_inner(
        self: &Arc<Self>,
        profile_root: Option<&Path>,
        profile_key: &str,
        targets: &[PricingPrewarmTarget],
    ) -> bool {
        if targets.is_empty() {
            return false;
        }
        let now = self.clock.now();
        let mut last = self
            .last_daily
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(previous) = last.get(profile_key).copied() {
            let elapsed = now - previous;
            if (0.0..DAILY_PRICING_REFRESH_SECONDS).contains(&elapsed) {
                return false;
            }
        }
        last.insert(profile_key.to_owned(), now);
        drop(last);
        if let Some(profile_root) = profile_root {
            self.prewarm_async_for_profile(profile_root, profile_key, targets, true)
        } else {
            self.prewarm_async(profile_key, targets, true)
        }
    }
}

fn global_prewarmer() -> &'static Arc<PricingPrewarmer> {
    static PREWARMER: OnceLock<Arc<PricingPrewarmer>> = OnceLock::new();
    PREWARMER.get_or_init(|| {
        Arc::new(PricingPrewarmer::new(
            global_pricing_cache(),
            Arc::new(HttpPricingJsonSource),
            Arc::new(SystemClock),
            Arc::new(ThreadWorker),
        ))
    })
}

/// Process-level background pricing prewarm (default HTTP source/thread worker).
pub fn prewarm_pricing_async(
    profile_key: &str,
    targets: &[PricingPrewarmTarget],
    force_refresh: bool,
) -> bool {
    global_prewarmer().prewarm_async(profile_key, targets, force_refresh)
}

/// Process-level prewarmer instance (for callers that need injectable state or cache reads).
pub fn global_pricing_prewarmer() -> Arc<PricingPrewarmer> {
    Arc::clone(global_prewarmer())
}

/// Process-level once-per-day forced pricing prewarm.
pub fn maybe_daily_prewarm_pricing(profile_key: &str, targets: &[PricingPrewarmTarget]) -> bool {
    global_prewarmer().maybe_daily_prewarm(profile_key, targets)
}

/// Build prewarm targets from a profile and start the background prewarm (non-blocking).
pub fn prewarm_profile_pricing_async(profile_root: &Path, force_refresh: bool) -> bool {
    let targets = prewarm_targets_for_profile(profile_root);
    if targets.is_empty() {
        return false;
    }
    let profile_key = profile_root.display().to_string();
    global_prewarmer().prewarm_async_for_profile(
        profile_root,
        &profile_key,
        &targets,
        force_refresh,
    )
}

/// Build prewarm targets from a profile and run the once-per-day forced refresh when due.
pub fn maybe_daily_prewarm_profile_pricing(profile_root: &Path) -> bool {
    let targets = prewarm_targets_for_profile(profile_root);
    if targets.is_empty() {
        return false;
    }
    let profile_key = profile_root.display().to_string();
    global_prewarmer().maybe_daily_prewarm_for_profile(profile_root, &profile_key, &targets)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parsers_match_upstream_shapes_and_sentinels() {
        let openrouter = parse_openrouter_payload(&json!({
            "data": [
                {"id": "a/paid", "pricing": {"prompt": "0.000003", "completion": "0.000015",
                    "input_cache_read": "0.0000003", "input_cache_write": "0.00000375"}},
                {"id": "b/free", "pricing": {"prompt": "0", "completion": "0"}},
                {"id": "auto", "pricing": {"prompt": "-1", "completion": "-1"}}
            ]
        }));
        assert_eq!(openrouter["a/paid"].prompt, "0.000003");
        assert_eq!(
            openrouter["a/paid"].input_cache_read.as_deref(),
            Some("0.0000003")
        );
        assert_eq!(openrouter["b/free"].prompt, "0");
        assert!(
            openrouter.contains_key("auto"),
            "raw parser keeps the sentinel row"
        );

        let nous = parse_nous_payload(&json!({
            "data": [{
                "id": "vendor/model",
                "name": "Model A",
                "billing_mode": "subscription",
                "usage_multiplier": 3,
                "supported_parameters": ["tools"],
                "pricing": {"prompt": "0.0000016", "completion": "0.000008",
                    "original": {"prompt": "0.000002", "completion": "0.00001"}}
            }]
        }));
        let entry = &nous["vendor/model"];
        assert_eq!(entry.original.as_ref().unwrap()["prompt"], "0.000002");
        assert_eq!(entry.billing_mode.as_deref(), Some("subscription"));
        assert_eq!(entry.usage_multiplier, Some(3.0));
        assert_eq!(entry.name.as_deref(), Some("Model A"));
        let row = pricing::pricing_row(entry, "nous");
        assert_eq!(row["input"], "$1.60");
        assert_eq!(row["discount_percent"], 20);

        let gateway = parse_ai_gateway_payload(&json!({
            "data": [{"id": "openai/gpt-5", "pricing": {"input": "0.000001", "output": "0.000002"}}]
        }));
        assert_eq!(gateway["openai/gpt-5"].prompt, "0.000001");
        assert_eq!(gateway["openai/gpt-5"].completion, "0.000002");

        let kilo = parse_kilocode_payload(&json!({
            "data": [
                {"id": "paid", "pricing": {"prompt": "0.000001", "completion": "0.000002"}},
                {"id": "kilo-auto/free", "isFree": true,
                    "pricing": {"prompt": "0.000003", "completion": "0.000006"}},
                {"id": "varies", "pricing": {"prompt": "-1", "completion": "0.000002"}}
            ]
        }));
        assert!(kilo.contains_key("paid"));
        assert_eq!(kilo["kilo-auto/free"].prompt, "0");
        assert_eq!(kilo["kilo-auto/free"].completion, "0");
        assert!(kilo["kilo-auto/free"].input_cache_read.is_none());
        assert!(!kilo.contains_key("varies"));

        let novita = parse_novita_payload(&json!({
            "data": [
                {"id": "deepseek/deepseek-v4", "input_token_price_per_m": 3000,
                    "output_token_price_per_m": 12000},
                {"id": "skip"}
            ]
        }));
        let row = pricing::pricing_row(&novita["deepseek/deepseek-v4"], "novita");
        assert_eq!(row["input"], "$0.30");
        assert_eq!(row["output"], "$1.20");

        let deepinfra = parse_deepinfra_payload(&json!({
            "data": [
                {"id": "meta/chat", "metadata": {
                    "tags": ["chat"],
                    "pricing": {"input_tokens": 1.0, "output_tokens": 2.0, "cache_read_tokens": 0.2}
                }},
                {"id": "sdxl-turbo", "metadata": {
                    "tags": ["image-gen"], "pricing": {"input_tokens": 1.0, "output_tokens": 2.0}
                }},
                {"id": "embed-model", "metadata": {
                    "pricing": {"input_tokens": 0.1}
                }}
            ]
        }));
        assert!(deepinfra.contains_key("meta/chat"));
        assert_eq!(
            deepinfra["meta/chat"].input_cache_read.as_deref(),
            Some("0.0000002")
        );
        assert!(!deepinfra.contains_key("sdxl-turbo"));
        assert!(!deepinfra.contains_key("embed-model"));
    }

    #[test]
    fn catalog_urls_follow_upstream_endpoints() {
        let url = |provider, base| catalog_request(provider, base, "k").map(|(url, _)| url);
        assert_eq!(
            url("openrouter", "https://openrouter.ai/api").as_deref(),
            Some("https://openrouter.ai/api/v1/models")
        );
        assert_eq!(
            url("openrouter", "https://openrouter.ai/api/v1").as_deref(),
            Some("https://openrouter.ai/api/v1/models")
        );
        assert_eq!(
            url("nous", "https://inference-api.nousresearch.com/v1").as_deref(),
            Some("https://inference-api.nousresearch.com/v1/models")
        );
        assert_eq!(
            url("ai-gateway", "https://ai-gateway.vercel.sh/v1").as_deref(),
            Some("https://ai-gateway.vercel.sh/v1/models")
        );
        assert_eq!(
            url("kilocode", "https://api.kilo.ai/api/gateway").as_deref(),
            Some("https://api.kilo.ai/api/gateway/models")
        );
        assert_eq!(
            url("deepinfra", "https://api.deepinfra.com/v1/openai").as_deref(),
            Some("https://api.deepinfra.com/v1/openai/models?filter=true&sort_by=hermes")
        );
        assert_eq!(
            url("novita", "https://api.novita.ai/openai/v1").as_deref(),
            Some("https://api.novita.ai/openai/v1/models")
        );
        assert!(catalog_request("novita", "https://api.novita.ai/openai/v1", "").is_none());
        assert!(url("fireworks", "https://api.fireworks.ai/inference/v1").is_none());
        assert!(!supports_live_pricing("fireworks"));
        assert!(supports_live_pricing("openrouter"));
    }

    #[test]
    fn http_source_rejects_non_https_non_loopback_urls() {
        assert!(url_allowed("https://openrouter.ai/api/v1/models"));
        assert!(url_allowed("http://127.0.0.1:1234/v1/models"));
        assert!(url_allowed("http://localhost:1234/v1/models"));
        assert!(!url_allowed("http://openrouter.ai/api/v1/models"));
        assert!(!url_allowed("file:///etc/passwd"));
    }

    #[test]
    fn nous_policy_claim_and_allowlist_filter_preserve_free_siblings() {
        use base64::Engine as _;
        let token = |claims: Value| {
            let payload =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
            format!("h.{payload}.s")
        };
        assert_eq!(
            nous_policy_present_from_state(Some(&json!({
                "access_token": token(json!({"policy_present": true}))
            }))),
            Some(true)
        );
        assert_eq!(
            nous_policy_present_from_state(Some(&json!({
                "access_token": token(json!({"policy_present": "false"}))
            }))),
            Some(false)
        );
        assert_eq!(
            nous_policy_present_from_state(Some(&json!({
                "access_token": token(json!({"sub": "old"}))
            }))),
            None
        );
        assert_eq!(nous_policy_present_from_state(None), None);

        let allowed: BTreeSet<String> = ["model-a", "model-b"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let ids: Vec<String> = ["model-a", "model-a:free", "blocked", "model-b:fast"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            restrict_to_nous_policy(&ids, Some(&allowed), false),
            vec!["model-a", "model-a:free", "model-b:fast"]
        );
        assert_eq!(restrict_to_nous_policy(&ids, None, false), ids);
        let empty: BTreeSet<String> = BTreeSet::new();
        assert_eq!(restrict_to_nous_policy(&ids, Some(&empty), false), ids);
        let curated = vec!["other".to_owned()];
        assert_eq!(
            restrict_to_nous_policy(&curated, Some(&allowed), true),
            vec!["model-a", "model-b"]
        );
    }

    #[test]
    fn cached_policy_allowlist_reads_cache_only_when_token_claims_policy() {
        use base64::Engine as _;
        let token = |claims: Value| {
            let payload =
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
            format!("h.{payload}.s")
        };
        let root = tempfile::tempdir().unwrap();
        let write_token = |policy_present: bool| {
            std::fs::write(
                root.path().join("auth.json"),
                json!({
                    "version": 1,
                    "providers": {"nous": {"access_token": token(json!({"policy_present": policy_present}))}}
                })
                .to_string(),
            )
            .unwrap();
        };
        let base = "https://inference.loopback";
        let key = "portal-key";
        let scope = pricing_cache_scope("nous", base, key).unwrap();
        let cache = PricingCache::new();
        let mut rows = BTreeMap::new();
        rows.insert(
            "model-a".to_owned(),
            PricingEntry {
                prompt: "0.000001".to_owned(),
                completion: "0.000002".to_owned(),
                ..PricingEntry::default()
            },
        );
        write_token(true);
        assert!(
            nous_policy_allowed_ids_cached_with(&cache, root.path(), base, key, 100.0).is_none()
        );
        cache.store(&scope, key, rows, 100.0, Some(300.0));
        let allowed =
            nous_policy_allowed_ids_cached_with(&cache, root.path(), base, key, 100.0).unwrap();
        assert!(allowed.contains("model-a"));
        // Expired cache entry is a miss (fail open), and a no-policy token never filters.
        assert!(
            nous_policy_allowed_ids_cached_with(&cache, root.path(), base, key, 401.0).is_none()
        );
        cache.store(
            &scope,
            key,
            BTreeMap::from([("model-b".to_owned(), PricingEntry::default())]),
            100.0,
            Some(300.0),
        );
        write_token(false);
        assert!(
            nous_policy_allowed_ids_cached_with(&cache, root.path(), base, key, 100.0).is_none()
        );
    }

    struct SequenceSource {
        payloads: Mutex<std::collections::VecDeque<Value>>,
    }

    #[async_trait::async_trait]
    impl PricingJsonSource for SequenceSource {
        async fn get_json(
            &self,
            _url: &str,
            _headers: &[(String, String)],
            _timeout_seconds: f64,
        ) -> Result<Value, String> {
            self.payloads
                .lock()
                .unwrap()
                .pop_front()
                .ok_or_else(|| "exhausted".to_owned())
        }
    }

    #[tokio::test]
    async fn nous_catalog_retains_sanitized_usage_basis_and_clears_it_on_refresh() {
        let source = SequenceSource {
            payloads: Mutex::new(
                [
                    json!({
                        "data": [{"id": "a/m", "pricing": {"prompt": "0.000001", "completion": "0.000002"}}],
                        "usage_basis": {"model_id": " base/m ", "name": "Base Model"}
                    }),
                    json!({
                        "data": [{"id": "a/m", "pricing": {"prompt": "0.000001", "completion": "0.000002"}}]
                    }),
                    json!({
                        "data": [{"id": "a/m", "pricing": {"prompt": "0.000001", "completion": "0.000002"}}],
                        "usage_basis": {"model_id": "base/m", "name": "N".repeat(500)}
                    }),
                ]
                .into_iter()
                .collect(),
            ),
        };
        let cache = PricingCache::new();
        let base = "https://nous.example/v1";
        let key = "portal-key";
        let _ = fetch_provider_pricing_with(&source, &cache, "nous", base, key, 2.0, false, 100.0)
            .await;
        assert_eq!(
            nous_usage_basis_cached_with(&cache, base, key, 101.0),
            Some(UsageBasis {
                model_id: "base/m".to_owned(),
                name: "Base Model".to_owned(),
            })
        );
        // Expired/catalog miss exposes no basis, and another credential never sees it.
        assert!(nous_usage_basis_cached_with(&cache, base, key, 401.0).is_none());
        assert!(nous_usage_basis_cached_with(&cache, base, "other-key", 101.0).is_none());

        let _ =
            fetch_provider_pricing_with(&source, &cache, "nous", base, key, 2.0, true, 100.0).await;
        assert!(nous_usage_basis_cached_with(&cache, base, key, 101.0).is_none());

        let _ =
            fetch_provider_pricing_with(&source, &cache, "nous", base, key, 2.0, true, 100.0).await;
        let basis = nous_usage_basis_cached_with(&cache, base, key, 101.0).unwrap();
        assert_eq!(basis.model_id, "base/m");
        assert_eq!(basis.name.chars().count(), 64);
        assert!(basis.name.ends_with('…'));

        assert_eq!(
            parse_nous_usage_basis(&json!({"usage_basis": {"model_id": 7}})),
            None
        );
        // Other catalogs never keep a top-level basis even when the payload has one.
        let openrouter_source = SequenceSource {
            payloads: Mutex::new(
                [json!({
                    "data": [{"id": "a/m", "pricing": {"prompt": "0.000001"}}],
                    "usage_basis": {"model_id": "base/m"}
                })]
                .into_iter()
                .collect(),
            ),
        };
        let _ = fetch_provider_pricing_with(
            &openrouter_source,
            &cache,
            "openrouter",
            "https://openrouter.example/api",
            key,
            2.0,
            false,
            100.0,
        )
        .await;
        assert!(
            peek_provider_usage_basis("openrouter", "https://openrouter.example/api", key, 101.0)
                .is_none()
        );
    }
}
