//! Live model-catalog pricing fetchers (`hermes_cli/models_pricing.py`).
//!
//! OpenRouter-compatible `/v1/models` pricing (OpenRouter + Nous Portal sale chrome), Vercel AI
//! Gateway, Kilo Gateway, Novita and DeepInfra catalog adapters share the process-local
//! [`PricingCache`] (per endpoint + credential fingerprint, bounded failed-fetch TTL). Network
//! fetching is behind the injectable [`PricingJsonSource`] seam; tests use fixtures or loopback
//! HTTP. Fireworks pricing comes from the models.dev registry (`pricing::models_dev_pricing`).

use std::collections::BTreeMap;
use std::sync::OnceLock;

use async_trait::async_trait;
use serde_json::Value;

use crate::pricing::{self, PricingCache, PricingEntry};

/// Default live catalog fetch timeout (`fetch_models_with_pricing(timeout=8.0)`).
pub const DEFAULT_TIMEOUT_SECONDS: f64 = 8.0;
/// How long an authenticated Nous catalog stays trusted (`_NOUS_CATALOG_TTL_SECONDS`).
pub const NOUS_CATALOG_TTL_SECONDS: f64 = 300.0;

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
    let rows = match source.get_json(&url, &headers, timeout_seconds).await {
        Ok(payload) => parse_for_provider(&canonical, &payload),
        Err(_) => BTreeMap::new(),
    };
    let ttl = (canonical == "nous").then_some(NOUS_CATALOG_TTL_SECONDS);
    cache.store(&scope, api_key, rows, now, ttl)
}

fn global_cache() -> &'static PricingCache {
    static CACHE: OnceLock<PricingCache> = OnceLock::new();
    CACHE.get_or_init(PricingCache::new)
}

/// Process-resident live pricing cache used by CLI/dashboard refreshes.
pub fn clear_live_pricing_cache() {
    global_cache().clear();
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
}
