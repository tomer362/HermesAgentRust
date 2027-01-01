//! Built-in Krea image backend: `krea-3` (generates and edits) and `krea-2` Medium / Large /
//! Medium Turbo, with direct Krea API access and the managed Nous Subscription gateway route.
//!
//! Mirrors `plugins/image_gen/krea/__init__.py` and the managed Krea fallback seam in
//! `tools/image_generation_tool.py` at the pinned upstream commit. The async job API is
//! spoken over an injectable base URL (`image_gen.krea.base_url` / `KREA_BASE_URL` / vendor
//! gateway URL) so loopback fakes are deterministic, and submit failures that prove Krea
//! created no job (`unreachable` or HTTP 429) are marked fallback-eligible for FAL fallback.

use std::path::Path;
use std::time::{Duration, Instant};

use hermes_config::media::ImageGenConfig;
use serde_json::{Map, Value, json};

use crate::media::{self, MediaKind, resolve_media, timeout_secs};
use crate::media_providers::{self, ManagedGateway};

pub const DEFAULT_KREA_BASE_URL: &str = "https://api.krea.ai";
pub const DEFAULT_KREA_MODEL: &str = "krea-2-medium";
pub const KREA_ENHANCE_PATH: &str = "/generate/enhance/krea/enhance";
const DEFAULT_KREA_RESOLUTION: &str = "1K";
const DEFAULT_STYLE_REFERENCE_STRENGTH: f64 = 0.6;
const MAX_STYLE_REFERENCES: usize = 10;
const MAX_KREA3_REFERENCE_IMAGES: usize = 4;
const POLL_DEADLINE: Duration = Duration::from_secs(180);
const POLL_INTERVAL: Duration = Duration::from_millis(150);
const RETRYABLE_POLL_STATUSES: [u16; 8] = [408, 409, 425, 429, 500, 502, 503, 504];

#[derive(Debug, Clone)]
pub struct KreaFailure {
    pub error: String,
    pub error_type: &'static str,
    pub model: String,
    /// True only when the submit provably never created a billable job (unreachable or 429).
    pub fallback_eligible: bool,
}

impl KreaFailure {
    fn new(error: impl Into<String>, error_type: &'static str, model: &str) -> Self {
        Self {
            error: error.into(),
            error_type,
            model: model.to_owned(),
            fallback_eligible: false,
        }
    }

    fn fallback(mut self) -> Self {
        self.fallback_eligible = true;
        self
    }
}

#[derive(Clone, Copy, Debug)]
struct KreaModel {
    id: &'static str,
    path: &'static str,
    edit: bool,
}

fn model_meta(id: &str) -> Option<KreaModel> {
    match id.trim() {
        "krea-3" => Some(KreaModel {
            id: "krea-3",
            path: "/generate/image/krea/krea-3",
            edit: true,
        }),
        "krea-2-medium" => Some(KreaModel {
            id: "krea-2-medium",
            path: "/generate/image/krea/krea-2/medium",
            edit: false,
        }),
        "krea-2-large" => Some(KreaModel {
            id: "krea-2-large",
            path: "/generate/image/krea/krea-2/large",
            edit: false,
        }),
        "krea-2-medium-turbo" => Some(KreaModel {
            id: "krea-2-medium-turbo",
            path: "/generate/image/krea/krea-2/medium-turbo",
            edit: false,
        }),
        _ => None,
    }
}

fn resolve_model(config: &ImageGenConfig, profile: &Path) -> KreaModel {
    let candidates = [
        config.krea.model.trim().to_owned(),
        config.model.trim().to_owned(),
        media::profile_env(profile, "KREA_IMAGE_MODEL").unwrap_or_default(),
    ];
    for candidate in candidates {
        if !candidate.is_empty()
            && let Some(meta) = model_meta(&candidate)
        {
            return meta;
        }
    }
    model_meta(DEFAULT_KREA_MODEL).expect("default Krea model")
}

pub fn capabilities(config: &ImageGenConfig, profile: &Path) -> Value {
    let model = resolve_model(config, profile);
    if model.edit {
        json!({
            "modalities": ["text", "image"],
            "max_reference_images": MAX_KREA3_REFERENCE_IMAGES,
            "supports_upscale": true,
            "creative_controls": ["thinking", "resolution"]
        })
    } else {
        json!({
            "modalities": ["text", "image"],
            "max_reference_images": MAX_STYLE_REFERENCES,
            "supports_upscale": true,
            "creative_controls": ["creativity", "intensity", "complexity", "movement"],
            "source_image_role": "style"
        })
    }
}

fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|parsed| {
        parsed.host_str().is_some_and(|host| {
            matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") || host.starts_with("127.")
        })
    })
}

fn krea_aspect(aspect: &str) -> &'static str {
    match aspect {
        "landscape" => "16:9",
        "portrait" => "9:16",
        _ => "1:1",
    }
}

fn collect_sources(arguments: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(url) = arguments
        .get("image_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        out.push(url.to_owned());
    }
    match arguments.get("reference_image_urls") {
        Some(Value::String(text)) => {
            let text = text.trim();
            if !text.is_empty() && !out.iter().any(|item| item == text) {
                out.push(text.to_owned());
            }
        }
        Some(Value::Array(items)) => {
            for item in items.iter().filter_map(Value::as_str) {
                let text = item.trim();
                if !text.is_empty() && !out.iter().any(|existing| existing == text) {
                    out.push(text.to_owned());
                }
            }
        }
        _ => {}
    }
    out
}

async fn inline_sources(
    profile: &Path,
    sources: &[String],
    model: &str,
) -> Result<Vec<String>, KreaFailure> {
    let mut out = Vec::with_capacity(sources.len());
    for source in sources {
        let trimmed = source.trim();
        if trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
            || trimmed.starts_with("data:image/")
        {
            out.push(trimmed.to_owned());
            continue;
        }
        let resolved = resolve_media(profile, trimmed, MediaKind::Image, timeout_secs(30))
            .await
            .map_err(|error| {
                KreaFailure::new(
                    format!("Could not read source image: {error}"),
                    "io_error",
                    model,
                )
            })?;
        out.push(media::data_url(&resolved.bytes, &resolved.mime));
    }
    let fitted = crate::image_codec::fit_inline_budget(&out, media::MAX_INLINE_SOURCE_CHARS);
    let total: usize = fitted
        .iter()
        .filter(|url| url.starts_with("data:"))
        .map(String::len)
        .sum();
    if total > media::MAX_INLINE_SOURCE_CHARS {
        return Err(KreaFailure::new(
            format!(
                "Local reference images exceed the Krea request budget ({total} > {} chars) even after downscaling; use smaller images or public URLs.",
                media::MAX_INLINE_SOURCE_CHARS
            ),
            "source_too_large",
            model,
        ));
    }
    Ok(fitted)
}

fn resolve_creativity(arguments: &Value) -> &'static str {
    match arguments
        .get("creativity")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("raw") => "raw",
        Some("low") => "low",
        Some("high") => "high",
        _ => "medium",
    }
}

fn build_krea2_payload(
    arguments: &Value,
    prompt: &str,
    aspect: &str,
    sources: &[String],
    managed: bool,
    model: &str,
) -> Result<Value, KreaFailure> {
    let mut payload = Map::new();
    payload.insert("prompt".to_owned(), json!(prompt));
    payload.insert("aspect_ratio".to_owned(), json!(krea_aspect(aspect)));
    payload.insert("resolution".to_owned(), json!(DEFAULT_KREA_RESOLUTION));
    payload.insert(
        "creativity".to_owned(),
        json!(resolve_creativity(arguments)),
    );
    if let Some(seed) = arguments.get("seed").and_then(Value::as_i64) {
        payload.insert("seed".to_owned(), json!(seed));
    }
    for slider in ["intensity", "complexity", "movement"] {
        if let Some(value) = arguments.get(slider).and_then(Value::as_i64)
            && (-100..=100).contains(&value)
        {
            payload.insert(slider.to_owned(), json!(value));
        }
    }
    if let Some(styles) = arguments.get("styles").and_then(Value::as_array)
        && !styles.is_empty()
    {
        payload.insert("styles".to_owned(), Value::Array(styles.clone()));
    }
    if let Some(moodboards) = arguments.get("moodboards").and_then(Value::as_array)
        && !moodboards.is_empty()
    {
        payload.insert("moodboards".to_owned(), json!([moodboards[0]]));
    }
    if managed {
        for (what, key) in [
            ("trained styles (LoRAs)", "styles"),
            ("moodboards", "moodboards"),
        ] {
            if payload.contains_key(key) {
                return Err(KreaFailure::new(
                    format!(
                        "Managed Krea (Nous Subscription) does not support {what}. Set KREA_API_KEY to use Krea directly, or omit `{key}`."
                    ),
                    "unsupported_argument",
                    model,
                ));
            }
        }
    }
    if !sources.is_empty() {
        let refs: Vec<Value> = sources
            .iter()
            .take(MAX_STYLE_REFERENCES)
            .map(|url| {
                json!({
                    "url": url,
                    "strength": DEFAULT_STYLE_REFERENCE_STRENGTH
                })
            })
            .collect();
        payload.insert("image_style_references".to_owned(), Value::Array(refs));
    }
    Ok(Value::Object(payload))
}

fn build_krea3_payload(arguments: &Value, prompt: &str, aspect: &str, sources: &[String]) -> Value {
    let mut payload = Map::new();
    payload.insert("prompt".to_owned(), json!(prompt));
    let resolution = arguments
        .get("resolution")
        .and_then(Value::as_str)
        .map(|value| value.trim().to_ascii_uppercase())
        .filter(|value| matches!(value.as_str(), "1K" | "2K"))
        .unwrap_or_else(|| DEFAULT_KREA_RESOLUTION.to_owned());
    payload.insert("resolution".to_owned(), json!(resolution));
    payload.insert(
        "thinking_mode".to_owned(),
        json!(
            if arguments.get("thinking").and_then(Value::as_str) == Some("high") {
                "high"
            } else {
                "fast"
            }
        ),
    );
    if !sources.is_empty() {
        payload.insert(
            "image_urls".to_owned(),
            json!(
                sources
                    .iter()
                    .take(MAX_KREA3_REFERENCE_IMAGES)
                    .cloned()
                    .collect::<Vec<_>>()
            ),
        );
    } else {
        payload.insert("aspect_ratio".to_owned(), json!(krea_aspect(aspect)));
    }
    if let Some(seed) = arguments.get("seed").and_then(Value::as_i64) {
        payload.insert("seed".to_owned(), json!(seed));
    }
    Value::Object(payload)
}

fn request_error(error: reqwest::Error) -> (String, bool) {
    if error.is_timeout() {
        ("Krea submit timed out (30s)".to_owned(), false)
    } else {
        let unreachable = error.is_connect();
        (
            format!("Krea request failed: {}", error.without_url()),
            unreachable,
        )
    }
}

fn extract_result_url(job: &Value) -> Option<String> {
    let result = job.get("result")?.as_object()?;
    if let Some(urls) = result.get("urls").and_then(Value::as_array) {
        for candidate in urls {
            if let Some(text) = candidate
                .as_str()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return Some(text.to_owned());
            }
        }
    }
    result
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn is_terminal_job(job: &Value) -> bool {
    matches!(
        job.get("status").and_then(Value::as_str),
        Some("completed" | "failed" | "cancelled")
    ) || job
        .get("completed_at")
        .is_some_and(|value| !value.is_null())
}

async fn submit_job(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    model: &KreaModel,
    payload: &Value,
    managed: bool,
) -> Result<String, KreaFailure> {
    let mut request = client
        .post(format!("{}{}", base_url.trim_end_matches('/'), model.path))
        .bearer_auth(token)
        .header("User-Agent", "Hermes-Agent/1.0 (krea-image-gen)")
        .json(payload);
    if managed {
        request = request.header("x-idempotency-key", uuid::Uuid::new_v4().to_string());
    }
    let response = request.send().await.map_err(|error| {
        let (message, unreachable) = request_error(error);
        let failure = KreaFailure::new(message, "api_error", model.id);
        if unreachable {
            failure.fallback()
        } else {
            failure
        }
    })?;
    let status = response.status();
    let bytes = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES)
        .await
        .map_err(|error| KreaFailure::new(error, "api_error", model.id))?;
    if !status.is_success() {
        let detail = media::error_detail(&bytes);
        let mut failure = if managed && (400..500).contains(&status.as_u16()) {
            let hint = if status.as_u16() == 429 {
                "Krea's shared-key concurrency cap was hit — retry shortly.".to_owned()
            } else {
                format!(
                    "Model '{}' may not be enabled/priced on the Nous Portal's Krea gateway. Set KREA_API_KEY to use Krea directly, or pick a different model via `hermes tools` → Image Generation.",
                    model.id
                )
            };
            KreaFailure::new(
                format!(
                    "Nous Subscription Krea gateway rejected '{}' (HTTP {}): {detail}. {hint}",
                    model.id,
                    status.as_u16()
                ),
                "api_error",
                model.id,
            )
        } else {
            KreaFailure::new(
                format!("Krea submit failed ({}): {detail}", status.as_u16()),
                "api_error",
                model.id,
            )
        };
        if status.as_u16() == 429 {
            failure = failure.fallback();
        }
        return Err(failure);
    }
    let body: Value = serde_json::from_slice(&bytes).map_err(|_| {
        KreaFailure::new(
            "Krea returned invalid JSON on submit",
            "invalid_response",
            model.id,
        )
    })?;
    body.get("job_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| {
            KreaFailure::new(
                "Krea submit response missing job_id",
                "invalid_response",
                model.id,
            )
        })
}

async fn poll_job(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    job_id: &str,
    model: &str,
    best_effort: bool,
) -> Result<Option<Value>, KreaFailure> {
    let url = format!("{}/jobs/{}", base_url.trim_end_matches('/'), job_id);
    let deadline = Instant::now() + POLL_DEADLINE;
    let mut last_status: Option<u16> = None;
    loop {
        let response = client.get(&url).bearer_auth(token).send().await;
        match response {
            Ok(response) => {
                let status = response.status().as_u16();
                last_status = Some(status);
                let bytes = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES)
                    .await
                    .map_err(|error| KreaFailure::new(error, "api_error", model))?;
                if (200..300).contains(&status) {
                    let job: Value = match serde_json::from_slice(&bytes) {
                        Ok(job) => job,
                        Err(_) => {
                            if best_effort && Instant::now() < deadline {
                                tokio::time::sleep(POLL_INTERVAL).await;
                                continue;
                            }
                            return Err(KreaFailure::new(
                                format!("Krea poll returned invalid JSON: {job_id}"),
                                "invalid_response",
                                model,
                            ));
                        }
                    };
                    if is_terminal_job(&job) {
                        return Ok(Some(job));
                    }
                } else if !RETRYABLE_POLL_STATUSES.contains(&status) {
                    if best_effort {
                        return Ok(None);
                    }
                    return Err(KreaFailure::new(
                        format!("Krea poll failed ({status}) for job {job_id}"),
                        "api_error",
                        model,
                    ));
                }
            }
            Err(_) => {
                if !best_effort && Instant::now() >= deadline {
                    return Err(KreaFailure::new(
                        format!("Krea poll timed out for job {job_id}"),
                        "timeout",
                        model,
                    ));
                }
            }
        }
        if Instant::now() >= deadline {
            if best_effort {
                return Ok(None);
            }
            return Err(KreaFailure::new(
                format!(
                    "Krea job {job_id} did not complete within {}s (last status: {})",
                    POLL_DEADLINE.as_secs(),
                    last_status.map_or_else(|| "unknown".to_owned(), |status| status.to_string())
                ),
                "timeout",
                model,
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

async fn enhance_image(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    image_url: &str,
    prompt: &str,
    managed: bool,
    model: &str,
) -> Option<String> {
    let payload = json!({
        "image_url": image_url,
        "image_scaling_factor": 2,
        "prompt": prompt
    });
    let mut request = client
        .post(format!(
            "{}{}",
            base_url.trim_end_matches('/'),
            KREA_ENHANCE_PATH
        ))
        .bearer_auth(token)
        .header("User-Agent", "Hermes-Agent/1.0 (krea-image-gen)")
        .json(&payload);
    if managed {
        request = request.header("x-idempotency-key", uuid::Uuid::new_v4().to_string());
    }
    let response = request.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let bytes = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES)
        .await
        .ok()?;
    let body: Value = serde_json::from_slice(&bytes).ok()?;
    let job_id = body.get("job_id").and_then(Value::as_str)?;
    let job = poll_job(client, base_url, token, job_id, model, true)
        .await
        .ok()??;
    if matches!(
        job.get("status").and_then(Value::as_str),
        Some("failed" | "cancelled")
    ) {
        return None;
    }
    extract_result_url(&job)
}

/// Run one Krea generation request (direct or managed gateway).
pub async fn generate(
    profile: &Path,
    config: &ImageGenConfig,
    arguments: &Value,
    prompt: &str,
    aspect: &str,
    gateway: &dyn ManagedGateway,
) -> Result<Value, KreaFailure> {
    let model = resolve_model(config, profile);
    let selection = media_providers::selection_name(&config.provider, config.use_gateway);
    let direct_key = media::profile_env(profile, "KREA_API_KEY");
    let direct_base = media::endpoint_override(
        profile,
        &config.krea.base_url,
        &["KREA_BASE_URL"],
        DEFAULT_KREA_BASE_URL,
    );
    if selection.as_deref() == Some("krea") && direct_key.is_none() && !is_loopback(&direct_base) {
        return Err(KreaFailure::new(
            media_providers::selection_error("image_gen", "krea", "KREA_API_KEY is not set"),
            "auth_required",
            model.id,
        ));
    }
    let managed_route = media_providers::resolve_krea_gateway(
        profile,
        "image_gen",
        selection.as_deref(),
        gateway,
        direct_key.is_some() || is_loopback(&direct_base),
    )
    .map_err(|error| KreaFailure::new(error, "auth_required", model.id))?;
    let (base_url, token, managed) = match managed_route {
        Some(route) => {
            if route.gateway_origin.trim().is_empty() {
                return Err(KreaFailure::new(
                    media_providers::selection_error(
                        "image_gen",
                        "nous",
                        "the Nous Tool Gateway is not available (not entitled or unreachable)",
                    ),
                    "auth_required",
                    model.id,
                ));
            }
            (route.gateway_origin, route.user_token, true)
        }
        None => {
            let token = direct_key
                .or_else(|| is_loopback(&direct_base).then(|| "not-needed".to_owned()))
                .ok_or_else(|| {
                    KreaFailure::new(
                        "KREA_API_KEY not set. Run `hermes tools` → Image Generation → Krea to configure, get a key at https://www.krea.ai/settings/api-tokens, or sign in to a Nous account with the managed Krea gateway enabled (`hermes setup`).",
                        "auth_required",
                        model.id,
                    )
                })?;
            (direct_base, token, false)
        }
    };
    let sources = collect_sources(arguments);
    let inlined = inline_sources(profile, &sources, model.id).await?;
    let payload = if model.edit {
        build_krea3_payload(arguments, prompt, aspect, &inlined)
    } else {
        build_krea2_payload(arguments, prompt, aspect, &inlined, managed, model.id)?
    };
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| KreaFailure::new(error.to_string(), "api_error", model.id))?;
    let job_id = submit_job(&client, &base_url, &token, &model, &payload, managed).await?;
    let job = poll_job(&client, &base_url, &token, &job_id, model.id, false)
        .await?
        .ok_or_else(|| KreaFailure::new("Krea poll returned no job", "empty_response", model.id))?;
    let status = job.get("status").and_then(Value::as_str).unwrap_or("");
    if status == "failed" {
        let detail = job
            .get("result")
            .and_then(|result| result.get("error"))
            .map(|error| {
                error
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| error.to_string())
            })
            .unwrap_or_else(|| "unknown error".to_owned());
        return Err(KreaFailure::new(
            format!("Krea job {job_id} failed: {detail}"),
            "api_error",
            model.id,
        ));
    }
    if status == "cancelled" {
        return Err(KreaFailure::new(
            format!("Krea job {job_id} was cancelled"),
            "cancelled",
            model.id,
        ));
    }
    let mut image_url = extract_result_url(&job).ok_or_else(|| {
        KreaFailure::new(
            "Krea result contained no image URL",
            "empty_response",
            model.id,
        )
    })?;
    let mut upscaled = false;
    let upscale_requested = arguments
        .get("upscale")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if upscale_requested
        && let Some(enhanced) = enhance_image(
            &client, &base_url, &token, &image_url, prompt, managed, model.id,
        )
        .await
    {
        image_url = enhanced;
        upscaled = true;
    }
    // Krea result URLs expire; materialize locally best-effort and fall back to the bare URL.
    let image_ref = if image_url.starts_with("http://") || image_url.starts_with("https://") {
        media::cache_generated_image_url_best_effort(
            profile,
            &image_url,
            &format!("krea_{}", model.id),
        )
        .await
    } else {
        image_url.clone()
    };
    let mut extra = Map::new();
    if let Some(value) = payload.get("resolution") {
        extra.insert("resolution".to_owned(), value.clone());
    }
    if let Some(value) = payload.get("aspect_ratio") {
        extra.insert("krea_aspect_ratio".to_owned(), value.clone());
    }
    for key in ["creativity", "thinking_mode"] {
        if let Some(value) = payload.get(key) {
            extra.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(completed_at) = job.get("completed_at").filter(|value| value.is_string()) {
        extra.insert("completed_at".to_owned(), completed_at.clone());
    }
    let mut object = Map::new();
    object.insert("success".to_owned(), json!(true));
    object.insert("image".to_owned(), json!(image_ref));
    object.insert("model".to_owned(), json!(model.id));
    object.insert("prompt".to_owned(), json!(prompt));
    object.insert("aspect_ratio".to_owned(), json!(aspect));
    object.insert(
        "modality".to_owned(),
        json!(
            if model.edit && !inlined.is_empty() || !model.edit && !inlined.is_empty() {
                "image"
            } else {
                "text"
            }
        ),
    );
    object.insert("provider".to_owned(), json!("krea"));
    object.insert("job_id".to_owned(), json!(job_id));
    object.insert("upscaled".to_owned(), json!(upscaled));
    object.insert("managed".to_owned(), json!(managed));
    for (key, value) in extra {
        object.insert(key, value);
    }
    Ok(Value::Object(object))
}
