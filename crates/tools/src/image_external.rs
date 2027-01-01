//! Built-in wire implementations for the bundled OpenRouter, xAI, DeepInfra and Meta Model API
//! image providers.
//!
//! Mirrors the bounded HTTP shapes of `plugins/image_gen/{openrouter,xai,deepinfra,meta-ai}`
//! at the pinned upstream commit: OpenRouter's chat-completions image protocol plus the
//! Dedicated Image API, xAI Imagine generations/edits with live model metadata and storage
//! options, DeepInfra's live `image-gen`-tagged catalog, and Meta's `muse-image` endpoint.
//! Result images are materialized into `<profile>/cache/generated/images` through the shared
//! media policy (`media::save_generated_image_*`); ephemeral URLs fall back to the bare URL when
//! caching fails. Every endpoint/base URL is config/env injectable for loopback tests.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_config::media::ImageGenConfig;
use serde_json::{Map, Value, json};

use crate::media;
use crate::media_providers::{ImageGenProvider, ImageGenRequest, ProviderFailure};

pub const PROVIDER_NAMES: [&str; 4] = ["openrouter", "xai", "deepinfra", "meta-ai"];
const MAX_IMAGE_RESPONSE_BYTES: usize = 64 * 1024 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(300);
const CATALOG_TTL_SECS: f64 = 300.0;

pub fn is_external_image_provider(name: &str) -> bool {
    PROVIDER_NAMES.contains(&name.trim().to_ascii_lowercase().as_str())
}

/// Construct a built-in external image provider for `name`, or `None` when the name is not one
/// of the bundled providers. Callers can still override with a registered plugin provider first.
pub fn builtin_provider(profile: &Path, name: &str) -> Option<Arc<dyn ImageGenProvider>> {
    match name.trim().to_ascii_lowercase().as_str() {
        "openrouter" => Some(Arc::new(OpenRouterImageProvider {
            profile: profile.to_owned(),
        })),
        "xai" => Some(Arc::new(XaiImageProvider {
            profile: profile.to_owned(),
        })),
        "deepinfra" => Some(Arc::new(DeepInfraImageProvider {
            profile: profile.to_owned(),
        })),
        "meta-ai" => Some(Arc::new(MetaImageProvider {
            profile: profile.to_owned(),
        })),
        _ => None,
    }
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|parsed| {
        parsed.host_str().is_some_and(|host| {
            matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") || host.starts_with("127.")
        })
    })
}

fn openai_size(aspect: &str) -> &'static str {
    match aspect {
        "landscape" => "1536x1024",
        "portrait" => "1024x1536",
        _ => "1024x1024",
    }
}

fn failure(message: impl Into<String>, error_type: &str) -> ProviderFailure {
    ProviderFailure::new(message, error_type)
}

fn missing_prompt() -> ProviderFailure {
    failure(
        "Prompt is required and must be a non-empty string",
        "invalid_argument",
    )
}

fn config_for(profile: &Path) -> ImageGenConfig {
    media::media_config(profile).image_gen
}

fn resolve_key(
    profile: &Path,
    configured: &str,
    key_env: &str,
    env_names: &[&str],
    base_url: &str,
) -> Option<String> {
    media::resolve_secret(profile, configured, key_env, env_names)
        .or_else(|| is_loopback(base_url).then(|| "not-needed".to_owned()))
}

fn resolve_base(profile: &Path, configured: &str, env_names: &[&str], default: &str) -> String {
    media::endpoint_override(profile, configured, env_names, default)
}

#[derive(Clone, Debug)]
enum HttpResult {
    Json(Value),
    Text(String),
}

async fn send_request(
    request: reqwest::RequestBuilder,
    timeout: Duration,
) -> Result<(u16, Vec<u8>), (String, bool)> {
    let response = request.timeout(timeout).send().await.map_err(|error| {
        if error.is_timeout() {
            ("request timed out".to_owned(), true)
        } else {
            (format!("{}", error.without_url()), false)
        }
    })?;
    let status = response.status().as_u16();
    let bytes = media::read_body_bounded(response, MAX_IMAGE_RESPONSE_BYTES)
        .await
        .map_err(|error| (error, false))?;
    Ok((status, bytes))
}

fn parse_json_body(_status: u16, bytes: Vec<u8>) -> HttpResult {
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(value) => HttpResult::Json(value),
        Err(_) => HttpResult::Text(String::from_utf8_lossy(&bytes).into_owned()),
    }
}

fn http_error_detail(result: &HttpResult) -> String {
    match result {
        HttpResult::Json(value) => {
            let message = value
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| value.get("error").and_then(Value::as_str))
                .or_else(|| value.get("message").and_then(Value::as_str))
                .or_else(|| value.get("detail").and_then(Value::as_str));
            match message {
                Some(message) if !message.trim().is_empty() => message.trim().to_owned(),
                _ => value.to_string().chars().take(300).collect(),
            }
        }
        HttpResult::Text(body) => {
            let trimmed = body.trim();
            if trimmed.is_empty() {
                "empty error body".to_owned()
            } else {
                trimmed.chars().take(300).collect()
            }
        }
    }
}

// ---------------------------------------------------------------------------
// OpenRouter + Nous Portal compatible image wire
// ---------------------------------------------------------------------------

pub const OPENROUTER_DEFAULT_MODEL: &str = "openai/gpt-5.4-image-2";
pub const OPENROUTER_FALLBACK_MODEL: &str = "google/gemini-3-pro-image";
const OPENROUTER_DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";
const OPENROUTER_MAX_REFERENCE_IMAGES: usize = 3;
const OPENROUTER_ATTRIBUTION_REFERER: &str = "https://github.com/NousResearch/hermes-agent";
const OPENROUTER_ATTRIBUTION_TITLE: &str = "Hermes Agent";

const GEMINI_RATIOS: &[&str] = &[
    "1:1", "1:4", "1:8", "2:3", "3:2", "3:4", "4:1", "4:3", "4:5", "5:4", "8:1", "9:16", "16:9",
    "21:9",
];
const MAI_RATIOS: &[&str] = &["1:1", "4:3", "3:4", "16:9", "9:16", "3:2", "2:3", "auto"];
const KREA_RATIOS: &[&str] = &["1:1", "4:3", "3:2", "16:9", "4:5", "2:3", "9:16"];
const OPENAI_QUALITY: &[&str] = &["auto", "low", "medium", "high"];

const OR_ASPECT_PREFERENCES: &[(&str, &[&str])] = &[
    (
        "landscape",
        &[
            "16:9", "3:2", "4:3", "5:4", "21:9", "2:1", "19.5:9", "20:9", "4:1", "8:1",
        ],
    ),
    (
        "portrait",
        &[
            "9:16", "2:3", "3:4", "4:5", "9:21", "1:2", "9:19.5", "9:20", "1:4", "1:8",
        ],
    ),
    ("square", &["1:1"]),
];

#[derive(Clone, Copy, Debug)]
struct OrImageApiModel {
    id: &'static str,
    display: &'static str,
    strengths: &'static str,
    aspect_ratios: &'static [&'static str],
    resolutions: &'static [&'static str],
    quality: &'static [&'static str],
    background: &'static [&'static str],
    compression: bool,
    seed: bool,
    max_n: u32,
    max_refs: usize,
}

impl OrImageApiModel {
    fn allowed(&self, key: &str) -> &'static [&'static str] {
        match key {
            "aspect_ratios" => self.aspect_ratios,
            "resolutions" => self.resolutions,
            "quality" => self.quality,
            "background" => self.background,
            "output_format" => &["png", "jpeg", "webp"],
            _ => &[],
        }
    }
}

const OR_IMAGE_API_MODELS: &[OrImageApiModel] = &[
    OrImageApiModel {
        id: "google/gemini-3.1-flash-lite-image",
        display: "Nano Banana 2 Lite (Gemini 3.1 Flash Lite Image)",
        strengths: "Cheap and fast; 14 exact aspect ratios; 14 reference images",
        aspect_ratios: GEMINI_RATIOS,
        resolutions: &["1K"],
        quality: &[],
        background: &[],
        compression: false,
        seed: false,
        max_n: 1,
        max_refs: 14,
    },
    OrImageApiModel {
        id: "google/gemini-3.1-flash-image",
        display: "Nano Banana 2 (Gemini 3.1 Flash Image)",
        strengths: "Same ratios as Lite plus resolution control (512/1K/2K/4K)",
        aspect_ratios: GEMINI_RATIOS,
        resolutions: &["512", "1K", "2K", "4K"],
        quality: &[],
        background: &[],
        compression: false,
        seed: false,
        max_n: 1,
        max_refs: 14,
    },
    OrImageApiModel {
        id: "openai/gpt-image-2",
        display: "OpenAI GPT Image 2",
        strengths: "Best editing fidelity; up to 16 references; strongest prompt adherence",
        aspect_ratios: &[
            "1:1", "3:2", "2:3", "4:3", "3:4", "16:9", "9:16", "21:9", "auto",
        ],
        resolutions: &[],
        quality: OPENAI_QUALITY,
        background: &["auto", "opaque"],
        compression: true,
        seed: false,
        max_n: 10,
        max_refs: 16,
    },
    OrImageApiModel {
        id: "openai/gpt-image-1-mini",
        display: "OpenAI GPT Image 1 Mini",
        strengths: "The only model here with background=transparent (cut-out PNG)",
        aspect_ratios: &["1:1", "3:2", "2:3", "auto"],
        resolutions: &[],
        quality: OPENAI_QUALITY,
        background: &["auto", "transparent", "opaque"],
        compression: true,
        seed: false,
        max_n: 10,
        max_refs: 16,
    },
    OrImageApiModel {
        id: "microsoft/mai-image-2.5",
        display: "Microsoft MAI-Image-2.5",
        strengths: "Standard ratios; a good second opinion next to Gemini",
        aspect_ratios: MAI_RATIOS,
        resolutions: &[],
        quality: &[],
        background: &[],
        compression: false,
        seed: false,
        max_n: 1,
        max_refs: 1,
    },
    OrImageApiModel {
        id: "microsoft/mai-image-2.5-pro",
        display: "Microsoft MAI-Image-2.5 Pro",
        strengths: "Reach for it when gpt-image-2 misses the brief",
        aspect_ratios: MAI_RATIOS,
        resolutions: &[],
        quality: &[],
        background: &[],
        compression: false,
        seed: false,
        max_n: 1,
        max_refs: 1,
    },
    OrImageApiModel {
        id: "x-ai/grok-imagine-image-2.0",
        display: "Grok Imagine Image 2.0",
        strengths: "Photoreal; widest exotic-ratio set (9:19.5, 20:9, 2:1 …); 1K/2K; low/medium quality",
        aspect_ratios: &[
            "1:1", "3:4", "4:3", "9:16", "16:9", "2:3", "3:2", "9:19.5", "19.5:9", "9:20", "20:9",
            "1:2", "2:1", "auto",
        ],
        resolutions: &["1K", "2K"],
        quality: &["low", "medium"],
        background: &[],
        compression: false,
        seed: false,
        max_n: 1,
        max_refs: 3,
    },
    OrImageApiModel {
        id: "krea/krea-2-medium",
        display: "Krea 2 Medium",
        strengths: "Realistic, expressive styles; deterministic via seed",
        aspect_ratios: KREA_RATIOS,
        resolutions: &["1K"],
        quality: &[],
        background: &[],
        compression: false,
        seed: true,
        max_n: 1,
        max_refs: 1,
    },
    OrImageApiModel {
        id: "krea/krea-2-medium-turbo",
        display: "Krea 2 Medium Turbo",
        strengths: "Cheapest here — bulk content, cards, thumbnails; seed support",
        aspect_ratios: KREA_RATIOS,
        resolutions: &["1K"],
        quality: &[],
        background: &[],
        compression: false,
        seed: true,
        max_n: 1,
        max_refs: 1,
    },
    OrImageApiModel {
        id: "qwen/qwen-image-3-pro",
        display: "Qwen Image 3 Pro",
        strengths: "Precise small text and detail rendering; n up to 6; 1K/2K; seed",
        aspect_ratios: &[
            "1:1", "1:2", "1:4", "2:1", "2:3", "3:2", "3:4", "4:1", "4:3", "4:5", "5:4", "9:16",
            "16:9",
        ],
        resolutions: &["1K", "2K"],
        quality: &[],
        background: &[],
        compression: false,
        seed: true,
        max_n: 6,
        max_refs: 4,
    },
];

const OR_UNKNOWN_IMAGE_API_MODEL: OrImageApiModel = OrImageApiModel {
    id: "",
    display: "",
    strengths: "",
    aspect_ratios: &[],
    resolutions: &[],
    quality: &[],
    background: &[],
    compression: false,
    seed: false,
    max_n: 1,
    max_refs: 16,
};

const OR_ENDPOINT_ASPECT_RATIOS: &[&str] = &[
    "1:1", "1:2", "1:4", "1:8", "2:1", "2:3", "3:2", "3:4", "4:1", "4:3", "4:5", "5:4", "8:1",
    "9:16", "16:9", "9:19.5", "19.5:9", "9:20", "20:9", "9:21", "21:9", "auto",
];

fn or_image_api_model(id: &str) -> Option<&'static OrImageApiModel> {
    OR_IMAGE_API_MODELS.iter().find(|model| model.id == id)
}

fn openrouter_models_snapshot() -> Vec<Value> {
    let mut rows = vec![
        json!({
            "id": OPENROUTER_DEFAULT_MODEL,
            "display": "OpenAI GPT-5.4 Image 2",
            "strengths": "Highest fidelity; best prompt adherence; slower on OpenRouter"
        }),
        json!({
            "id": OPENROUTER_FALLBACK_MODEL,
            "display": "Gemini 3 Pro Image",
            "strengths": "Fast, reliable fallback with good layout adherence"
        }),
    ];
    for model in OR_IMAGE_API_MODELS {
        rows.push(json!({
            "id": model.id,
            "display": model.display,
            "strengths": format!("{} (Image API)", model.strengths)
        }));
    }
    rows
}

type CatalogCache<T> = Mutex<BTreeMap<String, (f64, T)>>;
type XaiLiveRow = (String, Vec<String>);

static OR_CATALOG_CACHE: LazyLock<CatalogCache<Vec<String>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn openrouter_chat_only(model: &str) -> bool {
    matches!(model, OPENROUTER_DEFAULT_MODEL | OPENROUTER_FALLBACK_MODEL)
}

async fn openrouter_image_api_catalog_ids(
    _profile: &Path,
    base_url: &str,
    api_key: &str,
) -> Vec<String> {
    let key = format!("{base_url}|{}", api_key.len());
    if let Ok(cache) = OR_CATALOG_CACHE.lock()
        && let Some((fetched_at, ids)) = cache.get(&key)
        && now_secs() - fetched_at < CATALOG_TTL_SECS
    {
        return ids.clone();
    }
    let client = reqwest::Client::new();
    let request = client
        .get(format!("{base_url}/images/models"))
        .bearer_auth(api_key)
        .header("User-Agent", "Hermes-Agent");
    let ids = match send_request(request, Duration::from_secs(10)).await {
        Ok((status, bytes)) if (200..300).contains(&status) => {
            let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            value
                .get("data")
                .and_then(Value::as_array)
                .map(|entries| {
                    entries
                        .iter()
                        .filter_map(|entry| entry.get("id").and_then(Value::as_str))
                        .map(str::trim)
                        .filter(|id| !id.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default()
        }
        _ => Vec::new(),
    };
    if let Ok(mut cache) = OR_CATALOG_CACHE.lock() {
        cache.insert(key, (now_secs(), ids.clone()));
    }
    ids
}

fn openrouter_resolve_chain(profile: &Path, explicit: Option<&str>) -> Vec<String> {
    let config = config_for(profile);
    let mut candidates: Vec<String> = Vec::new();
    if let Some(explicit) = explicit.map(str::trim).filter(|value| !value.is_empty()) {
        candidates.push(explicit.to_owned());
    }
    if let Some(env) = media::profile_env(profile, "OPENROUTER_IMAGE_MODEL") {
        candidates.push(env);
    }
    let scoped = config.openrouter.model.trim();
    if !scoped.is_empty() {
        candidates.push(scoped.to_owned());
    }
    let top = config.model.trim();
    if !top.is_empty() {
        candidates.push(top.to_owned());
    }
    if let Some(first) = candidates.into_iter().next() {
        // Only the bare default chain carries a fallback; any explicit override is exact.
        return vec![first];
    }
    vec![
        OPENROUTER_DEFAULT_MODEL.to_owned(),
        OPENROUTER_FALLBACK_MODEL.to_owned(),
    ]
}

async fn openrouter_select_surface(
    profile: &Path,
    model_id: &str,
    base: &str,
    api_key: &str,
) -> bool {
    if model_id.is_empty() {
        return false;
    }
    if let Some(forced) = media::profile_env(profile, "OPENROUTER_IMAGE_API_SURFACE")
        .or_else(|| media::profile_env(profile, "OPENROUTER_IMAGE_API_SURFACE"))
    {
        match forced.to_ascii_lowercase().as_str() {
            "images" => return true,
            "chat" => return false,
            _ => {}
        }
    }
    if openrouter_chat_only(model_id) {
        return false;
    }
    if or_image_api_model(model_id).is_some() {
        return true;
    }
    openrouter_image_api_catalog_ids(profile, base, api_key)
        .await
        .iter()
        .any(|id| id == model_id)
}

fn openrouter_control_string(
    profile: &Path,
    controls: Option<&Map<String, Value>>,
    name: &str,
) -> Option<String> {
    if let Some(value) = controls.and_then(|map| map.get(name)) {
        if let Some(text) = value.as_str() {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
        return None;
    }
    let env_name = format!(
        "OPENROUTER_IMAGE_API_{}",
        name.to_ascii_uppercase().replace('-', "_")
    );
    media::profile_env(profile, &env_name)
}

fn openrouter_control_i64(
    profile: &Path,
    controls: Option<&Map<String, Value>>,
    name: &str,
) -> Option<i64> {
    if let Some(value) = controls.and_then(|map| map.get(name)) {
        return value.as_i64().or_else(|| {
            value
                .as_str()
                .and_then(|text| text.trim().parse::<i64>().ok())
        });
    }
    let env_name = format!(
        "OPENROUTER_IMAGE_API_{}",
        name.to_ascii_uppercase().replace('-', "_")
    );
    media::profile_env(profile, &env_name).and_then(|text| text.trim().parse::<i64>().ok())
}

fn openrouter_pick_exact_ratio(
    profile: &Path,
    controls: Option<&Map<String, Value>>,
    semantic: &str,
    model: &OrImageApiModel,
    notes: &mut Vec<String>,
) -> Option<String> {
    if let Some(forced) =
        openrouter_control_string(profile, controls, "aspect_ratio").filter(|v| !v.is_empty())
    {
        let allowed = model.aspect_ratios;
        let valid = if !allowed.is_empty() {
            allowed.contains(&forced.as_str())
        } else {
            OR_ENDPOINT_ASPECT_RATIOS.contains(&forced.as_str())
        };
        if valid {
            return Some(forced);
        }
        notes.push(format!(
            "requested aspect_ratio '{forced}' is unsupported by this model; used the '{semantic}' mapping instead"
        ));
    }
    if model.aspect_ratios.is_empty() {
        notes.push(format!(
            "model is not in this backend's catalog, so its aspect_ratio enum is unknown; the field was omitted and '{semantic}' was not applied"
        ));
        return None;
    }
    let preferences = OR_ASPECT_PREFERENCES
        .iter()
        .find(|(name, _)| *name == semantic)
        .map(|(_, values)| *values)
        .unwrap_or(&[]);
    for candidate in preferences {
        if model.aspect_ratios.contains(candidate) {
            return Some((*candidate).to_owned());
        }
    }
    if model.aspect_ratios.contains(&"auto") {
        return Some("auto".to_owned());
    }
    model.aspect_ratios.first().map(|value| (*value).to_owned())
}

fn openrouter_build_image_api_payload(
    profile: &Path,
    request: &ImageGenRequest,
    model_id: &str,
    model: &OrImageApiModel,
    references: &[String],
    notes: &mut Vec<String>,
) -> Value {
    let mut payload = Map::new();
    payload.insert("model".to_owned(), json!(model_id));
    payload.insert("prompt".to_owned(), json!(request.prompt));
    if let Some(ratio) = openrouter_pick_exact_ratio(
        profile,
        request.controls.as_ref(),
        &request.aspect_ratio,
        model,
        notes,
    ) {
        payload.insert("aspect_ratio".to_owned(), json!(ratio));
    }
    for key in ["resolution", "quality", "background", "output_format"] {
        let Some(value) = openrouter_control_string(profile, request.controls.as_ref(), key) else {
            continue;
        };
        let allowed = model.allowed(key);
        if allowed.is_empty() {
            notes.push(format!("'{key}' is not supported by this model; dropped"));
            continue;
        }
        if !allowed.contains(&value.as_str()) {
            notes.push(format!(
                "'{key}={value}' is not valid for this model (accepts {}); dropped",
                allowed.join(", ")
            ));
            continue;
        }
        payload.insert(key.to_owned(), json!(value));
    }
    if let Some(compression) =
        openrouter_control_i64(profile, request.controls.as_ref(), "output_compression")
    {
        if model.compression {
            payload.insert(
                "output_compression".to_owned(),
                json!(compression.clamp(0, 100)),
            );
        } else {
            notes.push("'output_compression' is not supported by this model; dropped".to_owned());
        }
    }
    if let Some(seed) = openrouter_control_i64(profile, request.controls.as_ref(), "seed") {
        if model.seed {
            payload.insert("seed".to_owned(), json!(seed));
        } else {
            notes.push("'seed' is not supported by this model; dropped".to_owned());
        }
    }
    if let Some(count) = openrouter_control_i64(profile, request.controls.as_ref(), "n")
        && count > 1
    {
        let max_n = model.max_n.max(1) as i64;
        if count > max_n {
            notes.push(format!(
                "'n={count}' exceeds this model's cap of {max_n}; clamped"
            ));
        }
        payload.insert("n".to_owned(), json!(count.clamp(1, max_n)));
    }
    if !references.is_empty() {
        let usable: Vec<&String> = references.iter().take(model.max_refs).collect();
        if references.len() > usable.len() {
            notes.push(format!(
                "{} reference image(s) supplied but this model accepts {}; extras dropped",
                references.len(),
                model.max_refs
            ));
        }
        if !usable.is_empty() {
            payload.insert(
                "input_references".to_owned(),
                json!(
                    usable
                        .iter()
                        .map(|url| json!({"type": "image_url", "image_url": {"url": url}}))
                        .collect::<Vec<_>>()
                ),
            );
        }
    }
    Value::Object(payload)
}

async fn openrouter_save_entry(
    profile: &Path,
    entry: &Value,
    prefix: &str,
) -> Result<Option<String>, ProviderFailure> {
    if let Some(b64) = entry
        .get("b64_json")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        let bytes = BASE64.decode(b64.trim()).map_err(|error| {
            failure(
                format!("Could not save generated image: {error}"),
                "io_error",
            )
        })?;
        let path = media::save_generated_image_bytes(profile, &bytes, prefix).map_err(|error| {
            failure(
                format!("Could not save generated image: {error}"),
                "io_error",
            )
        })?;
        return Ok(Some(path.display().to_string()));
    }
    if let Some(url) = entry
        .get("url")
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
    {
        let path = media::save_generated_image_url(profile, url.trim(), prefix)
            .await
            .map_err(|error| {
                failure(
                    format!("Could not save generated image: {error}"),
                    "io_error",
                )
            })?;
        return Ok(Some(path.display().to_string()));
    }
    Ok(None)
}

fn openrouter_access_error_hint(model_id: &str, status: u16, detail: &str) -> Option<String> {
    if !model_id.starts_with("openai/") {
        return None;
    }
    let low = detail.to_ascii_lowercase();
    let gated = matches!(status, 402..=404)
        || [
            "no endpoints",
            "no allowed",
            "not a valid model",
            "data policy",
        ]
        .iter()
        .any(|needle| low.contains(needle));
    if !gated {
        return None;
    }
    Some(format!(
        "OpenRouter can't reach image model '{model_id}' ({status}) — enable OpenAI image access in your OpenRouter account, or set OPENROUTER_IMAGE_MODEL={OPENROUTER_FALLBACK_MODEL}."
    ))
}

fn openrouter_api_fallback_status(status: u16) -> bool {
    matches!(
        status,
        402 | 404 | 408 | 409 | 425 | 429 | 500 | 502 | 503 | 504
    )
}

async fn openrouter_chat_once(
    profile: &Path,
    base: &str,
    api_key: &str,
    model_id: &str,
    request: &ImageGenRequest,
    references: &[String],
) -> (Result<Value, ProviderFailure>, Option<String>) {
    let mut content = vec![json!({"type": "text", "text": request.prompt})];
    for reference in references.iter().take(OPENROUTER_MAX_REFERENCE_IMAGES) {
        content.push(json!({"type": "image_url", "image_url": {"url": reference}}));
    }
    let ratio = match request.aspect_ratio.as_str() {
        "landscape" => "16:9",
        "portrait" => "9:16",
        _ => "1:1",
    };
    let payload = json!({
        "model": model_id,
        "modalities": ["image", "text"],
        "messages": [{"role": "user", "content": content}],
        "image_config": {"aspect_ratio": ratio}
    });
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/chat/completions"))
        .bearer_auth(api_key)
        .header("HTTP-Referer", OPENROUTER_ATTRIBUTION_REFERER)
        .header("X-Title", OPENROUTER_ATTRIBUTION_TITLE)
        .json(&payload);
    let (status, bytes) = match send_request(response, HTTP_TIMEOUT).await {
        Ok(value) => value,
        Err((message, timeout)) => {
            let error_type = if timeout { "timeout" } else { "api_error" };
            return (
                Err(failure(
                    format!("OpenRouter image generation failed: {message}"),
                    error_type,
                )),
                timeout.then(|| "timed out".to_owned()),
            );
        }
    };
    let result = parse_json_body(status, bytes);
    if !(200..300).contains(&status) {
        let detail = http_error_detail(&result);
        if let Some(hint) = openrouter_access_error_hint(model_id, status, &detail) {
            return (
                Err(failure(hint, "api_error")),
                Some("unavailable".to_owned()),
            );
        }
        return (
            Err(failure(
                format!("OpenRouter image generation failed (HTTP {status}): {detail}"),
                "api_error",
            )),
            None,
        );
    }
    let HttpResult::Json(body) = result else {
        return (
            Err(failure(
                "OpenRouter returned a non-JSON response",
                "api_error",
            )),
            None,
        );
    };
    let mut images = Vec::new();
    for choice in body
        .get("choices")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for image in choice
            .pointer("/message/images")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(url) = image
                .pointer("/image_url/url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
            {
                images.push(url.to_owned());
            }
        }
    }
    let Some(first) = images.first() else {
        return (
            Err(failure(
                format!(
                    "OpenRouter returned no image. Ensure the model '{model_id}' supports image output."
                ),
                "empty_response",
            )),
            None,
        );
    };
    let image_ref = if let Some(data) = first.strip_prefix("data:") {
        let encoded = data.split_once(',').map(|(_, rest)| rest).unwrap_or("");
        match media::save_generated_image_b64(profile, encoded, "openrouter_gen") {
            Ok(path) => path.display().to_string(),
            Err(error) => {
                return (
                    Err(failure(
                        format!("Could not save generated image: {error}"),
                        "io_error",
                    )),
                    None,
                );
            }
        }
    } else {
        match media::save_generated_image_url(profile, first, "openrouter_gen").await {
            Ok(path) => path.display().to_string(),
            Err(error) => {
                return (
                    Err(failure(
                        format!("Could not save generated image: {error}"),
                        "io_error",
                    )),
                    None,
                );
            }
        }
    };
    (
        Ok(json!({
            "success": true,
            "image": image_ref,
            "model": model_id,
            "prompt": request.prompt,
            "aspect_ratio": request.aspect_ratio,
            "provider": "openrouter"
        })),
        None,
    )
}

async fn openrouter_image_api_once(
    profile: &Path,
    base: &str,
    api_key: &str,
    model_id: &str,
    model: &OrImageApiModel,
    request: &ImageGenRequest,
    references: &[String],
) -> (Result<Value, ProviderFailure>, Option<String>) {
    let mut notes = Vec::new();
    let payload = openrouter_build_image_api_payload(
        profile, request, model_id, model, references, &mut notes,
    );
    let usable_refs = payload
        .get("input_references")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let client = reqwest::Client::new();
    let response = client
        .post(format!("{base}/images/generations"))
        .bearer_auth(api_key)
        .header("HTTP-Referer", OPENROUTER_ATTRIBUTION_REFERER)
        .header("X-Title", OPENROUTER_ATTRIBUTION_TITLE)
        .json(&payload);
    let (status, bytes) = match send_request(response, HTTP_TIMEOUT).await {
        Ok(value) => value,
        Err((message, timeout)) => {
            let error_type = if timeout { "timeout" } else { "api_error" };
            return (
                Err(failure(
                    format!("OpenRouter image API generation failed: {message}"),
                    error_type,
                )),
                timeout.then(|| "failed on the image API".to_owned()),
            );
        }
    };
    let result = parse_json_body(status, bytes);
    if !(200..300).contains(&status) {
        let detail = http_error_detail(&result);
        let error_type = if matches!(status, 401 | 403) {
            "auth_error"
        } else if status == 404 {
            "model_access"
        } else {
            "api_error"
        };
        let message = if status == 404 {
            format!(
                "Model '{}' does not exist on the OpenRouter Image API (its catalog is separate from chat-completions — check GET {base}/images/models).",
                model_id
            )
        } else if matches!(status, 401 | 403) {
            format!("OpenRouter rejected the API key ({status}): {detail}")
        } else {
            format!("OpenRouter image API generation failed (HTTP {status}): {detail}")
        };
        return (
            Err(failure(message, error_type)),
            openrouter_api_fallback_status(status).then(|| "failed on the image API".to_owned()),
        );
    }
    let HttpResult::Json(body) = result else {
        return (
            Err(failure(
                "OpenRouter returned a non-JSON response",
                "api_error",
            )),
            None,
        );
    };
    let prefix = format!("openrouter_{}", media::cache_file_fragment(model_id));
    let mut saved = Vec::new();
    for entry in body
        .get("data")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        match openrouter_save_entry(profile, entry, &prefix).await {
            Ok(Some(path)) => saved.push(path),
            Ok(None) => {}
            Err(error) => return (Err(error), None),
        }
    }
    let Some(first) = saved.first() else {
        return (
            Err(failure(
                format!("OpenRouter returned no image data for '{model_id}'."),
                "empty_response",
            )),
            Some("failed on the image API".to_owned()),
        );
    };
    let mut extra = Map::new();
    extra.insert("endpoint".to_owned(), json!("images/generations"));
    if let Some(ratio) = payload.get("aspect_ratio") {
        extra.insert("exact_aspect_ratio".to_owned(), ratio.clone());
    }
    for key in [
        "resolution",
        "quality",
        "background",
        "output_format",
        "seed",
        "n",
    ] {
        if let Some(value) = payload.get(key) {
            extra.insert(key.to_owned(), value.clone());
        }
    }
    if saved.len() > 1 {
        extra.insert("additional_images".to_owned(), json!(&saved[1..]));
    }
    if usable_refs > 0 {
        extra.insert("reference_images_used".to_owned(), json!(usable_refs));
    }
    if !notes.is_empty() {
        extra.insert("notes".to_owned(), json!(notes));
    }
    if let Some(cost) = body.pointer("/usage/cost").and_then(Value::as_f64) {
        extra.insert("cost_usd".to_owned(), json!(cost));
    }
    if let Some(tokens) = body.pointer("/usage/total_tokens").and_then(Value::as_i64) {
        extra.insert("total_tokens".to_owned(), json!(tokens));
    }
    let mut envelope = Map::new();
    envelope.insert("success".to_owned(), json!(true));
    envelope.insert("image".to_owned(), json!(first));
    envelope.insert("model".to_owned(), json!(model_id));
    envelope.insert("prompt".to_owned(), json!(request.prompt));
    envelope.insert("aspect_ratio".to_owned(), json!(request.aspect_ratio));
    envelope.insert("provider".to_owned(), json!("openrouter"));
    envelope.insert(
        "modality".to_owned(),
        json!(if usable_refs > 0 { "image" } else { "text" }),
    );
    for (key, value) in extra {
        envelope.insert(key, value);
    }
    (Ok(Value::Object(envelope)), None)
}

pub struct OpenRouterImageProvider {
    profile: PathBuf,
}

#[async_trait]
impl ImageGenProvider for OpenRouterImageProvider {
    fn name(&self) -> &str {
        "openrouter"
    }

    fn display_name(&self) -> &str {
        "OpenRouter"
    }

    fn is_available(&self) -> bool {
        let config = config_for(&self.profile);
        let base = resolve_base(
            &self.profile,
            &config.openrouter.base_url,
            &["OPENROUTER_BASE_URL"],
            OPENROUTER_DEFAULT_BASE_URL,
        );
        resolve_key(&self.profile, "", "", &["OPENROUTER_API_KEY"], &base).is_some()
    }

    fn capabilities(&self) -> Value {
        json!({
            "modalities": ["text", "image"],
            "max_reference_images": OPENROUTER_MAX_REFERENCE_IMAGES
        })
    }

    fn list_models(&self) -> Vec<Value> {
        openrouter_models_snapshot()
    }

    fn default_model(&self) -> Option<String> {
        Some(OPENROUTER_DEFAULT_MODEL.to_owned())
    }

    async fn generate(&self, request: ImageGenRequest) -> Result<Value, ProviderFailure> {
        let prompt = request.prompt.trim();
        if prompt.is_empty() {
            return Err(missing_prompt());
        }
        let config = config_for(&self.profile);
        let base = resolve_base(
            &self.profile,
            &config.openrouter.base_url,
            &["OPENROUTER_BASE_URL"],
            OPENROUTER_DEFAULT_BASE_URL,
        );
        let Some(api_key) = resolve_key(&self.profile, "", "", &["OPENROUTER_API_KEY"], &base)
        else {
            return Err(failure(
                "No OpenRouter credentials found. Configure OpenRouter in `hermes tools` → Image Generation.",
                "missing_api_key",
            ));
        };
        let mut references = Vec::new();
        if let Some(url) = &request.image_url {
            references.push(url.clone());
        }
        if let Some(urls) = &request.reference_image_urls {
            references.extend(urls.iter().cloned());
        }
        let chain = openrouter_resolve_chain(&self.profile, request.model.as_deref());
        let mut last_error: Option<ProviderFailure> = None;
        for (index, model_id) in chain.iter().enumerate() {
            let images_api =
                openrouter_select_surface(&self.profile, model_id, &base, &api_key).await;
            let (outcome, retry_reason) = if images_api {
                let model = or_image_api_model(model_id).unwrap_or(&OR_UNKNOWN_IMAGE_API_MODEL);
                openrouter_image_api_once(
                    &self.profile,
                    &base,
                    &api_key,
                    model_id,
                    model,
                    &request,
                    &references,
                )
                .await
            } else {
                openrouter_chat_once(
                    &self.profile,
                    &base,
                    &api_key,
                    model_id,
                    &request,
                    &references,
                )
                .await
            };
            match outcome {
                Ok(value) => return Ok(value),
                Err(error) => {
                    last_error = Some(error);
                    if retry_reason.is_none() || index + 1 == chain.len() {
                        break;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| {
            failure(
                "OpenRouter image generation failed after trying all candidate models.",
                "api_error",
            )
        }))
    }
}

// ---------------------------------------------------------------------------
// xAI Imagine image wire
// ---------------------------------------------------------------------------

pub const XAI_DEFAULT_IMAGE_MODEL: &str = "grok-imagine-image";
pub const XAI_EDIT_FALLBACK_MODEL: &str = "grok-imagine-image-quality";
const XAI_DEFAULT_BASE_URL: &str = "https://api.x.ai/v1";
const XAI_MAX_SOURCE_IMAGES: usize = 3;

const XAI_CURATED_MODELS: &[(&str, &str, &str, &str)] = &[
    (
        "grok-imagine-image",
        "Grok Imagine Image",
        "~5-10s",
        "Fast, high-quality",
    ),
    (
        "grok-imagine-image-2.0",
        "Grok Imagine Image 2.0",
        "~10-20s",
        "Typography/layout-aware; legible small text; strongest quality.",
    ),
    (
        "grok-imagine-image-quality",
        "Grok Imagine Image (Quality)",
        "~10-20s",
        "Higher fidelity / detail; slower than the standard model.",
    ),
];

static XAI_LIVE_CACHE: LazyLock<CatalogCache<Vec<XaiLiveRow>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn xai_base(profile: &Path, config: &ImageGenConfig) -> String {
    resolve_base(
        profile,
        &config.xai.base_url,
        &["XAI_BASE_URL"],
        XAI_DEFAULT_BASE_URL,
    )
}

fn xai_api_key(profile: &Path, base: &str) -> Option<String> {
    resolve_key(profile, "", "", &["XAI_API_KEY"], base)
}

fn xai_static_catalog() -> BTreeMap<String, Value> {
    let mut catalog = BTreeMap::new();
    for (id, display, speed, strengths) in XAI_CURATED_MODELS {
        catalog.insert(
            (*id).to_owned(),
            json!({
                "id": id,
                "display": display,
                "speed": speed,
                "strengths": strengths,
                "input_modalities": []
            }),
        );
    }
    catalog
}

async fn xai_live_models(
    _profile: &Path,
    base: &str,
    api_key: &str,
) -> BTreeMap<String, Vec<String>> {
    let key = format!("{base}|{}", api_key.len());
    if let Ok(cache) = XAI_LIVE_CACHE.lock()
        && let Some((fetched_at, rows)) = cache.get(&key)
        && now_secs() - fetched_at < CATALOG_TTL_SECS
    {
        return rows.iter().cloned().collect();
    }
    let client = reqwest::Client::new();
    let request = client
        .get(format!("{base}/image-generation-models"))
        .bearer_auth(api_key)
        .header("User-Agent", "Hermes-Agent");
    let mut rows: Vec<XaiLiveRow> = Vec::new();
    if let Ok((status, bytes)) = send_request(request, Duration::from_secs(10)).await
        && (200..300).contains(&status)
        && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
    {
        let entries = value
            .get("models")
            .and_then(Value::as_array)
            .or_else(|| value.get("data").and_then(Value::as_array));
        for entry in entries.into_iter().flatten() {
            let Some(id) = entry
                .get("id")
                .or_else(|| entry.get("name"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|id| !id.is_empty())
            else {
                continue;
            };
            let modalities = entry
                .get("input_modalities")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            rows.push((id.to_owned(), modalities));
        }
    }
    if let Ok(mut cache) = XAI_LIVE_CACHE.lock() {
        cache.insert(key, (now_secs(), rows.clone()));
    }
    rows.into_iter().collect()
}

async fn xai_catalog(profile: &Path, base: &str, api_key: &str) -> BTreeMap<String, Value> {
    let live = xai_live_models(profile, base, api_key).await;
    let mut catalog = xai_static_catalog();
    if live.is_empty() {
        return catalog;
    }
    let mut merged = BTreeMap::new();
    for (id, modalities) in live {
        let entry = catalog.get(&id).cloned().unwrap_or_else(|| {
            json!({
                "id": id,
                "display": id,
                "speed": "",
                "strengths": "New xAI Imagine model (from live xAI catalog)",
                "input_modalities": []
            })
        });
        let mut entry = entry;
        entry["input_modalities"] = json!(modalities);
        merged.insert(id, entry);
    }
    for (id, entry) in catalog {
        merged.entry(id).or_insert(entry);
    }
    catalog = merged;
    catalog
}

fn xai_resolve_model(
    request_model: Option<&str>,
    env_model: Option<&str>,
    configured_model: Option<&str>,
    catalog: &BTreeMap<String, Value>,
) -> (String, Value) {
    for candidate in [request_model, env_model, configured_model]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|candidate| !candidate.is_empty())
    {
        if let Some(entry) = catalog.get(candidate) {
            return (candidate.to_owned(), entry.clone());
        }
    }
    catalog
        .get(XAI_DEFAULT_IMAGE_MODEL)
        .cloned()
        .map(|entry| (XAI_DEFAULT_IMAGE_MODEL.to_owned(), entry))
        .unwrap_or_else(|| {
            (
                XAI_DEFAULT_IMAGE_MODEL.to_owned(),
                json!({"id": XAI_DEFAULT_IMAGE_MODEL, "input_modalities": []}),
            )
        })
}

fn xai_resolve_edit_model(
    request_model: Option<&str>,
    env_model: Option<&str>,
    configured_model: Option<&str>,
    catalog: &BTreeMap<String, Value>,
) -> String {
    let explicit = request_model
        .or(env_model)
        .or(configured_model)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(model) = explicit
        && let Some(entry) = catalog.get(model)
        && entry
            .get("input_modalities")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(|item| item.as_str() == Some("image")))
    {
        return model.to_owned();
    }
    XAI_EDIT_FALLBACK_MODEL.to_owned()
}

fn xai_resolution(controls: Option<&Map<String, Value>>) -> String {
    let candidate = controls
        .and_then(|map| map.get("resolution"))
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if matches!(candidate.as_str(), "1k" | "2k") {
        candidate
    } else {
        "1k".to_owned()
    }
}

pub(crate) fn xai_storage_options(
    profile: &Path,
    section: &str,
    filename_prefix: &str,
    extension: &str,
) -> Option<Value> {
    let config = media::media_config(profile);
    let storage = match section {
        "video_gen" => config.video_gen.xai.storage,
        _ => config.image_gen.xai.storage,
    };
    if !storage.enabled {
        return None;
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let filename = format!(
        "{filename_prefix}-{secs}-{}.{extension}",
        &nonce[..8.min(nonce.len())]
    );
    let mut payload = Map::new();
    payload.insert("filename".to_owned(), json!(filename));
    payload.insert("public_url".to_owned(), json!(storage.public_url));
    if let Some(expires_after) = storage.expires_after {
        payload.insert("expires_after".to_owned(), json!(expires_after));
    }
    Some(Value::Object(payload))
}

fn xai_image_field(source: &str) -> Result<Value, ProviderFailure> {
    let trimmed = source.trim();
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("data:")
    {
        return Ok(json!({"url": trimmed, "type": "image_url"}));
    }
    let path = PathBuf::from(trimmed);
    if let Some(blocked) = media::credential_read_block(trimmed, &path) {
        return Err(failure(blocked, "io_error"));
    }
    if !path.is_file() {
        return Err(failure(
            "image_url must be a public HTTPS URL or data URI (e.g. the `image`/`public_url` from a prior Imagine result)",
            "invalid_image_url",
        ));
    }
    let bytes = std::fs::read(&path).map_err(|error| {
        failure(
            format!("Could not load source image for editing: {error}"),
            "io_error",
        )
    })?;
    if bytes.len() > media::MAX_INGEST_BYTES {
        return Err(failure(
            format!("Source image exceeds {} bytes", media::MAX_INGEST_BYTES),
            "invalid_image_url",
        ));
    }
    let mime = media::image_mime_for_path(trimmed);
    Ok(json!({
        "url": format!("data:{mime};base64,{}", BASE64.encode(bytes)),
        "type": "image_url"
    }))
}

pub struct XaiImageProvider {
    profile: PathBuf,
}

#[async_trait]
impl ImageGenProvider for XaiImageProvider {
    fn name(&self) -> &str {
        "xai"
    }

    fn display_name(&self) -> &str {
        "xAI (Grok)"
    }

    fn is_available(&self) -> bool {
        let config = config_for(&self.profile);
        let base = xai_base(&self.profile, &config);
        xai_api_key(&self.profile, &base).is_some()
    }

    fn capabilities(&self) -> Value {
        json!({
            "modalities": ["text", "image"],
            "max_reference_images": 2,
            "max_source_images": XAI_MAX_SOURCE_IMAGES
        })
    }

    fn list_models(&self) -> Vec<Value> {
        xai_static_catalog().into_values().collect()
    }

    fn default_model(&self) -> Option<String> {
        Some(XAI_DEFAULT_IMAGE_MODEL.to_owned())
    }

    async fn generate(&self, request: ImageGenRequest) -> Result<Value, ProviderFailure> {
        let prompt = request.prompt.trim();
        if prompt.is_empty() {
            return Err(missing_prompt());
        }
        let config = config_for(&self.profile);
        let base = xai_base(&self.profile, &config);
        let Some(api_key) = xai_api_key(&self.profile, &base) else {
            return Err(failure(
                "No xAI credentials found. Configure xAI OAuth in `hermes model` or set XAI_API_KEY.",
                "missing_api_key",
            ));
        };
        let catalog = xai_catalog(&self.profile, &base, &api_key).await;
        let env_model = media::profile_env(&self.profile, "XAI_IMAGE_MODEL");
        let configured = (!config.xai.model.trim().is_empty()).then(|| config.xai.model.trim());
        let mut sources = Vec::new();
        if let Some(url) = request
            .image_url
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            sources.push(url.to_owned());
        }
        if let Some(urls) = &request.reference_image_urls {
            for url in urls {
                let trimmed = url.trim();
                if !trimmed.is_empty() {
                    sources.push(trimmed.to_owned());
                }
            }
        }
        if sources.len() > XAI_MAX_SOURCE_IMAGES {
            return Err(failure(
                format!("xAI image editing supports at most {XAI_MAX_SOURCE_IMAGES} source images"),
                "too_many_references",
            ));
        }
        let is_edit = !sources.is_empty();
        let (model_id, _meta) = if is_edit {
            let model = xai_resolve_edit_model(
                request.model.as_deref(),
                env_model.as_deref(),
                configured,
                &catalog,
            );
            (model, Value::Null)
        } else {
            xai_resolve_model(
                request.model.as_deref(),
                env_model.as_deref(),
                configured,
                &catalog,
            )
        };
        let mut payload = Map::new();
        payload.insert("model".to_owned(), json!(model_id));
        payload.insert("prompt".to_owned(), json!(prompt));
        let endpoint = if is_edit {
            let mut fields = Vec::new();
            for source in &sources {
                fields.push(xai_image_field(source)?);
            }
            if fields.len() == 1 {
                payload.insert("image".to_owned(), fields.remove(0));
            } else {
                payload.insert("images".to_owned(), Value::Array(fields));
            }
            format!("{base}/images/edits")
        } else {
            let aspect = match request.aspect_ratio.as_str() {
                "landscape" => "16:9",
                "portrait" => "9:16",
                "4:3" | "3:4" | "3:2" | "2:3" => request.aspect_ratio.as_str(),
                _ => "1:1",
            };
            payload.insert("aspect_ratio".to_owned(), json!(aspect));
            payload.insert(
                "resolution".to_owned(),
                json!(xai_resolution(request.controls.as_ref())),
            );
            format!("{base}/images/generations")
        };
        let storage_options =
            xai_storage_options(&self.profile, "image_gen", "hermes-xai-image", "png");
        if let Some(options) = &storage_options {
            payload.insert("storage_options".to_owned(), options.clone());
        }
        let client = reqwest::Client::new();
        let response = client
            .post(&endpoint)
            .bearer_auth(&api_key)
            .header("User-Agent", "Hermes-Agent")
            .json(&Value::Object(payload.clone()));
        let (status, bytes) = match send_request(response, Duration::from_secs(120)).await {
            Ok(value) => value,
            Err((message, timeout)) => {
                return Err(failure(
                    format!("xAI image generation failed: {message}"),
                    if timeout { "timeout" } else { "api_error" },
                ));
            }
        };
        let result = parse_json_body(status, bytes);
        if !(200..300).contains(&status) {
            let detail = http_error_detail(&result);
            return Err(failure(
                format!("xAI image generation failed (HTTP {status}): {detail}"),
                "api_error",
            ));
        }
        let HttpResult::Json(body) = result else {
            return Err(failure("xAI returned a non-JSON response", "api_error"));
        };
        let first = body
            .get("data")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .cloned()
            .ok_or_else(|| failure("xAI returned no image data", "empty_response"))?;
        let file_output = first
            .get("file_output")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let public_url = file_output
            .get("public_url")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let image_ref = if let Some(url) = &public_url {
            url.clone()
        } else if let Some(encoded) = first
            .get("b64_json")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        {
            media::save_generated_image_b64(&self.profile, encoded, &format!("xai_{model_id}"))
                .map_err(|error| {
                    failure(
                        format!("Could not save image to cache: {error}"),
                        "io_error",
                    )
                })?
                .display()
                .to_string()
        } else if let Some(url) = first
            .get("url")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        {
            media::cache_generated_image_url_best_effort(
                &self.profile,
                url.trim(),
                &format!("xai_{model_id}"),
            )
            .await
        } else {
            return Err(failure(
                "xAI response contained neither b64_json nor URL",
                "empty_response",
            ));
        };
        let mut extra = Map::new();
        extra.insert(
            "storage_enabled".to_owned(),
            json!(config.xai.storage.enabled),
        );
        if !is_edit {
            extra.insert(
                "resolution".to_owned(),
                payload.get("resolution").cloned().unwrap_or(json!("1k")),
            );
        }
        if let Some(url) = &public_url {
            extra.insert("public_url".to_owned(), json!(url));
        }
        for key in [
            "filename",
            "expires_at",
            "public_url_expires_at",
            "public_url_error",
            "storage_error",
        ] {
            if let Some(value) = file_output.get(key) {
                extra.insert(key.to_owned(), value.clone());
            }
        }
        if let Some(usage) = body.get("usage")
            && !usage.is_null()
        {
            extra.insert("usage".to_owned(), usage.clone());
        }
        let mut envelope = Map::new();
        envelope.insert("success".to_owned(), json!(true));
        envelope.insert("image".to_owned(), json!(image_ref));
        envelope.insert("model".to_owned(), json!(model_id));
        envelope.insert("prompt".to_owned(), json!(prompt));
        envelope.insert("aspect_ratio".to_owned(), json!(request.aspect_ratio));
        envelope.insert("provider".to_owned(), json!("xai"));
        envelope.insert(
            "modality".to_owned(),
            json!(if is_edit { "image" } else { "text" }),
        );
        for (key, value) in extra {
            envelope.insert(key, value);
        }
        Ok(Value::Object(envelope))
    }
}

// ---------------------------------------------------------------------------
// DeepInfra image wire
// ---------------------------------------------------------------------------

const DEEPINFRA_DEFAULT_BASE_URL: &str = "https://api.deepinfra.com/v1/openai";
const DEEPINFRA_MODELS_QUERY: &str = "filter=true&sort_by=hermes";

static DEEPINFRA_CATALOG_CACHE: LazyLock<CatalogCache<Vec<Value>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

async fn deepinfra_catalog(_profile: &Path, base: &str, api_key: Option<&str>) -> Vec<Value> {
    if let Ok(cache) = DEEPINFRA_CATALOG_CACHE.lock()
        && let Some((fetched_at, rows)) = cache.get(base)
        && now_secs() - fetched_at < CATALOG_TTL_SECS
    {
        return rows.clone();
    }
    let client = reqwest::Client::new();
    let mut request = client
        .get(format!("{base}/models?{DEEPINFRA_MODELS_QUERY}"))
        .header("User-Agent", "Hermes-Agent");
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let mut rows = Vec::new();
    if let Ok((status, bytes)) = send_request(request, Duration::from_secs(5)).await
        && (200..300).contains(&status)
        && let Ok(value) = serde_json::from_slice::<Value>(&bytes)
    {
        for item in value
            .get("data")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let Some(id) = item.get("id").and_then(Value::as_str) else {
                continue;
            };
            let Some(metadata) = item.get("metadata").filter(|metadata| metadata.is_object())
            else {
                continue;
            };
            let tags: Vec<&str> = metadata
                .get("tags")
                .and_then(Value::as_array)
                .map(|items| items.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if !tags.contains(&"image-gen") {
                continue;
            }
            let display = id.split('/').next_back().unwrap_or(id);
            let mut row = Map::new();
            row.insert("id".to_owned(), json!(id));
            row.insert("display".to_owned(), json!(display));
            row.insert(
                "strengths".to_owned(),
                json!(
                    metadata
                        .get("description")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                ),
            );
            if let Some(price) = metadata
                .pointer("/pricing/per_image_unit")
                .and_then(Value::as_f64)
            {
                row.insert("price".to_owned(), json!(format!("${price:.4}/image")));
            }
            for key in ["default_width", "default_height", "default_iterations"] {
                if let Some(value) = metadata.get(key) {
                    row.insert(key.to_owned(), value.clone());
                }
            }
            rows.push(Value::Object(row));
        }
    }
    if let Ok(mut cache) = DEEPINFRA_CATALOG_CACHE.lock() {
        cache.insert(base.to_owned(), (now_secs(), rows.clone()));
    }
    rows
}

pub struct DeepInfraImageProvider {
    profile: PathBuf,
}

#[async_trait]
impl ImageGenProvider for DeepInfraImageProvider {
    fn name(&self) -> &str {
        "deepinfra"
    }

    fn display_name(&self) -> &str {
        "DeepInfra"
    }

    fn is_available(&self) -> bool {
        let config = config_for(&self.profile);
        let base = resolve_base(
            &self.profile,
            &config.deepinfra.base_url,
            &["DEEPINFRA_BASE_URL"],
            DEEPINFRA_DEFAULT_BASE_URL,
        );
        resolve_key(&self.profile, "", "", &["DEEPINFRA_API_KEY"], &base).is_some()
    }

    fn capabilities(&self) -> Value {
        json!({"modalities": ["text"], "max_reference_images": 0})
    }

    async fn generate(&self, request: ImageGenRequest) -> Result<Value, ProviderFailure> {
        let prompt = request.prompt.trim();
        if prompt.is_empty() {
            return Err(missing_prompt());
        }
        if request.image_url.is_some()
            || request
                .reference_image_urls
                .as_ref()
                .is_some_and(|urls| !urls.is_empty())
        {
            return Err(failure(
                "DeepInfra image generation is text-to-image only in this backend; image_url and reference_image_urls are unsupported.",
                "modality_unsupported",
            ));
        }
        let config = config_for(&self.profile);
        let base = resolve_base(
            &self.profile,
            &config.deepinfra.base_url,
            &["DEEPINFRA_BASE_URL"],
            DEEPINFRA_DEFAULT_BASE_URL,
        );
        let Some(api_key) = resolve_key(&self.profile, "", "", &["DEEPINFRA_API_KEY"], &base)
        else {
            return Err(failure(
                "DEEPINFRA_API_KEY not set. Run `hermes tools` → Image Generation → DeepInfra to configure, or `hermes setup` to add the key.",
                "auth_required",
            ));
        };
        let catalog = deepinfra_catalog(&self.profile, &base, Some(&api_key)).await;
        let model_id = request
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty())
            .map(str::to_owned)
            .or_else(|| media::profile_env(&self.profile, "DEEPINFRA_IMAGE_MODEL"))
            .or_else(|| {
                let model = config.deepinfra.model.trim();
                (!model.is_empty()).then(|| model.to_owned())
            })
            .or_else(|| {
                catalog
                    .first()
                    .and_then(|row| row.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .ok_or_else(|| {
                failure(
                    "No DeepInfra image-gen model available. Pin one in config.yaml under image_gen.deepinfra.model, set DEEPINFRA_IMAGE_MODEL, or check connectivity to api.deepinfra.com so the live catalog can be fetched.",
                    "no_model_available",
                )
            })?;
        let size = openai_size(&request.aspect_ratio);
        let payload = json!({
            "model": model_id,
            "prompt": prompt,
            "size": size,
            "n": 1
        });
        let client = reqwest::Client::new();
        let response = client
            .post(format!("{base}/images/generations"))
            .bearer_auth(&api_key)
            .json(&payload);
        let (status, bytes) = match send_request(response, HTTP_TIMEOUT).await {
            Ok(value) => value,
            Err((message, timeout)) => {
                return Err(failure(
                    format!("DeepInfra image generation failed: {message}"),
                    if timeout { "timeout" } else { "api_error" },
                ));
            }
        };
        let result = parse_json_body(status, bytes);
        if !(200..300).contains(&status) {
            let detail = http_error_detail(&result);
            return Err(failure(
                format!("DeepInfra image generation failed (HTTP {status}): {detail}"),
                "api_error",
            ));
        }
        let HttpResult::Json(body) = result else {
            return Err(failure(
                "DeepInfra returned a non-JSON response",
                "api_error",
            ));
        };
        let first = body
            .get("data")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .ok_or_else(|| failure("DeepInfra returned no image data", "empty_response"))?;
        let slug = model_id
            .split('/')
            .next_back()
            .unwrap_or(&model_id)
            .replace(':', "_");
        let prefix = format!("deepinfra_{slug}");
        let image_ref = if let Some(encoded) = first
            .get("b64_json")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        {
            media::save_generated_image_b64(&self.profile, encoded, &prefix)
                .map_err(|error| {
                    failure(
                        format!("Could not save image to cache: {error}"),
                        "io_error",
                    )
                })?
                .display()
                .to_string()
        } else if let Some(url) = first
            .get("url")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        {
            media::cache_generated_image_url_best_effort(&self.profile, url.trim(), &prefix).await
        } else {
            return Err(failure(
                "DeepInfra response contained neither b64_json nor URL",
                "empty_response",
            ));
        };
        Ok(json!({
            "success": true,
            "image": image_ref,
            "model": model_id,
            "prompt": prompt,
            "aspect_ratio": request.aspect_ratio,
            "provider": "deepinfra",
            "modality": "text",
            "size": size
        }))
    }
}

// ---------------------------------------------------------------------------
// Meta Model API (`muse-image`) wire
// ---------------------------------------------------------------------------

pub const META_DEFAULT_MODEL: &str = "muse-image-1.0";
pub const META_DEFAULT_BASE_URL: &str = "https://api.meta.ai/v1";
const META_MODELS: &[(&str, &str, &str, &str, &str)] = &[(
    "muse-image-1.0",
    "Muse Image 1.0",
    "~10s",
    "Meta Model API image generation",
    "$0.01/image",
)];

fn meta_api_key(profile: &Path, base: &str) -> Option<String> {
    resolve_key(
        profile,
        "",
        "",
        &["MODEL_API_KEY", "META_API_KEY", "META_MODEL_API_KEY"],
        base,
    )
}

pub struct MetaImageProvider {
    profile: PathBuf,
}

#[async_trait]
impl ImageGenProvider for MetaImageProvider {
    fn name(&self) -> &str {
        "meta-ai"
    }

    fn display_name(&self) -> &str {
        "Meta Model API"
    }

    fn is_available(&self) -> bool {
        let config = config_for(&self.profile);
        let base = resolve_base(
            &self.profile,
            &config.meta_ai.base_url,
            &["META_BASE_URL"],
            META_DEFAULT_BASE_URL,
        );
        meta_api_key(&self.profile, &base).is_some()
    }

    fn capabilities(&self) -> Value {
        json!({"modalities": ["text"], "max_reference_images": 0})
    }

    fn list_models(&self) -> Vec<Value> {
        META_MODELS
            .iter()
            .map(|(id, display, speed, strengths, price)| {
                json!({
                    "id": id,
                    "display": display,
                    "speed": speed,
                    "strengths": strengths,
                    "price": price
                })
            })
            .collect()
    }

    fn default_model(&self) -> Option<String> {
        Some(META_DEFAULT_MODEL.to_owned())
    }

    async fn generate(&self, request: ImageGenRequest) -> Result<Value, ProviderFailure> {
        let prompt = request.prompt.trim();
        if prompt.is_empty() {
            return Err(missing_prompt());
        }
        let config = config_for(&self.profile);
        let base = resolve_base(
            &self.profile,
            &config.meta_ai.base_url,
            &["META_BASE_URL"],
            META_DEFAULT_BASE_URL,
        );
        let Some(api_key) = meta_api_key(&self.profile, &base) else {
            return Err(failure(
                "META_MODEL_API_KEY not set. Run `hermes tools` -> Image Generation -> Meta Model API to configure.",
                "auth_required",
            ));
        };
        let known = |candidate: &str| META_MODELS.iter().find(|(id, ..)| *id == candidate);
        let env_model = media::profile_env(&self.profile, "META_IMAGE_MODEL");
        let scoped = (!config.meta_ai.model.trim().is_empty()).then(|| config.meta_ai.model.trim());
        let model_id = [
            request.model.as_deref().map(str::trim),
            env_model.as_deref(),
            scoped,
        ]
        .into_iter()
        .flatten()
        .find_map(|candidate| known(candidate).map(|(id, ..)| (*id).to_owned()))
        .unwrap_or_else(|| META_DEFAULT_MODEL.to_owned());
        let size = openai_size(&request.aspect_ratio);
        let payload = json!({
            "model": model_id,
            "prompt": prompt,
            "size": size,
            "n": 1
        });
        let client = reqwest::Client::new();
        let response = client
            .post(format!("{base}/images/generations"))
            .bearer_auth(&api_key)
            .json(&payload);
        let (status, bytes) = match send_request(response, HTTP_TIMEOUT).await {
            Ok(value) => value,
            Err((message, timeout)) => {
                return Err(failure(
                    format!("Meta image generation failed: {message}"),
                    if timeout { "timeout" } else { "api_error" },
                ));
            }
        };
        let result = parse_json_body(status, bytes);
        if !(200..300).contains(&status) {
            let detail = http_error_detail(&result);
            return Err(failure(
                format!("Meta image generation failed (HTTP {status}): {detail}"),
                "api_error",
            ));
        }
        let HttpResult::Json(body) = result else {
            return Err(failure("Meta returned a non-JSON response", "api_error"));
        };
        let first = body
            .get("data")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .ok_or_else(|| failure("Meta response contained no image data", "empty_response"))?;
        let image_ref = if let Some(encoded) = first
            .get("b64_json")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        {
            media::save_generated_image_b64(&self.profile, encoded, "meta")
                .map_err(|error| {
                    failure(format!("Failed to save Meta image: {error}"), "io_error")
                })?
                .display()
                .to_string()
        } else if let Some(url) = first
            .get("url")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
        {
            media::save_generated_image_url(&self.profile, url.trim(), "meta")
                .await
                .map_err(|error| {
                    failure(format!("Failed to save Meta image: {error}"), "io_error")
                })?
                .display()
                .to_string()
        } else {
            return Err(failure(
                "Meta response contained neither b64_json nor URL",
                "empty_response",
            ));
        };
        let mut envelope = Map::new();
        envelope.insert("success".to_owned(), json!(true));
        envelope.insert("image".to_owned(), json!(image_ref));
        envelope.insert("model".to_owned(), json!(model_id));
        envelope.insert("prompt".to_owned(), json!(prompt));
        envelope.insert("aspect_ratio".to_owned(), json!(request.aspect_ratio));
        envelope.insert("provider".to_owned(), json!("meta-ai"));
        envelope.insert("modality".to_owned(), json!("text"));
        envelope.insert("size".to_owned(), json!(size));
        if let Some(revised) = first
            .get("revised_prompt")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            envelope.insert("revised_prompt".to_owned(), json!(revised));
        }
        Ok(Value::Object(envelope))
    }
}
