//! The model-facing `image_generate` tool: FAL.ai model catalog/payload filtering and the
//! OpenAI GPT Image backend, with shared media-source confinement and uniform result envelopes.
//!
//! Mirrors `tools/image_generation_tool.py`, `tools/image_generation_catalog.py`,
//! `plugins/image_gen/fal/__init__.py` and `plugins/image_gen/openai/__init__.py` at
//! `403e21026342e4fb5856fee10926213e10b9e678`, spoken to over injectable REST endpoints
//! (`image_gen.fal.base_url`/`FAL_BASE_URL`, `image_gen.openai.base_url`/`OPENAI_BASE_URL`).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_config::media::ImageGenConfig;
use serde_json::{Map, Value, json};

use crate::media::{
    self, MAX_INLINE_SOURCE_CHARS, MediaKind, pretty, resolve_media, timeout_secs, tool_error,
};

pub const TOOL: &str = "image_generate";
pub const DEFAULT_MODEL: &str = "fal-ai/flux-2/klein/9b";
pub const DEFAULT_ASPECT_RATIO: &str = "landscape";
pub const VALID_ASPECT_RATIOS: [&str; 3] = ["landscape", "square", "portrait"];
const DEFAULT_OPENAI_MODEL: &str = "gpt-image-2-medium";
const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_FAL_BASE_URL: &str = "https://queue.fal.run";
const UPSCALER_MODEL: &str = "fal-ai/clarity-upscaler";

pub struct ImageGenerate {
    profile: PathBuf,
}

impl ImageGenerate {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
        }
    }

    /// Whether a configured image backend is present (upstream `check_image_generation_requirements`
    /// reduced to the built-in FAL/OpenAI paths).
    pub fn available(profile: &Path) -> bool {
        let config = media::media_config(profile);
        if !config.image_gen.provider.is_empty()
            || !config.image_gen.model.is_empty()
            || !config.image_gen.openai.base_url.is_empty()
            || !config.image_gen.openai.api_key.is_empty()
            || !config.image_gen.openai.key_env.is_empty()
            || !config.image_gen.openai.model.is_empty()
            || !config.image_gen.fal.base_url.is_empty()
            || !config.image_gen.fal.model.is_empty()
        {
            return true;
        }
        [
            "FAL_KEY",
            "FAL_BASE_URL",
            "FAL_QUEUE_BASE_URL",
            "FAL_IMAGE_MODEL",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "OPENAI_IMAGE_MODEL",
        ]
        .iter()
        .any(|name| media::profile_env(profile, name).is_some())
    }

    /// Inner OpenAI function definition, reflecting the active backend/model capabilities.
    pub fn definition(&self) -> Value {
        let config = media::media_config(&self.profile);
        let provider = resolve_provider(&config.image_gen, &self.profile);
        let (can_edit, max_refs, supports_upscale, lead) = match provider.as_str() {
            "openai" => (
                true,
                16usize,
                false,
                "Generate or edit images using the configured OpenAI image model. Pass image_url to edit / transform an existing image. Use this rather than calling image APIs or scripts directly. Returns the result in the `image` field — a URL or an absolute file path; reference it in your response using the current platform's file-delivery convention.",
            ),
            "fal" => {
                let (id, meta) = resolve_fal_model(&self.profile);
                let can_edit = meta.edit_endpoint.is_some();
                let max_refs = if can_edit {
                    meta.max_reference_images
                } else {
                    0
                };
                let lead = if can_edit {
                    "Generate or edit images (with reference images) using the configured model. Pass image_url to edit / transform an existing image. Use this rather than calling image APIs or scripts directly. Returns the result in the `image` field — a URL or an absolute file path; reference it in your response using the current platform's file-delivery convention."
                } else {
                    "Generate images from text with the configured model (it cannot edit images). Use this rather than calling image APIs or scripts directly. Returns the result in the `image` field — a URL or an absolute file path; reference it in your response using the current platform's file-delivery convention."
                };
                let _ = id;
                (can_edit, max_refs, true, lead)
            }
            _ => (
                false,
                0,
                false,
                "Generate images from text with the configured model. Use this rather than calling image APIs or scripts directly.",
            ),
        };
        let mut properties = Map::new();
        properties.insert(
            "prompt".to_owned(),
            json!({"type": "string", "description": "The text prompt describing the desired image (text-to-image) or the edit to apply (image-to-image). Be detailed and descriptive."}),
        );
        properties.insert(
            "aspect_ratio".to_owned(),
            json!({
                "type": "string",
                "enum": VALID_ASPECT_RATIOS,
                "description": "The aspect ratio of the generated image. 'landscape' is 16:9 wide, 'portrait' is 16:9 tall, 'square' is 1:1.",
                "default": DEFAULT_ASPECT_RATIO
            }),
        );
        if can_edit {
            properties.insert(
                "image_url".to_owned(),
                json!({"type": "string", "description": "Source image to edit/transform (image-to-image). A public URL or an absolute local file path from the conversation. Omit for text-to-image."}),
            );
            if max_refs > 1 {
                properties.insert(
                    "reference_image_urls".to_owned(),
                    json!({
                        "type": "array",
                        "items": {"type": "string"},
                        "maxItems": max_refs,
                        "description": "Additional reference images (style, character, or composition) guiding an edit. URLs or absolute local paths."
                    }),
                );
            }
        }
        if supports_upscale {
            properties.insert(
                "upscale".to_owned(),
                json!({
                    "type": "boolean",
                    "description": "Post-generation high-resolution pass (~2x, extra cost/latency), off by default. A creative enhancer that can alter fine detail (rendered text, faces) — use only when resolution matters more than fidelity."
                }),
            );
        }
        json!({
            "name": TOOL,
            "description": lead,
            "parameters": {
                "type": "object",
                "properties": Value::Object(properties),
                "required": ["prompt"]
            }
        })
    }

    pub async fn invoke(&self, arguments: &Value) -> String {
        let config = media::media_config(&self.profile);
        let provider = resolve_provider(&config.image_gen, &self.profile);
        let prompt = arguments
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let aspect_ratio = normalize_aspect(
            arguments
                .get("aspect_ratio")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_ASPECT_RATIO),
        );
        if prompt.is_empty() {
            return tool_error("prompt is required for image generation", Some(false));
        }
        let result = match provider.as_str() {
            "fal" => {
                self.generate_fal(arguments, &config.image_gen, &prompt, &aspect_ratio)
                    .await
            }
            "openai" => {
                self.generate_openai(arguments, &config.image_gen, &prompt, &aspect_ratio)
                    .await
            }
            other => Err((
                format!(
                    "image_gen.provider='{other}' is set but no registered image backend has that name. Run `hermes plugins list` to see available image gen backends."
                ),
                "provider_not_registered",
                other.to_owned(),
            )),
        };
        match result {
            Ok(mut value) => {
                media::redact_value(&mut value);
                pretty(&value)
            }
            Err((error, error_type, model)) => {
                let mut envelope = json!({
                    "success": false,
                    "image": null,
                    "error": media::bounded_redacted(&error),
                    "error_type": error_type,
                    "model": model,
                    "prompt": prompt,
                    "aspect_ratio": aspect_ratio,
                    "provider": provider
                });
                media::redact_value(&mut envelope);
                pretty(&envelope)
            }
        }
    }

    async fn generate_fal(
        &self,
        arguments: &Value,
        config: &ImageGenConfig,
        prompt: &str,
        aspect_ratio: &str,
    ) -> Result<Value, (String, &'static str, String)> {
        let (model_id, meta) = resolve_fal_model(&self.profile);
        let sources = collect_sources(
            arguments.get("image_url").and_then(Value::as_str),
            arguments.get("reference_image_urls"),
        );
        let use_edit = !sources.is_empty();
        if use_edit && meta.edit_endpoint.is_none() {
            return Err((
                format!(
                    "Model '{}' ({model_id}) is not capable of image-to-image / editing. Provide a text-only prompt (omit image_url), or switch to an edit-capable model via `hermes tools` → Image Generation.",
                    meta.display
                ),
                "modality_unsupported",
                model_id,
            ));
        }
        let base_url = media::endpoint_override(
            &self.profile,
            &config.fal.base_url,
            &["FAL_BASE_URL", "FAL_QUEUE_BASE_URL"],
            DEFAULT_FAL_BASE_URL,
        );
        let api_key = media::profile_env(&self.profile, "FAL_KEY");
        if api_key.is_none() && !is_loopback_endpoint(&base_url) {
            return Err((
                "FAL_KEY is not set. Set FAL_KEY in your environment to use FAL.ai directly, or pick another image backend via `hermes tools` → Image Generation.".to_owned(),
                "auth_required",
                model_id,
            ));
        }
        let inlined = if use_edit {
            let max_refs = meta.max_reference_images.max(1);
            let clamped: Vec<String> = sources.into_iter().take(max_refs).collect();
            let inlined = self.inline_sources(&clamped).await?;
            let total: usize = inlined.iter().map(String::len).sum();
            if total > MAX_INLINE_SOURCE_CHARS {
                return Err((
                    format!(
                        "Inline source images exceed the FAL request budget ({total} > {MAX_INLINE_SOURCE_CHARS} chars). Use smaller source images."
                    ),
                    "source_too_large",
                    model_id,
                ));
            }
            Some(inlined)
        } else {
            None
        };
        let (endpoint, payload) = build_fal_request(
            &model_id,
            &meta,
            prompt,
            aspect_ratio,
            arguments.get("seed").and_then(Value::as_i64),
            inlined.as_deref(),
            arguments,
        );
        let timeout = Duration::from_secs(90);
        let result = fal_submit(
            &self.profile,
            &base_url,
            api_key.as_deref(),
            &endpoint,
            &payload,
            timeout,
        )
        .await
        .map_err(|error| (error, "api_error", model_id.clone()))?;
        let mut image = result.images.first().cloned().ok_or_else(|| {
            (
                "No images were generated".to_owned(),
                "empty_response",
                model_id.clone(),
            )
        })?;
        let mut upscaled = false;
        let upscale = arguments
            .get("upscale")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if upscale
            && let Some(up) = self
                .fal_upscale(&base_url, api_key.as_deref(), &image.url, prompt)
                .await
        {
            image = up;
            upscaled = true;
        }
        Ok(json!({
            "success": true,
            "image": image.url,
            "model": model_id,
            "prompt": prompt,
            "aspect_ratio": aspect_ratio,
            "modality": if use_edit { "image" } else { "text" },
            "provider": "fal",
            "upscaled": upscaled,
            "width": image.width,
            "height": image.height
        }))
    }

    async fn fal_upscale(
        &self,
        base_url: &str,
        api_key: Option<&str>,
        image_url: &str,
        prompt: &str,
    ) -> Option<FalImage> {
        let payload = json!({
            "image_url": image_url,
            "prompt": format!("masterpiece, best quality, highres, {prompt}"),
            "upscale_factor": 2,
            "negative_prompt": "(worst quality, low quality, normal quality:2)",
            "creativity": 0.35,
            "resemblance": 0.6,
            "guidance_scale": 4,
            "num_inference_steps": 18,
            "enable_safety_checker": false
        });
        let result = fal_submit(
            &self.profile,
            base_url,
            api_key,
            UPSCALER_MODEL,
            &payload,
            Duration::from_secs(90),
        )
        .await
        .ok()?;
        result.images.into_iter().next().map(|mut image| {
            image.upscaled = true;
            image
        })
    }

    async fn inline_sources(
        &self,
        sources: &[String],
    ) -> Result<Vec<String>, (String, &'static str, String)> {
        let mut out = Vec::with_capacity(sources.len());
        for source in sources {
            let trimmed = source.trim();
            if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                out.push(trimmed.to_owned());
                continue;
            }
            let resolved =
                resolve_media(&self.profile, trimmed, MediaKind::Image, timeout_secs(30))
                    .await
                    .map_err(|error| {
                        (
                            format!("Could not read source image: {error}"),
                            "io_error",
                            DEFAULT_MODEL.to_owned(),
                        )
                    })?;
            out.push(media::data_url(&resolved.bytes, &resolved.mime));
        }
        Ok(out)
    }

    async fn generate_openai(
        &self,
        arguments: &Value,
        config: &ImageGenConfig,
        prompt: &str,
        aspect_ratio: &str,
    ) -> Result<Value, (String, &'static str, String)> {
        let (tier_id, meta) = resolve_openai_model(&self.profile, config);
        let base_url = media::endpoint_override(
            &self.profile,
            &config.openai.base_url,
            &["OPENAI_BASE_URL"],
            DEFAULT_OPENAI_BASE_URL,
        );
        let api_key = media::resolve_secret(
            &self.profile,
            &config.openai.api_key,
            &config.openai.key_env,
            &["OPENAI_API_KEY"],
        )
        .or_else(|| is_loopback_endpoint(&base_url).then(|| "not-needed".to_owned()));
        let Some(api_key) = api_key else {
            return Err((
                "OPENAI_API_KEY not set (or the variable named by image_gen.openai.key_env is empty). Run `hermes tools` → Image Generation → OpenAI to configure, or set OPENAI_API_KEY.".to_owned(),
                "auth_required",
                tier_id,
            ));
        };
        let sources = collect_sources(
            arguments.get("image_url").and_then(Value::as_str),
            arguments.get("reference_image_urls"),
        );
        let sources: Vec<String> = sources.into_iter().take(16).collect();
        let is_edit = !sources.is_empty();
        let size = openai_size(aspect_ratio);
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|error| (error.to_string(), "api_error", tier_id.clone()))?;
        let response = if is_edit {
            let mut form = reqwest::multipart::Form::new()
                .text("model", meta.api_model.clone())
                .text("prompt", prompt.to_owned())
                .text("size", size.to_owned())
                .text("n", "1");
            if let Some(quality) = &meta.quality {
                form = form.text("quality", quality.clone());
            }
            for (index, source) in sources.iter().enumerate() {
                let resolved =
                    resolve_media(&self.profile, source, MediaKind::Image, timeout_secs(60))
                        .await
                        .map_err(|error| {
                            (
                                format!("Could not load source image for editing: {error}"),
                                "io_error",
                                tier_id.clone(),
                            )
                        })?;
                let extension = resolved
                    .mime
                    .split('/')
                    .nth(1)
                    .unwrap_or("png")
                    .replace("jpeg", "jpg");
                let part = reqwest::multipart::Part::bytes(resolved.bytes)
                    .file_name(format!("image_{index}.{extension}"))
                    .mime_str(&resolved.mime)
                    .map_err(|error| (error.to_string(), "io_error", tier_id.clone()))?;
                form = form.part("image", part);
            }
            client
                .post(format!("{base_url}/images/edits"))
                .bearer_auth(&api_key)
                .header("OpenAI-Project", "")
                .multipart(form)
                .send()
                .await
        } else {
            let mut body = json!({
                "model": meta.api_model,
                "prompt": prompt,
                "size": size,
                "n": 1
            });
            if let Some(quality) = &meta.quality {
                body["quality"] = json!(quality);
            }
            client
                .post(format!("{base_url}/images/generations"))
                .bearer_auth(&api_key)
                .header("OpenAI-Project", "")
                .json(&body)
                .send()
                .await
        }
        .map_err(|error| {
            let message = if error.is_timeout() {
                "request timed out".to_owned()
            } else {
                error.without_url().to_string()
            };
            (
                format!(
                    "OpenAI image {} failed: {message}",
                    if is_edit { "editing" } else { "generation" }
                ),
                "api_error",
                tier_id.clone(),
            )
        })?;
        let status = response.status();
        let bytes = media::read_body_bounded(response, 32 * 1024 * 1024)
            .await
            .map_err(|error| (error, "api_error", tier_id.clone()))?;
        if !status.is_success() {
            let detail = media::error_detail(&bytes);
            return Err((
                format!(
                    "OpenAI image {} failed: HTTP {}: {detail}",
                    if is_edit { "editing" } else { "generation" },
                    status.as_u16()
                ),
                "api_error",
                tier_id,
            ));
        }
        let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| {
            (
                "OpenAI image response was not valid JSON".to_owned(),
                "api_error",
                tier_id.clone(),
            )
        })?;
        let first = parsed
            .get("data")
            .and_then(Value::as_array)
            .and_then(|items| items.first())
            .ok_or_else(|| {
                (
                    "OpenAI returned no image data".to_owned(),
                    "empty_response",
                    tier_id.clone(),
                )
            })?;
        if let Some(b64) = first
            .get("b64_json")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            let decoded = BASE64.decode(b64).map_err(|error| {
                (
                    format!("Could not decode OpenAI image data: {error}"),
                    "api_error",
                    tier_id.clone(),
                )
            })?;
            let mime = media::sniff_image_mime(&decoded).unwrap_or("image/png");
            let extension = match mime {
                "image/jpeg" => "jpg",
                "image/webp" => "webp",
                "image/gif" => "gif",
                _ => "png",
            };
            let directory = self.profile.join("cache/generated/images");
            std::fs::create_dir_all(&directory).map_err(|error| {
                (
                    format!("Could not save image to cache: {error}"),
                    "io_error",
                    tier_id.clone(),
                )
            })?;
            let safe_model: String = tier_id
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect();
            let path = directory.join(format!(
                "openai_{safe_model}_{}.{extension}",
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::write(&path, decoded).map_err(|error| {
                (
                    format!("Could not save image to cache: {error}"),
                    "io_error",
                    tier_id.clone(),
                )
            })?;
            let image = std::fs::canonicalize(&path).unwrap_or(path);
            let mut payload = json!({
                "success": true,
                "image": image.display().to_string(),
                "model": tier_id,
                "prompt": prompt,
                "aspect_ratio": aspect_ratio,
                "modality": if is_edit { "image" } else { "text" },
                "provider": "openai",
                "size": size,
                "quality": meta.quality
            });
            if let Some(revised) = first.get("revised_prompt").and_then(Value::as_str) {
                payload["revised_prompt"] = json!(revised);
            }
            return Ok(payload);
        }
        if let Some(url) = first
            .get("url")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
        {
            return Ok(json!({
                "success": true,
                "image": url,
                "model": tier_id,
                "prompt": prompt,
                "aspect_ratio": aspect_ratio,
                "modality": if is_edit { "image" } else { "text" },
                "provider": "openai",
                "size": size,
                "quality": meta.quality
            }));
        }
        Err((
            "OpenAI response contained neither b64_json nor URL".to_owned(),
            "empty_response",
            tier_id,
        ))
    }
}

fn normalize_aspect(value: &str) -> String {
    let normalized = value.trim().to_ascii_lowercase();
    if VALID_ASPECT_RATIOS.contains(&normalized.as_str()) {
        normalized
    } else {
        DEFAULT_ASPECT_RATIO.to_owned()
    }
}

fn openai_size(aspect: &str) -> &'static str {
    match aspect {
        "landscape" => "1536x1024",
        "portrait" => "1024x1536",
        _ => "1024x1024",
    }
}

fn collect_sources(image_url: Option<&str>, references: Option<&Value>) -> Vec<String> {
    let mut sources = Vec::new();
    if let Some(url) = image_url
        && !url.trim().is_empty()
    {
        sources.push(url.trim().to_owned());
    }
    if let Some(references) = references {
        let items: Vec<&str> = match references {
            Value::String(text) => vec![text.as_str()],
            Value::Array(items) => items.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        for item in items {
            let trimmed = item.trim();
            if !trimmed.is_empty() {
                sources.push(trimmed.to_owned());
            }
        }
    }
    sources
}

/// Select the image backend: explicit `image_gen.provider` wins; unset autodetects FAL when a
/// FAL key/endpoint is configured, otherwise OpenAI when an OpenAI key/endpoint is configured,
/// else the in-tree FAL default (which returns the missing-key setup error at call time).
pub fn resolve_provider(config: &ImageGenConfig, profile: &Path) -> String {
    let explicit = config.provider.trim().to_ascii_lowercase();
    if !explicit.is_empty() {
        return explicit;
    }
    let fal = media::profile_env(profile, "FAL_KEY").is_some()
        || media::profile_env(profile, "FAL_BASE_URL").is_some()
        || media::profile_env(profile, "FAL_QUEUE_BASE_URL").is_some()
        || !config.fal.base_url.is_empty();
    if fal {
        return "fal".to_owned();
    }
    let openai = media::profile_env(profile, "OPENAI_API_KEY").is_some()
        || media::profile_env(profile, "OPENAI_BASE_URL").is_some()
        || !config.openai.base_url.is_empty()
        || !config.openai.api_key.is_empty()
        || !config.openai.key_env.is_empty();
    if openai {
        return "openai".to_owned();
    }
    "fal".to_owned()
}

fn resolve_fal_model(profile: &Path) -> (String, FalMeta) {
    let config = media::media_config(profile).image_gen;
    let candidates = [
        config.model.trim().to_owned(),
        config.fal.model.trim().to_owned(),
        media::profile_env(profile, "FAL_IMAGE_MODEL").unwrap_or_default(),
    ];
    for candidate in candidates {
        if !candidate.is_empty()
            && let Some(meta) = fal_meta(&candidate)
        {
            return (candidate, meta);
        }
    }
    (
        DEFAULT_MODEL.to_owned(),
        fal_meta(DEFAULT_MODEL).expect("default FAL model"),
    )
}

struct OpenAiMeta {
    api_model: String,
    quality: Option<String>,
}

fn resolve_openai_model(profile: &Path, config: &ImageGenConfig) -> (String, OpenAiMeta) {
    const TIERS: [(&str, &str, Option<&str>); 3] = [
        ("gpt-image-2-low", "gpt-image-2", Some("low")),
        ("gpt-image-2-medium", "gpt-image-2", Some("medium")),
        ("gpt-image-2-high", "gpt-image-2", Some("high")),
    ];
    let env_model = media::profile_env(profile, "OPENAI_IMAGE_MODEL");
    let scoped =
        (!config.openai.model.trim().is_empty()).then(|| config.openai.model.trim().to_owned());
    let top = (!config.model.trim().is_empty()).then(|| config.model.trim().to_owned());
    let known = |candidate: &str| -> Option<(String, OpenAiMeta)> {
        TIERS
            .iter()
            .find(|(id, _, _)| *id == candidate)
            .map(|(id, api, quality)| {
                (
                    (*id).to_owned(),
                    OpenAiMeta {
                        api_model: (*api).to_owned(),
                        quality: quality.map(str::to_owned),
                    },
                )
            })
    };
    // Explicit env / provider-scoped ids pass through verbatim when unknown; the shared
    // top-level image_gen.model only selects a known tier.
    if let Some(candidate) = [env_model, scoped].into_iter().flatten().next() {
        if let Some(found) = known(&candidate) {
            return found;
        }
        return (
            candidate.clone(),
            OpenAiMeta {
                api_model: candidate,
                quality: None,
            },
        );
    }
    if let Some(candidate) = top
        && let Some(found) = known(&candidate)
    {
        return found;
    }
    (
        DEFAULT_OPENAI_MODEL.to_owned(),
        OpenAiMeta {
            api_model: "gpt-image-2".to_owned(),
            quality: Some("medium".to_owned()),
        },
    )
}

#[derive(Clone)]
struct FalImage {
    url: String,
    width: u64,
    height: u64,
    upscaled: bool,
}

struct FalResult {
    images: Vec<FalImage>,
}

#[derive(Clone)]
pub struct FalMeta {
    pub display: &'static str,
    size_key: &'static str,
    sizes: [&'static str; 3],
    defaults: Value,
    supports: &'static [&'static str],
    pub edit_endpoint: Option<&'static str>,
    edit_supports: &'static [&'static str],
    pub max_reference_images: usize,
    edit_image_param: &'static str,
}

fn fal_meta(id: &str) -> Option<FalMeta> {
    const PRESET_SIZES: [&str; 3] = ["landscape_16_9", "square_hd", "portrait_16_9"];
    const ASPECT_SIZES: [&str; 3] = ["16:9", "1:1", "9:16"];
    const GPT_SIZES: [&str; 3] = ["1536x1024", "1024x1024", "1024x1536"];
    const PRESET_4_3: [&str; 3] = ["landscape_4_3", "square_hd", "portrait_4_3"];
    let meta = match id {
        "fal-ai/flux-2/klein/9b" => FalMeta {
            display: "FLUX 2 Klein 9B",
            size_key: "image_size",
            sizes: PRESET_SIZES,
            defaults: json!({"num_inference_steps": 4, "output_format": "png", "enable_safety_checker": false}),
            supports: &[
                "prompt",
                "image_size",
                "num_inference_steps",
                "seed",
                "output_format",
                "enable_safety_checker",
            ],
            edit_endpoint: Some("fal-ai/flux-2/klein/9b/edit"),
            edit_supports: &[
                "prompt",
                "image_urls",
                "num_inference_steps",
                "seed",
                "output_format",
                "enable_safety_checker",
            ],
            max_reference_images: 9,
            edit_image_param: "image_urls",
        },
        "fal-ai/flux-2-pro" => FalMeta {
            display: "FLUX 2 Pro",
            size_key: "image_size",
            sizes: PRESET_SIZES,
            defaults: json!({"num_inference_steps": 50, "guidance_scale": 4.5, "num_images": 1, "output_format": "png", "enable_safety_checker": false, "safety_tolerance": "5", "sync_mode": true}),
            supports: &[
                "prompt",
                "image_size",
                "num_inference_steps",
                "guidance_scale",
                "num_images",
                "output_format",
                "enable_safety_checker",
                "safety_tolerance",
                "sync_mode",
                "seed",
            ],
            edit_endpoint: Some("fal-ai/flux-2-pro/edit"),
            edit_supports: &[
                "prompt",
                "image_urls",
                "num_inference_steps",
                "guidance_scale",
                "num_images",
                "output_format",
                "enable_safety_checker",
                "safety_tolerance",
                "sync_mode",
                "seed",
            ],
            max_reference_images: 9,
            edit_image_param: "image_urls",
        },
        "fal-ai/z-image/turbo" => FalMeta {
            display: "Z-Image Turbo",
            size_key: "image_size",
            sizes: PRESET_SIZES,
            defaults: json!({"num_inference_steps": 8, "num_images": 1, "output_format": "png", "enable_safety_checker": false, "enable_prompt_expansion": false}),
            supports: &[
                "prompt",
                "image_size",
                "num_inference_steps",
                "num_images",
                "seed",
                "output_format",
                "enable_safety_checker",
                "enable_prompt_expansion",
            ],
            edit_endpoint: None,
            edit_supports: &[],
            max_reference_images: 0,
            edit_image_param: "image_urls",
        },
        "fal-ai/nano-banana-pro" => FalMeta {
            display: "Nano Banana Pro (Gemini 3 Pro Image)",
            size_key: "aspect_ratio",
            sizes: ASPECT_SIZES,
            defaults: json!({"num_images": 1, "output_format": "png", "safety_tolerance": "5", "resolution": "1K"}),
            supports: &[
                "prompt",
                "aspect_ratio",
                "num_images",
                "output_format",
                "safety_tolerance",
                "seed",
                "sync_mode",
                "resolution",
                "enable_web_search",
                "limit_generations",
            ],
            edit_endpoint: Some("fal-ai/nano-banana-pro/edit"),
            edit_supports: &[
                "prompt",
                "image_urls",
                "aspect_ratio",
                "num_images",
                "output_format",
                "safety_tolerance",
                "seed",
                "sync_mode",
                "resolution",
                "enable_web_search",
                "limit_generations",
            ],
            max_reference_images: 2,
            edit_image_param: "image_urls",
        },
        "fal-ai/nano-banana-2" => FalMeta {
            display: "Nano Banana 2 (Gemini 3.1 Flash Image)",
            size_key: "aspect_ratio",
            sizes: ASPECT_SIZES,
            defaults: json!({"num_images": 1, "output_format": "png", "safety_tolerance": "4", "resolution": "1K", "limit_generations": true}),
            supports: &[
                "prompt",
                "aspect_ratio",
                "num_images",
                "output_format",
                "safety_tolerance",
                "seed",
                "sync_mode",
                "system_prompt",
                "resolution",
                "enable_web_search",
                "limit_generations",
                "thinking_level",
            ],
            edit_endpoint: Some("fal-ai/nano-banana-2/edit"),
            edit_supports: &[
                "prompt",
                "image_urls",
                "aspect_ratio",
                "num_images",
                "output_format",
                "safety_tolerance",
                "seed",
                "sync_mode",
                "system_prompt",
                "resolution",
                "enable_web_search",
                "limit_generations",
                "thinking_level",
            ],
            max_reference_images: 14,
            edit_image_param: "image_urls",
        },
        "fal-ai/gpt-image-1.5" => FalMeta {
            display: "GPT Image 1.5",
            size_key: "image_size",
            sizes: GPT_SIZES,
            defaults: json!({"quality": "medium", "num_images": 1, "output_format": "png"}),
            supports: &[
                "prompt",
                "image_size",
                "quality",
                "num_images",
                "output_format",
                "background",
                "sync_mode",
            ],
            edit_endpoint: Some("fal-ai/gpt-image-1.5/edit"),
            edit_supports: &[
                "prompt",
                "image_urls",
                "image_size",
                "quality",
                "num_images",
                "output_format",
                "sync_mode",
            ],
            max_reference_images: 16,
            edit_image_param: "image_urls",
        },
        "fal-ai/gpt-image-2" => FalMeta {
            display: "GPT Image 2",
            size_key: "image_size",
            sizes: PRESET_4_3,
            defaults: json!({"quality": "medium", "num_images": 1, "output_format": "png"}),
            supports: &[
                "prompt",
                "image_size",
                "quality",
                "num_images",
                "output_format",
                "sync_mode",
            ],
            edit_endpoint: Some("openai/gpt-image-2/edit"),
            edit_supports: &[
                "prompt",
                "image_urls",
                "quality",
                "num_images",
                "output_format",
                "sync_mode",
                "mask_image_url",
            ],
            max_reference_images: 16,
            edit_image_param: "image_urls",
        },
        "openai/gpt-image-2.5/flare/text-to-image" => FalMeta {
            display: "GPT Image 2.5 Flare",
            size_key: "image_size",
            sizes: PRESET_4_3,
            defaults: json!({"quality": "medium", "num_images": 1, "output_format": "png"}),
            supports: &[
                "prompt",
                "image_size",
                "quality",
                "num_images",
                "output_format",
                "background",
                "output_compression",
                "sync_mode",
            ],
            edit_endpoint: Some("openai/gpt-image-2.5/flare/edit"),
            edit_supports: &[
                "prompt",
                "image_urls",
                "image_size",
                "quality",
                "num_images",
                "output_format",
                "background",
                "output_compression",
                "sync_mode",
                "mask_url",
                "input_fidelity",
            ],
            max_reference_images: 16,
            edit_image_param: "image_urls",
        },
        "openai/gpt-image-2.5/sunburst/text-to-image" => FalMeta {
            display: "GPT Image 2.5 Sunburst",
            size_key: "image_size",
            sizes: PRESET_4_3,
            defaults: json!({"quality": "medium", "num_images": 1, "output_format": "png"}),
            supports: &[
                "prompt",
                "image_size",
                "quality",
                "num_images",
                "output_format",
                "background",
                "output_compression",
                "sync_mode",
            ],
            edit_endpoint: Some("openai/gpt-image-2.5/sunburst/edit"),
            edit_supports: &[
                "prompt",
                "image_urls",
                "image_size",
                "quality",
                "num_images",
                "output_format",
                "background",
                "output_compression",
                "sync_mode",
                "mask_url",
                "input_fidelity",
            ],
            max_reference_images: 16,
            edit_image_param: "image_urls",
        },
        "openai/gpt-image-2.6/flare/text-to-image" => FalMeta {
            display: "GPT Image 2.6 Flare",
            size_key: "image_size",
            sizes: PRESET_4_3,
            defaults: json!({"quality": "medium", "num_images": 1, "output_format": "png"}),
            supports: &[
                "prompt",
                "image_size",
                "quality",
                "num_images",
                "output_format",
                "background",
                "output_compression",
                "sync_mode",
            ],
            edit_endpoint: Some("openai/gpt-image-2.6/flare/edit"),
            edit_supports: &[
                "prompt",
                "image_urls",
                "image_size",
                "quality",
                "num_images",
                "output_format",
                "background",
                "output_compression",
                "sync_mode",
                "mask_url",
            ],
            max_reference_images: 16,
            edit_image_param: "image_urls",
        },
        "openai/gpt-image-2.6/sunburst/text-to-image" => FalMeta {
            display: "GPT Image 2.6 Sunburst",
            size_key: "image_size",
            sizes: PRESET_4_3,
            defaults: json!({"quality": "medium", "num_images": 1, "output_format": "png"}),
            supports: &[
                "prompt",
                "image_size",
                "quality",
                "num_images",
                "output_format",
                "background",
                "output_compression",
                "sync_mode",
            ],
            edit_endpoint: Some("openai/gpt-image-2.6/sunburst/edit"),
            edit_supports: &[
                "prompt",
                "image_urls",
                "image_size",
                "quality",
                "num_images",
                "output_format",
                "background",
                "output_compression",
                "sync_mode",
                "mask_url",
            ],
            max_reference_images: 16,
            edit_image_param: "image_urls",
        },
        _ => return None,
    };
    Some(meta)
}

fn build_fal_request(
    model_id: &str,
    meta: &FalMeta,
    prompt: &str,
    aspect_ratio: &str,
    seed: Option<i64>,
    sources: Option<&[String]>,
    arguments: &Value,
) -> (String, Value) {
    let edit = sources.is_some();
    let supports: &[&str] = if edit {
        meta.edit_supports
    } else {
        meta.supports
    };
    let mut payload = Map::new();
    if let Some(defaults) = meta.defaults.as_object() {
        for (key, value) in defaults {
            payload.insert(key.clone(), value.clone());
        }
    }
    payload.insert("prompt".to_owned(), json!(prompt));
    let mut required = vec!["prompt".to_owned()];
    if let Some(sources) = sources {
        let image_param = meta.edit_image_param;
        if image_param == "image_urls" {
            payload.insert(image_param.to_owned(), json!(sources));
        } else {
            payload.insert(
                image_param.to_owned(),
                json!(sources.first().cloned().unwrap_or_default()),
            );
        }
        required.push(image_param.to_owned());
    }
    let size = match aspect_ratio {
        "square" => meta.sizes[1],
        "portrait" => meta.sizes[2],
        _ => meta.sizes[0],
    };
    if !edit || supports.contains(&meta.size_key) {
        payload.insert(meta.size_key.to_owned(), json!(size));
    }
    if let Some(seed) = seed {
        payload.insert("seed".to_owned(), json!(seed));
    }
    for key in [
        "num_inference_steps",
        "guidance_scale",
        "num_images",
        "output_format",
        "resolution",
        "quality",
        "background",
        "thinking_level",
        "creativity",
        "thinking",
        "intensity",
        "complexity",
        "movement",
    ] {
        if let Some(value) = arguments.get(key)
            && !value.is_null()
        {
            payload.insert(key.to_owned(), value.clone());
        }
    }
    let filtered = payload
        .into_iter()
        .filter(|(key, _)| supports.contains(&key.as_str()) || required.contains(key))
        .collect();
    let endpoint = if edit {
        meta.edit_endpoint.unwrap_or(model_id).to_owned()
    } else {
        model_id.to_owned()
    };
    let _ = meta.display;
    (endpoint, Value::Object(filtered))
}

fn is_loopback_endpoint(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|parsed| {
        parsed.host_str().is_some_and(|host| {
            matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") || host.starts_with("127.")
        })
    })
}

async fn fal_request_json(
    profile: &Path,
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    api_key: Option<&str>,
    body: Option<&Value>,
) -> Result<(reqwest::StatusCode, Vec<u8>), String> {
    let mut request = client.request(method, url);
    if let Some(key) = api_key
        && !key.is_empty()
    {
        request = request.header("Authorization", format!("Key {key}"));
    }
    request = request.header("x-idempotency-key", uuid::Uuid::new_v4().to_string());
    if let Some(body) = body {
        request = request.json(body);
    }
    let response = request.send().await.map_err(|error| {
        if error.is_timeout() {
            "request timed out".to_owned()
        } else {
            format!("{}", error.without_url())
        }
    })?;
    let status = response.status();
    let bytes = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await?;
    let _ = profile;
    Ok((status, bytes))
}

async fn fal_submit(
    profile: &Path,
    base_url: &str,
    api_key: Option<&str>,
    endpoint: &str,
    payload: &Value,
    timeout: Duration,
) -> Result<FalResult, String> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|error| error.to_string())?;
    let endpoint = endpoint.trim_start_matches('/');
    let url = format!("{}/{}", base_url.trim_end_matches('/'), endpoint);
    let (status, bytes) = fal_request_json(
        profile,
        &client,
        reqwest::Method::POST,
        &url,
        api_key,
        Some(payload),
    )
    .await?;
    if !status.is_success() {
        return Err(format!(
            "FAL request failed (HTTP {}): {}",
            status.as_u16(),
            media::error_detail(&bytes)
        ));
    }
    let body: Value =
        serde_json::from_slice(&bytes).map_err(|_| "FAL response was not valid JSON".to_owned())?;
    if let Some(images) = parse_fal_images(&body) {
        return Ok(FalResult { images });
    }
    let Some(request_id) = body.get("request_id").and_then(Value::as_str) else {
        return Err("Invalid response from FAL.ai API — no images returned".to_owned());
    };
    let status_url = body
        .get("status_url")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{url}/requests/{request_id}/status"));
    let response_url = body
        .get("response_url")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{url}/requests/{request_id}"));
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            return Err("FAL task timed out waiting for result".to_owned());
        }
        let (status, bytes) = fal_request_json(
            profile,
            &client,
            reqwest::Method::GET,
            &status_url,
            api_key,
            None,
        )
        .await?;
        if !status.is_success() {
            return Err(format!(
                "FAL status request failed (HTTP {}): {}",
                status.as_u16(),
                media::error_detail(&bytes)
            ));
        }
        let status_body: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        let state = status_body
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        if matches!(state.as_str(), "FAILED" | "ERROR" | "CANCELLED" | "EXPIRED") {
            return Err(format!("FAL task failed: {}", media::error_detail(&bytes)));
        }
        if let Some(images) = parse_fal_images(&status_body) {
            return Ok(FalResult { images });
        }
        if matches!(state.as_str(), "COMPLETED" | "SUCCESS" | "OK" | "") {
            let (status, bytes) = fal_request_json(
                profile,
                &client,
                reqwest::Method::GET,
                &response_url,
                api_key,
                None,
            )
            .await?;
            if !status.is_success() {
                return Err(format!(
                    "FAL result request failed (HTTP {}): {}",
                    status.as_u16(),
                    media::error_detail(&bytes)
                ));
            }
            let result: Value = serde_json::from_slice(&bytes)
                .map_err(|_| "FAL response was not valid JSON".to_owned())?;
            if let Some(images) = parse_fal_images(&result) {
                return Ok(FalResult { images });
            }
            return Err("Invalid response from FAL.ai API — no images returned".to_owned());
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

fn parse_fal_images(body: &Value) -> Option<Vec<FalImage>> {
    let items = if let Some(images) = body.get("images").and_then(Value::as_array) {
        images.clone()
    } else if let Some(image) = body.get("image") {
        vec![image.clone()]
    } else if let Some(image) = body
        .get("response")
        .and_then(|response| response.get("image"))
    {
        vec![image.clone()]
    } else {
        body.get("response")
            .and_then(|response| response.get("images"))
            .and_then(Value::as_array)?
            .clone()
    };
    let mut images = Vec::new();
    for item in items {
        let (url, width, height) = match &item {
            Value::String(url) => (Some(url.clone()), 0, 0),
            Value::Object(map) => (
                map.get("url").and_then(Value::as_str).map(str::to_owned),
                map.get("width").and_then(Value::as_u64).unwrap_or(0),
                map.get("height").and_then(Value::as_u64).unwrap_or(0),
            ),
            _ => (None, 0, 0),
        };
        if let Some(url) = url.filter(|url| !url.is_empty()) {
            images.push(FalImage {
                url,
                width,
                height,
                upscaled: false,
            });
        }
    }
    (!images.is_empty()).then_some(images)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_families_filter_to_supports() {
        let (id, meta) = (DEFAULT_MODEL.to_owned(), fal_meta(DEFAULT_MODEL).unwrap());
        let (_, payload) = build_fal_request(
            &id,
            &meta,
            "hello",
            "landscape",
            None,
            None,
            &json!({"guidance_scale": 9}),
        );
        assert_eq!(payload["image_size"], "landscape_16_9");
        assert!(payload.get("aspect_ratio").is_none());
        assert!(payload.get("guidance_scale").is_none());
        assert_eq!(payload["num_inference_steps"], 4);

        let nano = fal_meta("fal-ai/nano-banana-pro").unwrap();
        let (_, payload) = build_fal_request(
            "fal-ai/nano-banana-pro",
            &nano,
            "hello",
            "portrait",
            Some(7),
            None,
            &json!({}),
        );
        assert_eq!(payload["aspect_ratio"], "9:16");
        assert_eq!(payload["seed"], 7);
        assert!(payload.get("image_size").is_none());

        let gpt = fal_meta("fal-ai/gpt-image-1.5").unwrap();
        let (_, payload) = build_fal_request(
            "fal-ai/gpt-image-1.5",
            &gpt,
            "hi",
            "square",
            None,
            None,
            &json!({}),
        );
        assert_eq!(payload["image_size"], "1024x1024");

        let gpt2 = fal_meta("fal-ai/gpt-image-2").unwrap();
        let (_, payload) = build_fal_request(
            "fal-ai/gpt-image-2",
            &gpt2,
            "hi",
            "landscape",
            None,
            None,
            &json!({"guidance_scale": 3.0, "num_inference_steps": 4}),
        );
        assert_eq!(payload["image_size"], "landscape_4_3");
        assert!(payload.get("guidance_scale").is_none());
    }

    #[test]
    fn edit_payload_uses_edit_endpoint_and_whitelist() {
        let meta = fal_meta("fal-ai/gpt-image-2").unwrap();
        let sources = vec!["data:image/png;base64,AAA".to_owned()];
        let (endpoint, payload) = build_fal_request(
            "fal-ai/gpt-image-2",
            &meta,
            "edit",
            "portrait",
            Some(1),
            Some(&sources),
            &json!({"guidance_scale": 9}),
        );
        assert_eq!(endpoint, "openai/gpt-image-2/edit");
        assert_eq!(payload["image_urls"], json!(sources));
        assert!(payload.get("image_size").is_none());
        assert!(payload.get("guidance_scale").is_none());
        assert_eq!(payload["quality"], "medium");
    }

    #[test]
    fn aspect_normalization_and_capabilities_follow_catalog() {
        assert_eq!(normalize_aspect("PORTRAIT"), "portrait");
        assert_eq!(normalize_aspect("cinemascope"), "landscape");
        assert!(
            fal_meta("fal-ai/z-image/turbo")
                .unwrap()
                .edit_endpoint
                .is_none()
        );
        assert_eq!(
            fal_meta("fal-ai/nano-banana-2")
                .unwrap()
                .max_reference_images,
            14
        );
        assert!(fal_meta("fal-ai/nope").is_none());
    }

    #[test]
    fn openai_model_tiers_and_passthrough() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        let config = ImageGenConfig {
            provider: "openai".to_owned(),
            openai: hermes_config::media::ImageOpenAiConfig {
                model: "gpt-image-2-high".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        };
        let (tier, meta) = resolve_openai_model(profile, &config);
        assert_eq!(tier, "gpt-image-2-high");
        assert_eq!(meta.api_model, "gpt-image-2");
        assert_eq!(meta.quality.as_deref(), Some("high"));
        let config = ImageGenConfig {
            openai: hermes_config::media::ImageOpenAiConfig {
                model: "my-custom-image-model".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        };
        let (tier, meta) = resolve_openai_model(profile, &config);
        assert_eq!(tier, "my-custom-image-model");
        assert_eq!(meta.api_model, "my-custom-image-model");
        assert!(meta.quality.is_none());
    }
}
