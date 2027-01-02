//! The model-facing `video_generate` tool: FAL.ai family routing (text-to-video and
//! image-to-video), xAI Grok Imagine async jobs and the OpenRouter `/videos` async API.
//!
//! Mirrors `tools/video_generation_tool.py`, `plugins/video_gen/fal/__init__.py`,
//! `plugins/video_gen/xai/__init__.py` and `plugins/video_gen/openrouter/__init__.py` at
//! `403e21026342e4fb5856fee10926213e10b9e678`, with injectable REST endpoints
//! (`video_gen.<provider>.base_url` / provider env vars) for loopback tests.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hermes_config::media::VideoGenConfig;
use serde_json::{Map, Value, json};

use crate::media::{self, MediaKind, pretty, resolve_media, timeout_secs};
use crate::media_providers::{
    self, EnvManagedGateway, ManagedGateway, MediaProviderRegistry, ProviderFailure,
    VideoGenProvider, VideoGenRequest,
};
use crate::video_output::{RetryingVideoOutputDownloader, VideoOutputDownloader};

pub const TOOL: &str = "video_generate";
pub const DEFAULT_ASPECT_RATIO: &str = "16:9";
pub const DEFAULT_RESOLUTION: &str = "720p";
pub const COMMON_ASPECT_RATIOS: [&str; 8] =
    ["16:9", "9:16", "1:1", "4:3", "3:4", "3:2", "2:3", "21:9"];
pub const COMMON_RESOLUTIONS: [&str; 5] = ["480p", "540p", "720p", "768p", "1080p"];
const DEFAULT_FAL_BASE_URL: &str = "https://queue.fal.run";
const DEFAULT_XAI_BASE_URL: &str = "https://api.x.ai/v1";
const DEFAULT_OPENROUTER_BASE_URL: &str = "https://openrouter.ai/api/v1";
const DEFAULT_DEEPINFRA_BASE_URL: &str = crate::deepinfra_catalog::DEFAULT_BASE_URL;
const MAX_INLINE_IMAGE_CHARS: usize = 3_500_000;
const OPENROUTER_REFERER: &str = "https://github.com/NousResearch/hermes-agent";
const OPENROUTER_TITLE: &str = "Hermes Agent";
const OPENROUTER_CATALOG_TTL_SECS: f64 = 300.0;
const OPENROUTER_MAX_REFERENCE_IMAGES: usize = 3;
const OPENROUTER_MAX_VIDEO_BYTES: usize = 200 * 1024 * 1024;
const OPENROUTER_ALL_ASPECT_RATIOS: [&str; 9] = [
    "16:9", "9:16", "1:1", "4:3", "3:4", "3:2", "2:3", "21:9", "9:21",
];
const OPENROUTER_RESOLUTION_HEIGHTS: [(&str, i64); 8] = [
    ("480p", 480),
    ("540p", 540),
    ("720p", 720),
    ("768p", 768),
    ("1080p", 1080),
    ("1K", 1024),
    ("2K", 1440),
    ("4K", 2160),
];
const OPENROUTER_DEFAULT_MODEL: &str = "minimax/hailuo-3-max";

const GENERIC_DESCRIPTION: &str = "Generate video from text, a still image or reference images (configured model). Pass `image_url` to animate an image or `reference_image_urls` for reference-to-video. Video edit/extend workflows are not part of this unified surface; use a dedicated provider-specific tool when one is available. The backend and model family are user-configured via `hermes tools` → Video Generation; the agent does not pick them. Long-running generations may take 30 seconds to several minutes — the call blocks until the video is ready. Returns the result in the `video` field — either an HTTP URL or an absolute file path; reference it in your response using the current platform's file-delivery convention.";

#[derive(Clone, Debug, PartialEq)]
struct OpenRouterVideoEntry {
    id: String,
    name: Option<String>,
    supported_durations: Vec<i64>,
    supported_resolutions: Vec<String>,
    supported_aspect_ratios: Vec<String>,
    supported_frame_images: Vec<String>,
    generate_audio: bool,
    seed: bool,
}

#[derive(Clone)]
struct OpenRouterCatalogCache {
    entries: Vec<OpenRouterVideoEntry>,
    fetched_at: f64,
}

fn system_now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

pub struct VideoGenerate {
    profile: PathBuf,
    providers: Arc<MediaProviderRegistry>,
    managed_gateway: Arc<dyn ManagedGateway>,
    openrouter_catalog: Arc<Mutex<Option<OpenRouterCatalogCache>>>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
    video_downloader: Arc<dyn VideoOutputDownloader>,
}

impl VideoGenerate {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            providers: Arc::new(MediaProviderRegistry::new()),
            managed_gateway: Arc::new(EnvManagedGateway),
            openrouter_catalog: Arc::new(Mutex::new(None)),
            clock: Arc::new(system_now_secs),
            video_downloader: Arc::new(RetryingVideoOutputDownloader::default()),
        }
    }

    pub fn with_providers(&self, providers: Arc<MediaProviderRegistry>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers,
            managed_gateway: Arc::clone(&self.managed_gateway),
            openrouter_catalog: Arc::clone(&self.openrouter_catalog),
            clock: Arc::clone(&self.clock),
            video_downloader: Arc::clone(&self.video_downloader),
        }
    }

    pub fn with_managed_gateway(&self, gateway: Arc<dyn ManagedGateway>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: gateway,
            openrouter_catalog: Arc::clone(&self.openrouter_catalog),
            clock: Arc::clone(&self.clock),
            video_downloader: Arc::clone(&self.video_downloader),
        }
    }

    pub fn with_seams(
        &self,
        providers: Arc<MediaProviderRegistry>,
        gateway: Arc<dyn ManagedGateway>,
    ) -> Self {
        Self {
            profile: self.profile.clone(),
            providers,
            managed_gateway: gateway,
            openrouter_catalog: Arc::clone(&self.openrouter_catalog),
            clock: Arc::clone(&self.clock),
            video_downloader: Arc::clone(&self.video_downloader),
        }
    }

    /// Inject the OpenRouter catalog cache clock (deterministic TTL tests).
    pub fn with_clock(&self, clock: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: Arc::clone(&self.managed_gateway),
            openrouter_catalog: Arc::clone(&self.openrouter_catalog),
            clock,
            video_downloader: Arc::clone(&self.video_downloader),
        }
    }

    /// Inject the video output download/cache seam (deterministic retry tests).
    pub fn with_video_output_downloader(&self, downloader: Arc<dyn VideoOutputDownloader>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: Arc::clone(&self.managed_gateway),
            openrouter_catalog: Arc::clone(&self.openrouter_catalog),
            clock: Arc::clone(&self.clock),
            video_downloader: downloader,
        }
    }

    pub fn available(profile: &Path) -> bool {
        let config = media::media_config(profile).video_gen;
        config.use_gateway
            || !config.provider.is_empty()
            || !config.model.is_empty()
            || !config.fal.base_url.is_empty()
            || !config.xai.base_url.is_empty()
            || !config.openrouter.base_url.is_empty()
            || !config.deepinfra.base_url.is_empty()
            || [
                "FAL_KEY",
                "FAL_BASE_URL",
                "FAL_QUEUE_BASE_URL",
                "FAL_VIDEO_MODEL",
                "FAL_QUEUE_GATEWAY_URL",
                "XAI_API_KEY",
                "XAI_BASE_URL",
                "OPENROUTER_API_KEY",
                "OPENROUTER_BASE_URL",
                "DEEPINFRA_API_KEY",
                "DEEPINFRA_BASE_URL",
            ]
            .iter()
            .any(|name| media::profile_env(profile, name).is_some())
    }

    pub fn definition(&self) -> Value {
        let config = media::media_config(&self.profile).video_gen;
        let provider = resolve_provider(&config, &self.profile);
        let mut parts = vec![GENERIC_DESCRIPTION.to_owned()];
        let Some(provider) = provider else {
            parts.push("\nNo video backend is available. Calls will return an error until the user picks one via `hermes tools` → Video Generation.".to_owned());
            return json!({
                "name": TOOL,
                "description": parts.join("\n"),
                "parameters": {
                    "type": "object",
                    "properties": {
                        "prompt": prompt_property()
                    },
                    "required": ["prompt"]
                }
            });
        };
        let caps = self.capabilities_for(&config, &provider);
        let can_i2v = caps.modalities.contains(&"image");
        if can_i2v && !caps.modalities.contains(&"text") {
            parts.push("- image-to-video only: image_url is REQUIRED".to_owned());
        } else if !can_i2v {
            parts.push("- text-to-video only (no image input)".to_owned());
        }
        if caps.audio_always_on && !caps.supports_audio {
            parts.push("- audio: native stereo audio is generated with every video (always on; no toggle) — describe the desired sound in the prompt".to_owned());
        }
        let mut properties = Map::new();
        properties.insert("prompt".to_owned(), prompt_property());
        if can_i2v {
            properties.insert(
                "image_url".to_owned(),
                json!({"type": "string", "description": "Still image to animate (image-to-video): a public HTTPS URL or a local file path. Omit for text-to-video."}),
            );
            if caps.max_reference_images > 0 {
                properties.insert(
                    "reference_image_urls".to_owned(),
                    json!({
                        "type": "array",
                        "items": {"type": "string"},
                        "maxItems": caps.max_reference_images,
                        "description": "Reference images, as public HTTPS URLs or local file paths (style or character refs)."
                    }),
                );
            }
        }
        properties.insert(
            "duration".to_owned(),
            json!({
                "type": "integer",
                "minimum": caps.min_duration,
                "maximum": caps.max_duration,
                "description": "Video duration in seconds. Omit for the provider default."
            }),
        );
        properties.insert(
            "aspect_ratio".to_owned(),
            json!({
                "type": "string",
                "enum": if caps.aspect_ratios.is_empty() { json!(COMMON_ASPECT_RATIOS) } else { json!(caps.aspect_ratios) },
                "description": "Output aspect ratio.",
                "default": DEFAULT_ASPECT_RATIO
            }),
        );
        properties.insert(
            "resolution".to_owned(),
            json!({
                "type": "string",
                "enum": if caps.resolutions.is_empty() { json!(COMMON_RESOLUTIONS) } else { json!(caps.resolutions) },
                "description": "Output resolution.",
                "default": DEFAULT_RESOLUTION
            }),
        );
        if caps.supports_negative_prompt {
            properties.insert(
                "negative_prompt".to_owned(),
                json!({"type": "string", "description": "Content to avoid in the output."}),
            );
        }
        if caps.supports_audio {
            properties.insert(
                "audio".to_owned(),
                json!({"type": "boolean", "description": "Enable native audio generation (affects pricing tier)."}),
            );
        }
        if caps.supports_seed {
            properties.insert(
                "seed".to_owned(),
                json!({"type": "integer", "description": "Seed for reproducible outputs."}),
            );
        }
        if caps.supports_upscale {
            properties.insert(
                "upscale".to_owned(),
                json!({"type": "boolean", "description": "High-resolution pass via the backend's video upscaler (~2x, extra cost/latency). Omit for native resolution."}),
            );
        }
        json!({
            "name": TOOL,
            "description": parts.join("\n"),
            "parameters": {
                "type": "object",
                "properties": Value::Object(properties),
                "required": ["prompt"]
            }
        })
    }

    fn capabilities_for(&self, config: &VideoGenConfig, provider: &str) -> Capabilities {
        if matches!(provider, "fal" | "xai") {
            return capabilities(config, &self.profile, provider);
        }
        if provider == "openrouter" {
            let model = configured_model(config, &self.profile, "openrouter");
            return openrouter_capabilities(self.sync_openrouter_entry(&model).as_ref());
        }
        if let Some(provider_impl) = self.providers.video(provider) {
            return capabilities_from_value(&provider_impl.capabilities());
        }
        capabilities(config, &self.profile, provider)
    }

    fn cached_openrouter_entries(&self) -> Option<Vec<OpenRouterVideoEntry>> {
        let guard = self
            .openrouter_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .as_ref()
            .map(|cache| cache.entries.clone())
            .filter(|entries| !entries.is_empty())
    }

    fn sync_openrouter_entry(&self, model: &str) -> Option<OpenRouterVideoEntry> {
        self.cached_openrouter_entries()
            .and_then(|entries| openrouter_entry(&entries, model))
            .or_else(|| openrouter_entry(&openrouter_fallback_catalog(), model))
    }

    async fn load_openrouter_entries(&self, base_url: &str) -> Vec<OpenRouterVideoEntry> {
        let now = (self.clock)();
        if let Some(entries) = {
            let guard = self
                .openrouter_catalog
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.as_ref().and_then(|cache| {
                (now - cache.fetched_at < OPENROUTER_CATALOG_TTL_SECS && !cache.entries.is_empty())
                    .then(|| cache.entries.clone())
            })
        } {
            return entries;
        }
        let entries = match self.fetch_openrouter_catalog(base_url).await {
            Ok(entries) if !entries.is_empty() => entries,
            _ => return openrouter_fallback_catalog(),
        };
        let mut guard = self
            .openrouter_catalog
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = Some(OpenRouterCatalogCache {
            entries: entries.clone(),
            fetched_at: now,
        });
        entries
    }

    async fn fetch_openrouter_catalog(
        &self,
        base_url: &str,
    ) -> Result<Vec<OpenRouterVideoEntry>, String> {
        let client = http_client(5, Duration::from_secs(10)).map_err(|(error, _)| error)?;
        let url = format!("{base_url}/videos/models");
        let (status, bytes, _) =
            openrouter_get(&client, &url, None, media::MAX_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(format!(
                "OpenRouter video catalog failed (HTTP {}): {}",
                status.as_u16(),
                media::error_detail(&bytes)
            ));
        }
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "OpenRouter video catalog was not valid JSON".to_owned())?;
        Ok(parse_openrouter_catalog(&parsed))
    }

    async fn openrouter_entry_for(
        &self,
        base_url: &str,
        model: &str,
    ) -> Option<OpenRouterVideoEntry> {
        let entries = self.load_openrouter_entries(base_url).await;
        openrouter_entry(&entries, model)
    }

    pub async fn invoke(&self, arguments: &Value) -> String {
        let config = media::media_config(&self.profile).video_gen;
        let prompt = arguments
            .get("prompt")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let configured_provider = config.provider.trim().to_ascii_lowercase();
        let selection = media_providers::selection_name(&config.provider, config.use_gateway);
        let provider = match selection.as_deref() {
            Some("nous") => Some("fal".to_owned()),
            _ => resolve_provider(&config, &self.profile),
        };
        let error_provider = if !configured_provider.is_empty() {
            configured_provider.clone()
        } else {
            selection.clone().unwrap_or_default()
        };
        let fail = |error: String, error_type: &str, model: String| -> String {
            let mut value = json!({
                "success": false,
                "video": null,
                "error": media::bounded_redacted(&error),
                "error_type": error_type,
                "model": model,
                "prompt": prompt,
                "aspect_ratio": DEFAULT_ASPECT_RATIO,
                "provider": error_provider
            });
            media::redact_value(&mut value);
            pretty(&value)
        };
        let Some(provider) = provider else {
            if !configured_provider.is_empty() {
                return fail(
                    format!(
                        "video_gen.provider='{configured_provider}' is set but no plugin registered that name. Run `hermes plugins list` to see installed video gen backends, or `hermes tools` → Video Generation to pick one."
                    ),
                    "provider_not_registered",
                    String::new(),
                );
            }
            return fail(
                "No video generation backend is configured. Run `hermes tools` → Video Generation to enable one (xAI, FAL, OpenRouter, or DeepInfra).".to_owned(),
                "no_provider_configured",
                String::new(),
            );
        };
        let builtin_provider = matches!(
            provider.as_str(),
            "fal" | "xai" | "openrouter" | "deepinfra"
        );
        let external_provider = if builtin_provider {
            None
        } else {
            self.providers.video(&provider)
        };
        if !builtin_provider && external_provider.is_none() {
            return fail(
                format!(
                    "video_gen.provider='{provider}' is set but no plugin registered that name. Run `hermes plugins list` to see installed video gen backends, or `hermes tools` → Video Generation to pick one."
                ),
                "provider_not_registered",
                String::new(),
            );
        }
        if prompt.is_empty() {
            return fail(
                "prompt is required for video generation".to_owned(),
                "missing_prompt",
                String::new(),
            );
        }
        if arguments.get("operation").is_some() || arguments.get("video_url").is_some() {
            return fail(
                "video_generate only supports text-to-video, image-to-video, and reference-to-video; use a provider-specific tool for video edit/extend".to_owned(),
                "invalid_request",
                String::new(),
            );
        }
        let mut model = configured_model(&config, &self.profile, &provider);
        if !builtin_provider
            && model.trim().is_empty()
            && let Some(provider_impl) = &external_provider
        {
            model = provider_impl.default_model().unwrap_or_default();
        }
        let duration = coerce_int(arguments.get("duration"));
        let aspect_ratio = arguments
            .get("aspect_ratio")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_ASPECT_RATIO)
            .to_owned();
        let resolution = arguments
            .get("resolution")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_RESOLUTION)
            .to_owned();
        let negative_prompt = arguments
            .get("negative_prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let audio = coerce_bool(arguments.get("audio"));
        let seed = coerce_int(arguments.get("seed"));

        // Resolve/inline image inputs through the shared media chokepoint.
        let image_arg = arguments
            .get("image_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let raw_refs: Vec<String> = match arguments.get("reference_image_urls") {
            Some(Value::String(text)) => vec![text.trim().to_owned()],
            Some(Value::Array(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(|text| text.trim().to_owned())
                .filter(|text| !text.is_empty())
                .collect(),
            _ => Vec::new(),
        };
        let mut image_url = match image_arg {
            Some(source) => match self.inline_source(source, &provider).await {
                Ok(url) => Some(url),
                Err(error) => return fail(error, "io_error", model),
            },
            None => None,
        };
        let mut reference_image_urls = Vec::new();
        for source in &raw_refs {
            match self.inline_source(source, &provider).await {
                Ok(url) => reference_image_urls.push(url),
                Err(error) => return fail(error, "io_error", model),
            }
        }
        let mut reference_image_urls =
            (!reference_image_urls.is_empty()).then_some(reference_image_urls);
        let inline_budget = if provider == "fal" {
            Some(MAX_INLINE_IMAGE_CHARS)
        } else {
            external_provider.as_ref().and_then(|provider_impl| {
                media_providers::video_inline_budget(provider_impl.as_ref())
            })
        };
        if let Some(budget) = inline_budget {
            let mut all: Vec<String> = Vec::new();
            let had_image = image_url.is_some();
            if let Some(url) = image_url.take() {
                all.push(url);
            }
            if let Some(refs) = reference_image_urls.take() {
                all.extend(refs);
            }
            let fitted = crate::image_codec::fit_inline_budget(&all, budget);
            let total: usize = fitted
                .iter()
                .filter(|url| url.starts_with("data:"))
                .map(String::len)
                .sum();
            if total > budget {
                return fail(
                    format!(
                        "Inline source images exceed the video provider request budget ({total} > {budget} chars) even after downscaling. Use smaller source images."
                    ),
                    "source_too_large",
                    model,
                );
            }
            let mut iter = fitted.into_iter();
            if had_image {
                image_url = iter.next();
            }
            let refs: Vec<String> = iter.collect();
            reference_image_urls = (!refs.is_empty()).then_some(refs);
        }
        let result = match provider.as_str() {
            "fal" => {
                self.generate_fal(
                    &config,
                    &model,
                    &prompt,
                    image_url.take(),
                    reference_image_urls.as_deref(),
                    duration,
                    &aspect_ratio,
                    &resolution,
                    negative_prompt.as_deref(),
                    audio,
                    seed,
                    arguments
                        .get("upscale")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                )
                .await
            }
            "xai" => {
                if image_url.is_some() && reference_image_urls.is_some() {
                    return fail(
                        "image_url and reference_image_urls cannot be combined on xAI".to_owned(),
                        "conflicting_inputs",
                        model,
                    );
                }
                self.generate_xai(
                    &config,
                    &model,
                    &prompt,
                    image_url.take(),
                    reference_image_urls.as_deref(),
                    duration,
                    &aspect_ratio,
                    &resolution,
                )
                .await
            }
            "openrouter" => {
                let had_image = image_url.is_some();
                self.generate_openrouter(
                    &config,
                    &model,
                    &prompt,
                    image_url.take(),
                    reference_image_urls.as_deref(),
                    duration,
                    &aspect_ratio,
                    &resolution,
                    audio,
                    seed,
                    had_image,
                )
                .await
            }
            "deepinfra" => {
                let had_image = image_url.is_some();
                self.generate_deepinfra(
                    &config,
                    &model,
                    &prompt,
                    image_url.take(),
                    duration,
                    &aspect_ratio,
                    &resolution,
                    negative_prompt.as_deref(),
                    seed,
                    had_image,
                )
                .await
            }
            _ => {
                let provider_impl = external_provider.expect("external provider checked");
                self.generate_external(
                    provider_impl,
                    &model,
                    &prompt,
                    image_url.take(),
                    reference_image_urls.as_deref(),
                    duration,
                    &aspect_ratio,
                    &resolution,
                    negative_prompt.as_deref(),
                    audio,
                    seed,
                    arguments
                        .get("upscale")
                        .and_then(Value::as_bool)
                        .or(Some(false)),
                )
                .await
            }
        };
        match result {
            Ok(mut value) => {
                media::redact_value(&mut value);
                pretty(&value)
            }
            Err((error, error_type)) => fail(error, error_type, model),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn generate_external(
        &self,
        provider: Arc<dyn VideoGenProvider>,
        model: &str,
        prompt: &str,
        image_url: Option<String>,
        reference_image_urls: Option<&[String]>,
        duration: Option<i64>,
        aspect_ratio: &str,
        resolution: &str,
        negative_prompt: Option<&str>,
        audio: Option<bool>,
        seed: Option<i64>,
        upscale: Option<bool>,
    ) -> Result<Value, (String, &'static str)> {
        let name = provider.name().trim().to_owned();
        let modality = if image_url.is_some() {
            "image"
        } else if reference_image_urls.is_some() {
            "reference"
        } else {
            "text"
        };
        let request = VideoGenRequest {
            prompt: prompt.to_owned(),
            model: (!model.trim().is_empty()).then(|| model.trim().to_owned()),
            image_url: image_url.clone(),
            reference_image_urls: reference_image_urls.map(|items| items.to_vec()),
            duration,
            aspect_ratio: aspect_ratio.to_owned(),
            resolution: resolution.to_owned(),
            negative_prompt: negative_prompt.map(str::to_owned),
            audio,
            seed,
            upscale,
        };
        let result = provider
            .generate(request)
            .await
            .map_err(|failure: ProviderFailure| {
                (
                    format!("Provider '{name}' error: {}", failure.error),
                    static_video_error_type(&failure.error_type),
                )
            })?;
        let Some(mut object) = result.as_object().cloned() else {
            return Err((
                "Provider returned a non-dict result".to_owned(),
                "provider_contract",
            ));
        };
        object.entry("success".to_owned()).or_insert(json!(true));
        object.entry("video".to_owned()).or_insert(Value::Null);
        object.insert("provider".to_owned(), json!(name));
        object.entry("model".to_owned()).or_insert(json!(model));
        object.entry("prompt".to_owned()).or_insert(json!(prompt));
        object
            .entry("modality".to_owned())
            .or_insert(json!(modality));
        object
            .entry("aspect_ratio".to_owned())
            .or_insert(json!(aspect_ratio));
        object
            .entry("duration".to_owned())
            .or_insert(json!(duration.unwrap_or(0)));
        if object.get("success") == Some(&json!(false)) {
            object
                .entry("error".to_owned())
                .or_insert(json!("provider error"));
            object
                .entry("error_type".to_owned())
                .or_insert(json!("provider_error"));
        }
        Ok(Value::Object(object))
    }

    async fn inline_source(&self, source: &str, provider: &str) -> Result<String, String> {
        let trimmed = source.trim();
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            if provider == "openrouter" && !trimmed.starts_with("https://") {
                return Err(
                    "image inputs must be public HTTPS URLs or data:image/ URLs (OpenRouter fetches them itself)".to_owned(),
                );
            }
            return Ok(trimmed.to_owned());
        }
        if trimmed.starts_with("data:") {
            if provider == "openrouter" && !trimmed.to_ascii_lowercase().starts_with("data:image/")
            {
                return Err(
                    "image inputs must be public HTTPS URLs or data:image/ URLs (OpenRouter fetches them itself)".to_owned(),
                );
            }
            return Ok(trimmed.to_owned());
        }
        let resolved = resolve_media(&self.profile, trimmed, MediaKind::Image, timeout_secs(30))
            .await
            .map_err(|error| format!("Could not read source image: {error}"))?;
        Ok(media::data_url(&resolved.bytes, &resolved.mime))
    }

    #[allow(clippy::too_many_arguments)]
    async fn generate_fal(
        &self,
        config: &VideoGenConfig,
        configured_model: &str,
        prompt: &str,
        image_url: Option<String>,
        reference_image_urls: Option<&[String]>,
        duration: Option<i64>,
        aspect_ratio: &str,
        resolution: &str,
        negative_prompt: Option<&str>,
        audio: Option<bool>,
        seed: Option<i64>,
        upscale: bool,
    ) -> Result<Value, (String, &'static str)> {
        let _ = reference_image_urls;
        let (family_id, family) = resolve_family(configured_model);
        let modality = if image_url.is_some() { "image" } else { "text" };
        let endpoint = if modality == "image" {
            family.image_endpoint
        } else {
            family.text_endpoint
        };
        let Some(endpoint) = endpoint else {
            return Err((
                if modality == "image" {
                    format!(
                        "FAL family {family_id} has no image-to-video endpoint. Pick a family with image-to-video support via `hermes tools` → Video Generation."
                    )
                } else {
                    format!(
                        "FAL family {family_id} has no text-to-video endpoint. Pass an image_url to use its image-to-video endpoint, or pick a different family."
                    )
                },
                "modality_unsupported",
            ));
        };
        let base_url = media::endpoint_override(
            &self.profile,
            &config.fal.base_url,
            &["FAL_BASE_URL", "FAL_QUEUE_BASE_URL"],
            DEFAULT_FAL_BASE_URL,
        );
        let direct_key = media::profile_env(&self.profile, "FAL_KEY");
        let selection = media_providers::selection_name(&config.provider, config.use_gateway);
        if selection.as_deref() == Some("fal") && direct_key.is_none() && !is_loopback(&base_url) {
            return Err((
                media_providers::selection_error("video_gen", "fal", "FAL_KEY is not set"),
                "auth_required",
            ));
        }
        let managed_route = media_providers::resolve_fal_gateway(
            &self.profile,
            "video_gen",
            selection.as_deref(),
            self.managed_gateway.as_ref(),
            direct_key.is_some() || is_loopback(&base_url),
        )
        .map_err(|error| (error, "auth_required"))?;
        let api_key = match &managed_route {
            Some(route) => Some(route.user_token.clone()),
            None => direct_key,
        };
        if api_key.is_none() && !is_loopback(&base_url) {
            return Err((
                "No FAL backend available. Either set FAL_KEY (run `hermes tools` → Video Generation → FAL to configure) or sign in to Nous (`hermes setup`) for managed gateway access.".to_owned(),
                "auth_required",
            ));
        }
        let (effective_base_url, managed) = match &managed_route {
            Some(route) => (route.gateway_origin.clone(), true),
            None => (base_url.clone(), false),
        };
        let payload = build_family_payload(
            &family,
            prompt,
            image_url.as_deref(),
            duration,
            aspect_ratio,
            resolution,
            negative_prompt,
            audio,
            seed,
        );
        let result = fal_video_submit(
            &effective_base_url,
            api_key.as_deref(),
            endpoint,
            &payload,
            Duration::from_secs(240),
            managed,
            self.managed_gateway.as_ref(),
        )
        .await
        .map_err(|error| (format!("FAL video generation failed: {error}"), "api_error"))?;
        let video_url = result.url.ok_or_else(|| {
            (
                "FAL returned no video URL in response".to_owned(),
                "empty_response",
            )
        })?;
        let mut upscaled = false;
        let mut final_url = video_url.clone();
        if upscale {
            let upscale_payload = json!({
                "video_url": video_url,
                "upscale_mode": "factor",
                "upscale_factor": 2
            });
            if let Ok(up) = fal_video_submit(
                &effective_base_url,
                api_key.as_deref(),
                "fal-ai/seedvr/upscale/video",
                &upscale_payload,
                Duration::from_secs(240),
                managed,
                self.managed_gateway.as_ref(),
            )
            .await
                && let Some(url) = up.url
            {
                final_url = url;
                upscaled = true;
            }
        }
        if config.fal.download_output
            && let Some(path) = self
                .video_downloader
                .download(&self.profile, "fal", &effective_base_url, &final_url)
                .await
        {
            final_url = path.display().to_string();
        }
        let payload_duration = payload
            .get("duration")
            .map(|value| {
                if let Some(number) = value.as_i64() {
                    number
                } else {
                    value
                        .as_str()
                        .map(|text| {
                            text.chars()
                                .filter(char::is_ascii_digit)
                                .collect::<String>()
                        })
                        .and_then(|digits| digits.parse::<i64>().ok())
                        .unwrap_or(0)
                }
            })
            .unwrap_or(0);
        Ok(json!({
            "success": true,
            "video": final_url,
            "model": family_id,
            "prompt": prompt,
            "modality": modality,
            "aspect_ratio": if payload.get("aspect_ratio").is_some() { aspect_ratio } else { "" },
            "duration": payload_duration,
            "provider": "fal",
            "endpoint": endpoint,
            "upscaled": upscaled
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn generate_xai(
        &self,
        config: &VideoGenConfig,
        configured_model: &str,
        prompt: &str,
        image_url: Option<String>,
        reference_image_urls: Option<&[String]>,
        duration: Option<i64>,
        aspect_ratio: &str,
        resolution: &str,
    ) -> Result<Value, (String, &'static str)> {
        let base_url = media::endpoint_override(
            &self.profile,
            &config.xai.base_url,
            &["XAI_BASE_URL"],
            DEFAULT_XAI_BASE_URL,
        );
        let Some(api_key) = media::profile_env(&self.profile, "XAI_API_KEY")
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
        else {
            return Err((
                "No xAI credentials found. Sign in via `hermes auth add xai-oauth` (SuperGrok / Premium+) or set XAI_API_KEY from https://console.x.ai/.".to_owned(),
                "auth_required",
            ));
        };
        let refs: Vec<String> = reference_image_urls
            .map(|items| items.to_vec())
            .unwrap_or_default();
        if refs.len() > 7 {
            return Err((
                "reference_image_urls supports at most 7 images on xAI".to_owned(),
                "too_many_references",
            ));
        }
        let modality = if !refs.is_empty() {
            "reference"
        } else if image_url.is_some() {
            "image"
        } else {
            "text"
        };
        let model = if !configured_model.trim().is_empty() {
            configured_model.trim().to_owned()
        } else if modality == "image" {
            "grok-imagine-video-1.5".to_owned()
        } else {
            "grok-imagine-video".to_owned()
        };
        let model = if modality == "reference" && model != "grok-imagine-video" {
            "grok-imagine-video".to_owned()
        } else if modality == "image"
            && (model == "grok-imagine-video"
                || matches!(
                    model.as_str(),
                    "grok-imagine-video-1.5-preview" | "grok-imagine-video-1.5-2026-05-30"
                ))
            && configured_model == "grok-imagine-video"
        {
            // xAI's image-to-video default model when config leaves the generic default.
            "grok-imagine-video-1.5".to_owned()
        } else {
            model
        };
        let aspect = if ["1:1", "16:9", "9:16", "4:3", "3:4", "3:2", "2:3"].contains(&aspect_ratio)
        {
            aspect_ratio
        } else {
            DEFAULT_ASPECT_RATIO
        };
        let resolution = match resolution.to_ascii_lowercase().as_str() {
            "480p" => "480p",
            _ => "720p",
        };
        let max_seconds = if modality == "reference" { 10 } else { 15 };
        let duration = duration.unwrap_or(8).clamp(1, max_seconds);
        let mut payload = json!({
            "model": model,
            "prompt": prompt,
            "duration": duration,
            "aspect_ratio": aspect,
            "resolution": resolution
        });
        if let Some(url) = &image_url {
            payload["image"] = json!({"url": url});
        }
        if !refs.is_empty() {
            payload["reference_images"] = json!(
                refs.iter()
                    .map(|url| json!({"url": url}))
                    .collect::<Vec<_>>()
            );
        }
        if let Some(options) = crate::image_external::xai_storage_options(
            &self.profile,
            "video_gen",
            "hermes-xai-video",
            "mp4",
        ) {
            payload["storage_options"] = options;
        }
        let client = http_client(60, Duration::from_secs(120))?;
        let (status, bytes) = post_json(
            &client,
            &format!("{base_url}/videos/generations"),
            Some(&api_key),
            &payload,
        )
        .await
        .map_err(|error| (format!("xAI video generation failed: {error}"), "api_error"))?;
        if !status.is_success() {
            return Err((
                format!(
                    "xAI submit failed ({}): {}",
                    status.as_u16(),
                    media::error_detail(&bytes)
                ),
                "api_error",
            ));
        }
        let submitted: Value = serde_json::from_slice(&bytes).map_err(|_| {
            (
                "xAI video response was not valid JSON".to_owned(),
                "api_error",
            )
        })?;
        let Some(request_id) = submitted
            .get("request_id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return Err((
                "xAI video response did not include request_id".to_owned(),
                "api_error",
            ));
        };
        let deadline = Instant::now() + Duration::from_secs(240);
        let (status_text, body) = loop {
            if Instant::now() >= deadline {
                return Err((
                    "Timed out waiting for xAI video request after 240s".to_owned(),
                    "timeout",
                ));
            }
            let (status, bytes) = get_json(
                &client,
                &format!("{base_url}/videos/{request_id}"),
                Some(&api_key),
            )
            .await
            .map_err(|error| (format!("xAI video poll failed: {error}"), "api_error"))?;
            if !status.is_success() {
                return Err((
                    format!(
                        "xAI video poll failed ({}): {}",
                        status.as_u16(),
                        media::error_detail(&bytes)
                    ),
                    "api_error",
                ));
            }
            let body: Value = serde_json::from_slice(&bytes)
                .map_err(|_| ("xAI video poll was not valid JSON".to_owned(), "api_error"))?;
            let status_text = body
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(
                status_text.as_str(),
                "done" | "failed" | "error" | "expired" | "cancelled"
            ) {
                break (status_text, body);
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        };
        if status_text != "done" {
            let message = body
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| body.get("message").and_then(Value::as_str))
                .unwrap_or("video request failed")
                .to_owned();
            return Err((message, "api_error"));
        }
        let video = body.get("video").cloned().unwrap_or_else(|| json!({}));
        let stored_public = video
            .pointer("/file_output/public_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty());
        let temporary = video
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty());
        let Some(public_video_url) = stored_public.or(temporary) else {
            return Err((
                "xAI video request completed without a video URL".to_owned(),
                "empty_response",
            ));
        };
        let mut video_ref = public_video_url.to_owned();
        if config.xai.download_output
            && let Some(path) = self
                .video_downloader
                .download(&self.profile, "xai", &base_url, public_video_url)
                .await
        {
            video_ref = path.display().to_string();
        }
        let mut value = json!({
            "success": true,
            "video": video_ref,
            "model": body.get("model").and_then(Value::as_str).unwrap_or(&model),
            "prompt": prompt,
            "modality": modality,
            "aspect_ratio": aspect,
            "duration": video.get("duration").and_then(Value::as_i64).unwrap_or(duration),
            "provider": "xai",
            "request_id": request_id,
            "operation": "generate",
            "storage_enabled": config.xai.storage.enabled
        });
        if let Some(stored) = stored_public {
            value["public_url"] = json!(stored);
            if temporary.is_some_and(|temp| temp != stored) {
                value["temporary_url"] = json!(temporary);
            }
        }
        if let Some(file_output) = video.get("file_output") {
            for key in [
                "filename",
                "expires_at",
                "public_url_expires_at",
                "public_url_error",
                "storage_error",
            ] {
                if let Some(field) = file_output.get(key)
                    && !field.is_null()
                {
                    value[key] = field.clone();
                }
            }
        }
        if let Some(usage) = body.get("usage")
            && !usage.is_null()
        {
            value["usage"] = usage.clone();
        }
        media::redact_value(&mut value);
        Ok(value)
    }

    #[allow(clippy::too_many_arguments)]
    async fn generate_openrouter(
        &self,
        config: &VideoGenConfig,
        configured_model: &str,
        prompt: &str,
        image_url: Option<String>,
        reference_image_urls: Option<&[String]>,
        duration: Option<i64>,
        aspect_ratio: &str,
        resolution: &str,
        audio: Option<bool>,
        seed: Option<i64>,
        had_image: bool,
    ) -> Result<Value, (String, &'static str)> {
        let base_url = media::endpoint_override(
            &self.profile,
            &config.openrouter.base_url,
            &["OPENROUTER_BASE_URL"],
            DEFAULT_OPENROUTER_BASE_URL,
        );
        let Some(api_key) = media::resolve_secret(&self.profile, "", "", &["OPENROUTER_API_KEY"])
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
        else {
            return Err((
                "No OpenRouter credential: set OPENROUTER_API_KEY or run `hermes auth add openrouter`"
                    .to_owned(),
                "missing_credentials",
            ));
        };
        let model = if configured_model.trim().is_empty() {
            OPENROUTER_DEFAULT_MODEL.to_owned()
        } else {
            configured_model.trim().to_owned()
        };
        let catalog_entry = self.openrouter_entry_for(&base_url, &model).await;
        let refs: Vec<String> = reference_image_urls
            .map(|items| {
                items
                    .iter()
                    .take(OPENROUTER_MAX_REFERENCE_IMAGES)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let payload = build_openrouter_payload(
            catalog_entry.as_ref(),
            &model,
            prompt,
            image_url.as_deref(),
            &refs,
            duration,
            aspect_ratio,
            resolution,
            audio,
            seed,
        );
        let response_aspect = payload
            .get("aspect_ratio")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let response_duration = payload.get("duration").and_then(Value::as_i64).unwrap_or(0);
        let client = http_client(60, Duration::from_secs(120))?;
        let (status, bytes, _) = openrouter_post(
            &client,
            &format!("{base_url}/videos"),
            Some(&api_key),
            &payload,
        )
        .await
        .map_err(|error| {
            (
                format!("OpenRouter video generation failed: {error}"),
                "api_error",
            )
        })?;
        if !status.is_success() {
            return Err((
                format!(
                    "OpenRouter rejected the request (HTTP {}): {}",
                    status.as_u16(),
                    media::error_detail(&bytes)
                ),
                "api_error",
            ));
        }
        let submitted: Value = serde_json::from_slice(&bytes).map_err(|_| {
            (
                "OpenRouter response was not valid JSON".to_owned(),
                "api_error",
            )
        })?;
        let Some(job_id) = submitted
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        else {
            return Err((
                "OpenRouter submit response did not contain a job id".to_owned(),
                "api_error",
            ));
        };
        let deadline = Instant::now() + Duration::from_secs(240);
        let (job_status, job) = loop {
            if Instant::now() >= deadline {
                return Err((
                    "OpenRouter video job did not finish within 240s (last status=unknown)"
                        .to_owned(),
                    "timeout",
                ));
            }
            let (status, bytes, _) = openrouter_get(
                &client,
                &format!("{base_url}/videos/{job_id}"),
                Some(&api_key),
                media::MAX_RESPONSE_BYTES,
            )
            .await
            .map_err(|error| (format!("OpenRouter poll failed: {error}"), "api_error"))?;
            if !status.is_success() {
                return Err((
                    format!(
                        "OpenRouter poll failed (HTTP {}): {}",
                        status.as_u16(),
                        media::error_detail(&bytes)
                    ),
                    "api_error",
                ));
            }
            let job: Value = serde_json::from_slice(&bytes)
                .map_err(|_| ("OpenRouter poll was not valid JSON".to_owned(), "api_error"))?;
            let job_status = job
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_ascii_lowercase();
            if matches!(
                job_status.as_str(),
                "completed" | "failed" | "cancelled" | "canceled" | "expired"
            ) {
                break (job_status, job);
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        };
        if job_status != "completed" {
            let message = job
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("video job failed")
                .to_owned();
            return Err((message, "job_failed"));
        }
        let content_url = format!("{base_url}/videos/{job_id}/content");
        let (status, bytes, content_type) = openrouter_get(
            &client,
            &content_url,
            Some(&api_key),
            OPENROUTER_MAX_VIDEO_BYTES,
        )
        .await
        .map_err(|error| {
            (
                format!("OpenRouter video download failed: {error}"),
                "api_error",
            )
        })?;
        if !status.is_success() {
            return Err((
                format!(
                    "OpenRouter video download failed (HTTP {}): {}",
                    status.as_u16(),
                    media::error_detail(&bytes)
                ),
                "api_error",
            ));
        }
        if let Some(content_type) = content_type.as_deref()
            && !content_type.starts_with("video/")
        {
            return Err((
                format!(
                    "OpenRouter video download returned non-video content type: {content_type}"
                ),
                "api_error",
            ));
        }
        if bytes.is_empty() {
            return Err(("Video was empty (0 bytes).".to_owned(), "empty_response"));
        }
        let directory = self.profile.join("cache/generated/videos");
        std::fs::create_dir_all(&directory)
            .map_err(|error| (format!("Could not save video: {error}"), "io_error"))?;
        let extension = if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3])
            || content_type.as_deref() == Some("video/webm")
        {
            "webm"
        } else if content_type.as_deref() == Some("video/quicktime") {
            "mov"
        } else if content_type.as_deref() == Some("video/x-matroska") {
            "mkv"
        } else {
            "mp4"
        };
        let path = directory.join(format!("openrouter_{job_id}.{extension}"));
        std::fs::write(&path, &bytes)
            .map_err(|error| (format!("Could not save video: {error}"), "io_error"))?;
        let saved = std::fs::canonicalize(&path).unwrap_or(path);
        let mut result = json!({
            "success": true,
            "video": saved.display().to_string(),
            "model": model,
            "prompt": prompt,
            "modality": if had_image { "image" } else { "text" },
            "aspect_ratio": response_aspect,
            "duration": response_duration,
            "provider": "openrouter",
            "job_id": job_id
        });
        if let Some(cost) = job
            .get("usage")
            .and_then(|usage| usage.get("cost"))
            .filter(|cost| !cost.is_null())
        {
            result["cost"] = cost.clone();
        }
        Ok(result)
    }

    #[allow(clippy::too_many_arguments)]
    async fn generate_deepinfra(
        &self,
        config: &VideoGenConfig,
        configured_model: &str,
        prompt: &str,
        image_url: Option<String>,
        duration: Option<i64>,
        aspect_ratio: &str,
        resolution: &str,
        negative_prompt: Option<&str>,
        seed: Option<i64>,
        had_image: bool,
    ) -> Result<Value, (String, &'static str)> {
        let base_url = media::endpoint_override(
            &self.profile,
            &config.deepinfra.base_url,
            &["DEEPINFRA_BASE_URL"],
            DEFAULT_DEEPINFRA_BASE_URL,
        );
        let Some(api_key) = media::resolve_secret(&self.profile, "", "", &["DEEPINFRA_API_KEY"])
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
        else {
            return Err((
                "DEEPINFRA_API_KEY is not set. Run `hermes tools` → Video Generation → DeepInfra to configure, or set DEEPINFRA_API_KEY.".to_owned(),
                "missing_credentials",
            ));
        };
        let mut model_id = configured_model.trim().to_owned();
        if model_id.is_empty() {
            model_id = crate::deepinfra_catalog::model_ids(
                &base_url,
                Some(&api_key),
                "video-gen",
                Duration::from_secs(5),
            )
            .await
            .into_iter()
            .next()
            .unwrap_or_default();
        }
        if model_id.is_empty() {
            return Err((
                "no deepinfra video model available (live catalog empty?)".to_owned(),
                "no_model",
            ));
        }
        let mut payload = Map::new();
        payload.insert("model".to_owned(), json!(&model_id));
        payload.insert("prompt".to_owned(), json!(prompt));
        if let Some(duration) = duration {
            payload.insert("seconds".to_owned(), json!(duration.to_string()));
        }
        if !resolution.trim().is_empty() {
            payload.insert("size".to_owned(), json!(resolution.trim()));
        }
        if let Some(negative_prompt) = negative_prompt {
            payload.insert("negative_prompt".to_owned(), json!(negative_prompt));
        }
        if !aspect_ratio.trim().is_empty() {
            payload.insert("aspect_ratio".to_owned(), json!(aspect_ratio.trim()));
        }
        if let Some(url) = &image_url {
            payload.insert("image_url".to_owned(), json!(url));
        }
        if let Some(seed) = seed {
            payload.insert("seed".to_owned(), json!(seed));
        }
        let client = http_client(60, Duration::from_secs(120))?;
        let (status, bytes) = post_json(
            &client,
            &format!("{base_url}/videos"),
            Some(&api_key),
            &Value::Object(payload),
        )
        .await
        .map_err(|error| {
            (
                format!("DeepInfra video generation failed: {error}"),
                "api_error",
            )
        })?;
        if !status.is_success() {
            return Err((
                format!(
                    "DeepInfra video generation failed (HTTP {}): {}",
                    status.as_u16(),
                    media::error_detail(&bytes)
                ),
                "api_error",
            ));
        }
        let submitted: Value = serde_json::from_slice(&bytes).map_err(|_| {
            (
                "DeepInfra video response was not valid JSON".to_owned(),
                "api_error",
            )
        })?;
        let Some(job_id) = submitted
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            return Err((
                "DeepInfra video response did not contain a job id".to_owned(),
                "api_error",
            ));
        };
        let deadline = Instant::now() + Duration::from_secs(900);
        let (job_status, job) = loop {
            if Instant::now() >= deadline {
                return Err((
                    format!(
                        "DeepInfra video job {job_id} did not reach a terminal status within 900s (last status=unknown)"
                    ),
                    "timeout",
                ));
            }
            let (status, bytes) = get_json(
                &client,
                &format!("{base_url}/videos/{job_id}"),
                Some(&api_key),
            )
            .await
            .map_err(|error| (format!("DeepInfra video poll failed: {error}"), "api_error"))?;
            if !status.is_success() {
                return Err((
                    format!(
                        "DeepInfra video poll failed (HTTP {}): {}",
                        status.as_u16(),
                        media::error_detail(&bytes)
                    ),
                    "api_error",
                ));
            }
            let job: Value = serde_json::from_slice(&bytes).map_err(|_| {
                (
                    "DeepInfra video poll was not valid JSON".to_owned(),
                    "api_error",
                )
            })?;
            let job_status = job
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_ascii_lowercase();
            if matches!(
                job_status.as_str(),
                "completed" | "succeeded" | "failed" | "error" | "cancelled" | "canceled"
            ) {
                break (job_status, job);
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        };
        if !matches!(job_status.as_str(), "completed" | "succeeded") {
            let message = job
                .get("error")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| {
                    job.get("error")
                        .and_then(|error| error.get("message"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| format!("video job ended with status={job_status:?}"));
            return Err((message, "job_failed"));
        }
        let output_url = job
            .get("data")
            .and_then(Value::as_array)
            .and_then(|items| {
                items.iter().find_map(|item| {
                    item.get("url")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|url| !url.is_empty())
                })
            })
            .map(str::to_owned);
        let video_ref = if let Some(url) = output_url {
            match self
                .video_downloader
                .download(&self.profile, "deepinfra", &base_url, &url)
                .await
            {
                Some(path) => path.display().to_string(),
                None => url,
            }
        } else {
            let content_url = format!("{base_url}/videos/{job_id}/content");
            let response = client
                .get(&content_url)
                .bearer_auth(&api_key)
                .send()
                .await
                .map_err(|error| {
                    (
                        format!(
                            "DeepInfra video job succeeded but no output could be retrieved: {}",
                            request_error(error)
                        ),
                        "empty_response",
                    )
                })?;
            let status = response.status();
            let content_type = response_content_type(&response);
            let bytes = media::read_body_bounded(response, OPENROUTER_MAX_VIDEO_BYTES)
                .await
                .map_err(|error| {
                    (
                        format!(
                            "DeepInfra video job succeeded but no output could be retrieved: {error}"
                        ),
                        "empty_response",
                    )
                })?;
            if !status.is_success() {
                return Err((
                    format!(
                        "DeepInfra video job succeeded but no output could be retrieved: HTTP {}: {}",
                        status.as_u16(),
                        media::error_detail(&bytes)
                    ),
                    "empty_response",
                ));
            }
            if let Some(content_type) = content_type.as_deref()
                && !content_type.starts_with("video/")
            {
                return Err((
                    format!(
                        "DeepInfra video download returned non-video content type: {content_type}"
                    ),
                    "empty_response",
                ));
            }
            let key = crate::video_output::cache_key(&content_url);
            let Some(path) = crate::video_output::save_video_output_bytes(
                &self.profile,
                "deepinfra",
                &key,
                &bytes,
                content_type.as_deref(),
                &content_url,
            ) else {
                return Err((
                    "DeepInfra video job succeeded but no output could be retrieved: empty video"
                        .to_owned(),
                    "empty_response",
                ));
            };
            path.display().to_string()
        };
        Ok(json!({
            "success": true,
            "video": video_ref,
            "model": job.get("model").and_then(Value::as_str).unwrap_or(&model_id),
            "prompt": prompt,
            "modality": if had_image { "image" } else { "text" },
            "aspect_ratio": aspect_ratio,
            "duration": duration.unwrap_or(0),
            "provider": "deepinfra",
            "job_id": job_id
        }))
    }
}

fn openrouter_fallback_catalog() -> Vec<OpenRouterVideoEntry> {
    vec![OpenRouterVideoEntry {
        id: OPENROUTER_DEFAULT_MODEL.to_owned(),
        name: Some("MiniMax: Hailuo 3 Max".to_owned()),
        supported_durations: (5..=15).collect(),
        supported_resolutions: vec!["768p".to_owned(), "480p".to_owned()],
        supported_aspect_ratios: ["21:9", "16:9", "4:3", "1:1", "3:4", "9:16"]
            .iter()
            .map(|value| (*value).to_owned())
            .collect(),
        supported_frame_images: vec!["first_frame".to_owned(), "last_frame".to_owned()],
        generate_audio: false,
        seed: false,
    }]
}

fn parse_openrouter_catalog(data: &Value) -> Vec<OpenRouterVideoEntry> {
    let Some(entries) = data.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            let object = entry.as_object()?;
            let id = object.get("id").and_then(Value::as_str)?.trim();
            if id.is_empty() {
                return None;
            }
            let strings = |key: &str| -> Vec<String> {
                object
                    .get(key)
                    .and_then(Value::as_array)
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|value| !value.is_empty())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default()
            };
            let durations: Vec<i64> = object
                .get("supported_durations")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            item.as_i64()
                                .or_else(|| item.as_f64().map(|value| value as i64))
                        })
                        .collect()
                })
                .unwrap_or_default();
            Some(OpenRouterVideoEntry {
                id: id.to_owned(),
                name: object
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|value| value.trim().to_owned())
                    .filter(|value| !value.is_empty()),
                supported_durations: durations,
                supported_resolutions: strings("supported_resolutions"),
                supported_aspect_ratios: strings("supported_aspect_ratios"),
                supported_frame_images: strings("supported_frame_images"),
                generate_audio: object
                    .get("generate_audio")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                seed: object.get("seed").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .filter(|entry| !entry.supported_durations.is_empty())
        .collect()
}

fn openrouter_entry(entries: &[OpenRouterVideoEntry], model: &str) -> Option<OpenRouterVideoEntry> {
    entries.iter().find(|entry| entry.id == model).cloned()
}

fn ratio_value(value: &str) -> Option<f64> {
    let (width, height) = value.split_once(':')?;
    let width: f64 = width.trim().parse().ok()?;
    let height: f64 = height.trim().parse().ok()?;
    (height != 0.0).then_some(width / height)
}

fn nearest_duration(value: i64, supported: &[i64]) -> i64 {
    if supported.is_empty() || supported.contains(&value) {
        return value;
    }
    supported
        .iter()
        .copied()
        .min_by_key(|candidate| ((*candidate - value).abs(), *candidate))
        .unwrap_or(value)
}

fn nearest_resolution(value: &str, supported: &[String]) -> String {
    if supported.is_empty() || supported.iter().any(|candidate| candidate == value) {
        return value.to_owned();
    }
    let height_of = |candidate: &str| -> Option<i64> {
        OPENROUTER_RESOLUTION_HEIGHTS
            .iter()
            .find(|(name, _)| *name == candidate)
            .map(|(_, height)| *height)
    };
    let Some(target) = height_of(value) else {
        return supported[0].clone();
    };
    supported
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            height_of(candidate).map(|height| ((height - target).abs(), index, candidate))
        })
        .min_by_key(|(distance, index, _)| (*distance, *index))
        .map(|(_, _, candidate)| candidate.clone())
        .unwrap_or_else(|| supported[0].clone())
}

fn nearest_aspect_ratio(value: &str, supported: &[String]) -> String {
    if supported.is_empty() || supported.iter().any(|candidate| candidate == value) {
        return value.to_owned();
    }
    let Some(target) = ratio_value(value) else {
        return supported[0].clone();
    };
    supported
        .iter()
        .enumerate()
        .filter_map(|(index, candidate)| {
            ratio_value(candidate).map(|ratio| ((ratio - target).abs(), index, candidate))
        })
        .min_by(|left, right| {
            left.0
                .partial_cmp(&right.0)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.1.cmp(&right.1))
        })
        .map(|(_, _, candidate)| candidate.clone())
        .unwrap_or_else(|| supported[0].clone())
}

#[allow(clippy::too_many_arguments)]
fn build_openrouter_payload(
    entry: Option<&OpenRouterVideoEntry>,
    model: &str,
    prompt: &str,
    image_url: Option<&str>,
    reference_image_urls: &[String],
    duration: Option<i64>,
    aspect_ratio: &str,
    resolution: &str,
    audio: Option<bool>,
    seed: Option<i64>,
) -> Value {
    let mut payload = Map::new();
    payload.insert("model".to_owned(), json!(model));
    payload.insert("prompt".to_owned(), json!(prompt));
    if !aspect_ratio.trim().is_empty() {
        let aspect = match entry {
            Some(entry) => {
                nearest_aspect_ratio(aspect_ratio.trim(), &entry.supported_aspect_ratios)
            }
            None => aspect_ratio.trim().to_owned(),
        };
        payload.insert("aspect_ratio".to_owned(), json!(aspect));
    }
    if !resolution.trim().is_empty() {
        let resolution = match entry {
            Some(entry) => nearest_resolution(resolution.trim(), &entry.supported_resolutions),
            None => resolution.trim().to_owned(),
        };
        payload.insert("resolution".to_owned(), json!(resolution));
    }
    if let Some(duration) = duration {
        let duration = match entry {
            Some(entry) => nearest_duration(duration, &entry.supported_durations),
            None => duration,
        };
        payload.insert("duration".to_owned(), json!(duration));
    }
    if let Some(url) = image_url {
        payload.insert(
            "frame_images".to_owned(),
            json!([{
                "type": "image_url",
                "image_url": {"url": url},
                "frame_type": "first_frame"
            }]),
        );
    }
    if !reference_image_urls.is_empty() {
        payload.insert(
            "input_references".to_owned(),
            json!(
                reference_image_urls
                    .iter()
                    .take(OPENROUTER_MAX_REFERENCE_IMAGES)
                    .map(|url| json!({"type": "image_url", "image_url": {"url": url}}))
                    .collect::<Vec<_>>()
            ),
        );
    }
    if let Some(audio) = audio
        && entry.is_some_and(|entry| entry.generate_audio)
    {
        payload.insert("generate_audio".to_owned(), json!(audio));
    }
    if let Some(seed) = seed
        && entry.is_some_and(|entry| entry.seed)
    {
        payload.insert("seed".to_owned(), json!(seed));
    }
    Value::Object(payload)
}

fn openrouter_capabilities(entry: Option<&OpenRouterVideoEntry>) -> Capabilities {
    let Some(entry) = entry else {
        return Capabilities {
            modalities: vec!["text", "image"],
            aspect_ratios: OPENROUTER_ALL_ASPECT_RATIOS
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            resolutions: OPENROUTER_RESOLUTION_HEIGHTS
                .iter()
                .map(|(name, _)| (*name).to_owned())
                .collect(),
            min_duration: 1,
            max_duration: 30,
            supports_audio: true,
            audio_always_on: false,
            supports_negative_prompt: false,
            supports_seed: true,
            supports_upscale: false,
            max_reference_images: OPENROUTER_MAX_REFERENCE_IMAGES,
        };
    };
    let mut durations = entry.supported_durations.clone();
    durations.sort_unstable();
    Capabilities {
        modalities: if entry.supported_frame_images.is_empty() {
            vec!["text"]
        } else {
            vec!["text", "image"]
        },
        aspect_ratios: if entry.supported_aspect_ratios.is_empty() {
            OPENROUTER_ALL_ASPECT_RATIOS
                .iter()
                .map(|value| (*value).to_owned())
                .collect()
        } else {
            entry.supported_aspect_ratios.clone()
        },
        resolutions: if entry.supported_resolutions.is_empty() {
            OPENROUTER_RESOLUTION_HEIGHTS
                .iter()
                .map(|(name, _)| (*name).to_owned())
                .collect()
        } else {
            entry.supported_resolutions.clone()
        },
        min_duration: durations.first().copied().unwrap_or(1),
        max_duration: durations.last().copied().unwrap_or(30),
        supports_audio: entry.generate_audio,
        audio_always_on: false,
        supports_negative_prompt: false,
        supports_seed: entry.seed,
        supports_upscale: false,
        max_reference_images: OPENROUTER_MAX_REFERENCE_IMAGES,
    }
}

fn prompt_property() -> Value {
    json!({
        "type": "string",
        "description": "Text instruction describing the desired video, motion, subject, style, camera movement, etc."
    })
}

fn coerce_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty())
                .then(|| trimmed.parse::<i64>().ok())
                .flatten()
        }
        _ => None,
    }
}

fn coerce_bool(value: Option<&Value>) -> Option<bool> {
    match value? {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        Value::Number(number) => number.as_i64().map(|n| n != 0),
        _ => None,
    }
}

/// Best-effort output download into `<profile>/cache/generated/videos`. On a loopback provider
/// endpoint only loopback output URLs are fetched (a local fake gateway never causes a public
/// network fetch); failures fall back to returning the URL untouched. Runtime callers use the
/// injected [`VideoOutputDownloader`] seam instead.
pub(crate) async fn download_video_output(
    profile: &Path,
    provider: &str,
    provider_base_url: &str,
    url: &str,
) -> Option<PathBuf> {
    RetryingVideoOutputDownloader::default()
        .download(profile, provider, provider_base_url, url)
        .await
}

fn static_video_error_type(error_type: &str) -> &'static str {
    match error_type {
        "provider_not_registered" => "provider_not_registered",
        "provider_contract" => "provider_contract",
        "provider_exception" => "provider_exception",
        "provider_error" => "provider_error",
        "auth_required" => "auth_required",
        "missing_credentials" => "missing_credentials",
        "invalid_request" | "invalid_argument" => "invalid_request",
        "api_error" => "api_error",
        "modality_unsupported" => "modality_unsupported",
        "empty_response" => "empty_response",
        "timeout" => "timeout",
        "job_failed" => "job_failed",
        "no_model" => "no_model",
        "no_model_available" => "no_model_available",
        "missing_dependency" => "missing_dependency",
        "too_many_references" => "too_many_references",
        _ => "provider_error",
    }
}

pub fn resolve_provider(config: &VideoGenConfig, profile: &Path) -> Option<String> {
    let explicit = config.provider.trim().to_ascii_lowercase();
    if config.use_gateway {
        return Some("nous".to_owned());
    }
    if !explicit.is_empty() {
        return Some(explicit);
    }
    if media::profile_env(profile, "FAL_KEY").is_some()
        || media::profile_env(profile, "FAL_BASE_URL").is_some()
        || media::profile_env(profile, "FAL_QUEUE_BASE_URL").is_some()
        || !config.fal.base_url.is_empty()
    {
        return Some("fal".to_owned());
    }
    if media::profile_env(profile, "XAI_API_KEY").is_some() || !config.xai.base_url.is_empty() {
        return Some("xai".to_owned());
    }
    if media::profile_env(profile, "OPENROUTER_API_KEY").is_some()
        || !config.openrouter.base_url.is_empty()
    {
        return Some("openrouter".to_owned());
    }
    if media::profile_env(profile, "DEEPINFRA_API_KEY").is_some()
        || !config.deepinfra.base_url.is_empty()
    {
        return Some("deepinfra".to_owned());
    }
    None
}

fn configured_model(config: &VideoGenConfig, profile: &Path, provider: &str) -> String {
    let configured = match provider {
        "fal" => [config.model.trim(), config.fal.model.trim(), ""]
            .into_iter()
            .chain(std::iter::once(""))
            .find(|value| !value.is_empty())
            .unwrap_or("")
            .to_owned(),
        "xai" => {
            let value = if !config.xai.model.is_empty() {
                config.xai.model.trim()
            } else {
                config.model.trim()
            };
            value.to_owned()
        }
        "openrouter" => {
            let value = if !config.openrouter.model.is_empty() {
                config.openrouter.model.trim()
            } else {
                config.model.trim()
            };
            value.to_owned()
        }
        "deepinfra" => {
            let value = if !config.deepinfra.model.is_empty() {
                config.deepinfra.model.trim()
            } else {
                config.model.trim()
            };
            value.to_owned()
        }
        _ => config.model.trim().to_owned(),
    };
    if !configured.is_empty() {
        return configured;
    }
    match provider {
        "fal" => media::profile_env(profile, "FAL_VIDEO_MODEL")
            .unwrap_or_else(|| DEFAULT_FAL_MODEL.to_owned()),
        "xai" => "grok-imagine-video".to_owned(),
        "openrouter" => "minimax/hailuo-3-max".to_owned(),
        "deepinfra" => media::profile_env(profile, "DEEPINFRA_VIDEO_MODEL").unwrap_or_default(),
        _ => String::new(),
    }
}

const DEFAULT_FAL_MODEL: &str = "pixverse-v6";

#[derive(Clone)]
struct Family {
    id: &'static str,
    text_endpoint: Option<&'static str>,
    image_endpoint: Option<&'static str>,
    aspect_ratios: &'static [&'static str],
    resolutions: &'static [&'static str],
    durations: Option<(i64, i64)>,
    duration_enum: Option<&'static [i64]>,
    duration_int: bool,
    duration_suffix: &'static str,
    audio: bool,
    audio_param_key: &'static str,
    audio_always_on: bool,
    negative: bool,
    seed: bool,
    image_param_key: &'static str,
    image_drop_keys: &'static [&'static str],
}

impl Family {
    fn supports_image(&self) -> bool {
        self.image_endpoint.is_some()
    }
    fn supports_text(&self) -> bool {
        self.text_endpoint.is_some()
    }
}

fn family(id: &str) -> Option<Family> {
    let family = match id {
        "pixverse-v6" => Family {
            id: "pixverse-v6",
            text_endpoint: Some("fal-ai/pixverse/v6/text-to-video"),
            image_endpoint: Some("fal-ai/pixverse/v6/image-to-video"),
            aspect_ratios: &[],
            resolutions: &["360p", "540p", "720p", "1080p"],
            durations: Some((1, 15)),
            duration_enum: None,
            duration_int: false,
            duration_suffix: "",
            audio: true,
            audio_param_key: "generate_audio",
            audio_always_on: false,
            negative: true,
            seed: true,
            image_param_key: "image_url",
            image_drop_keys: &[],
        },
        "ltx-2.3" => Family {
            id: "ltx-2.3",
            text_endpoint: Some("fal-ai/ltx-2.3-22b/text-to-video"),
            image_endpoint: Some("fal-ai/ltx-2.3-22b/image-to-video"),
            aspect_ratios: &[],
            resolutions: &[],
            durations: None,
            duration_enum: None,
            duration_int: false,
            duration_suffix: "",
            audio: true,
            audio_param_key: "generate_audio",
            audio_always_on: false,
            negative: true,
            seed: true,
            image_param_key: "image_url",
            image_drop_keys: &[],
        },
        "ltx-2.5" => Family {
            id: "ltx-2.5",
            text_endpoint: Some("lightricks/ltx-2.5/text-to-video/fast"),
            image_endpoint: Some("lightricks/ltx-2.5/image-to-video/fast"),
            aspect_ratios: &["16:9", "9:16"],
            resolutions: &["720p", "1080p", "1440p", "2160p"],
            durations: Some((6, 20)),
            duration_enum: Some(&[6, 8, 10, 12, 14, 16, 18, 20]),
            duration_int: true,
            duration_suffix: "",
            audio: true,
            audio_param_key: "generate_audio",
            audio_always_on: false,
            negative: false,
            seed: false,
            image_param_key: "image_url",
            image_drop_keys: &[],
        },
        "seedance-2.0-mini" => Family {
            id: "seedance-2.0-mini",
            text_endpoint: Some("bytedance/seedance-2.0/mini/text-to-video"),
            image_endpoint: Some("bytedance/seedance-2.0/mini/image-to-video"),
            aspect_ratios: &["21:9", "16:9", "4:3", "1:1", "3:4", "9:16"],
            resolutions: &["480p", "720p"],
            durations: Some((4, 15)),
            duration_enum: None,
            duration_int: false,
            duration_suffix: "",
            audio: true,
            audio_param_key: "generate_audio",
            audio_always_on: false,
            negative: false,
            seed: false,
            image_param_key: "image_url",
            image_drop_keys: &[],
        },
        "veo3.1" => Family {
            id: "veo3.1",
            text_endpoint: Some("fal-ai/veo3.1"),
            image_endpoint: Some("fal-ai/veo3.1/image-to-video"),
            aspect_ratios: &["16:9", "9:16"],
            resolutions: &["720p", "1080p", "4k"],
            durations: Some((4, 8)),
            duration_enum: Some(&[4, 6, 8]),
            duration_int: false,
            duration_suffix: "s",
            audio: true,
            audio_param_key: "generate_audio",
            audio_always_on: false,
            negative: true,
            seed: true,
            image_param_key: "image_url",
            image_drop_keys: &[],
        },
        "seedance-2.0" => Family {
            id: "seedance-2.0",
            text_endpoint: Some("bytedance/seedance-2.0/text-to-video"),
            image_endpoint: Some("bytedance/seedance-2.0/image-to-video"),
            aspect_ratios: &["21:9", "16:9", "4:3", "1:1", "3:4", "9:16"],
            resolutions: &["480p", "720p", "1080p"],
            durations: Some((4, 15)),
            duration_enum: None,
            duration_int: false,
            duration_suffix: "",
            audio: true,
            audio_param_key: "generate_audio",
            audio_always_on: false,
            negative: false,
            seed: false,
            image_param_key: "image_url",
            image_drop_keys: &[],
        },
        "wan-3.0" => Family {
            id: "wan-3.0",
            text_endpoint: Some("alibaba/wan-3.0/text-to-video"),
            image_endpoint: Some("alibaba/wan-3.0/image-to-video"),
            aspect_ratios: &["16:9", "4:3", "1:1", "3:4", "9:16"],
            resolutions: &["480p", "720p", "1080p"],
            durations: Some((2, 30)),
            duration_enum: None,
            duration_int: true,
            duration_suffix: "",
            audio: true,
            audio_param_key: "audio",
            audio_always_on: false,
            negative: false,
            seed: true,
            image_param_key: "start_image_url",
            image_drop_keys: &[],
        },
        "kling-v3" => Family {
            id: "kling-v3",
            text_endpoint: Some("fal-ai/kling-video/v3/standard/text-to-video"),
            image_endpoint: Some("fal-ai/kling-video/v3/standard/image-to-video"),
            aspect_ratios: &["16:9", "9:16", "1:1"],
            resolutions: &[],
            durations: Some((3, 15)),
            duration_enum: None,
            duration_int: false,
            duration_suffix: "",
            audio: true,
            audio_param_key: "generate_audio",
            audio_always_on: false,
            negative: true,
            seed: false,
            image_param_key: "start_image_url",
            image_drop_keys: &["aspect_ratio"],
        },
        "minimax-h3-max" => Family {
            id: "minimax-h3-max",
            text_endpoint: Some("minimax/h3-max/text-to-video"),
            image_endpoint: Some("minimax/h3-max/image-to-video"),
            aspect_ratios: &["21:9", "16:9", "4:3", "1:1", "3:4", "9:16"],
            resolutions: &["480P", "768P"],
            durations: Some((5, 15)),
            duration_enum: None,
            duration_int: true,
            duration_suffix: "",
            audio: false,
            audio_param_key: "generate_audio",
            audio_always_on: true,
            negative: false,
            seed: true,
            image_param_key: "image_url",
            image_drop_keys: &["aspect_ratio"],
        },
        _ => return None,
    };
    Some(family)
}

fn resolve_family(configured: &str) -> (String, Family) {
    let trimmed = configured.trim();
    if let Some(found) = family(trimmed) {
        return (trimmed.to_owned(), found);
    }
    let lower = trimmed.to_ascii_lowercase();
    for id in [
        "pixverse-v6",
        "ltx-2.3",
        "ltx-2.5",
        "seedance-2.0-mini",
        "veo3.1",
        "seedance-2.0",
        "wan-3.0",
        "kling-v3",
        "minimax-h3-max",
    ] {
        let Some(candidate) = family(id) else {
            continue;
        };
        if [candidate.text_endpoint, candidate.image_endpoint]
            .into_iter()
            .flatten()
            .any(|endpoint| {
                endpoint == trimmed
                    || endpoint.starts_with(&format!("{trimmed}/"))
                    || endpoint.contains(&lower)
            })
        {
            return (id.to_owned(), candidate);
        }
    }
    (
        DEFAULT_FAL_MODEL.to_owned(),
        family(DEFAULT_FAL_MODEL).expect("default family"),
    )
}

fn clamp_duration(family: &Family, duration: Option<i64>) -> Option<i64> {
    let duration = duration?;
    let clamped = if let Some(values) = family.duration_enum {
        *values
            .iter()
            .min_by_key(|candidate| ((*candidate - duration).abs(), **candidate))
            .expect("non-empty duration enum")
    } else if let Some((min, max)) = family.durations {
        duration.clamp(min, max)
    } else {
        return None;
    };
    Some(clamped)
}

#[allow(clippy::too_many_arguments)]
fn build_family_payload(
    family: &Family,
    prompt: &str,
    image_url: Option<&str>,
    duration: Option<i64>,
    aspect_ratio: &str,
    resolution: &str,
    negative_prompt: Option<&str>,
    audio: Option<bool>,
    seed: Option<i64>,
) -> Value {
    let mut payload = Map::new();
    payload.insert("prompt".to_owned(), json!(prompt));
    if let Some(url) = image_url {
        payload.insert(family.image_param_key.to_owned(), json!(url));
    }
    if let Some(seed) = seed {
        payload.insert("seed".to_owned(), json!(seed));
    }
    if !family.aspect_ratios.is_empty() && family.aspect_ratios.contains(&aspect_ratio) {
        payload.insert("aspect_ratio".to_owned(), json!(aspect_ratio));
    }
    if !family.resolutions.is_empty() && family.resolutions.contains(&resolution) {
        payload.insert("resolution".to_owned(), json!(resolution));
    }
    if let Some(clamped) = clamp_duration(family, duration) {
        if family.duration_int {
            payload.insert("duration".to_owned(), json!(clamped));
        } else {
            payload.insert(
                "duration".to_owned(),
                json!(format!("{clamped}{}", family.duration_suffix)),
            );
        }
    }
    if family.audio
        && let Some(audio) = audio
    {
        payload.insert(family.audio_param_key.to_owned(), json!(audio));
    }
    if family.negative
        && let Some(negative) = negative_prompt
    {
        payload.insert("negative_prompt".to_owned(), json!(negative));
    }
    if image_url.is_some() {
        for key in family.image_drop_keys {
            payload.remove(*key);
        }
    }
    if family.id == "minimax-h3-max" {
        payload.insert("prompt_expansion_mode".to_owned(), json!("balanced"));
    }
    Value::Object(payload)
}

struct Capabilities {
    modalities: Vec<&'static str>,
    aspect_ratios: Vec<String>,
    resolutions: Vec<String>,
    min_duration: i64,
    max_duration: i64,
    supports_audio: bool,
    audio_always_on: bool,
    supports_negative_prompt: bool,
    supports_seed: bool,
    supports_upscale: bool,
    max_reference_images: usize,
}

fn capabilities_from_value(value: &Value) -> Capabilities {
    let strings = |key: &str, default: &[&str]| -> Vec<String> {
        value
            .get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .filter(|items| !items.is_empty())
            .unwrap_or_else(|| default.iter().map(|item| (*item).to_owned()).collect())
    };
    let modalities = value
        .get("modalities")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(|text| match text {
                    "image" => "image",
                    _ => "text",
                })
                .collect::<Vec<_>>()
        })
        .filter(|items| !items.is_empty())
        .unwrap_or_else(|| vec!["text"]);
    Capabilities {
        modalities,
        aspect_ratios: strings("aspect_ratios", &COMMON_ASPECT_RATIOS),
        resolutions: strings("resolutions", &COMMON_RESOLUTIONS),
        min_duration: value
            .get("min_duration")
            .and_then(Value::as_i64)
            .unwrap_or(1),
        max_duration: value
            .get("max_duration")
            .and_then(Value::as_i64)
            .unwrap_or(10),
        supports_audio: value
            .get("supports_audio")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        audio_always_on: value
            .get("audio_always_on")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        supports_negative_prompt: value
            .get("supports_negative_prompt")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        supports_seed: value
            .get("supports_seed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        supports_upscale: value
            .get("supports_upscale")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        max_reference_images: value
            .get("max_reference_images")
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize,
    }
}

fn capabilities(config: &VideoGenConfig, profile: &Path, provider: &str) -> Capabilities {
    if provider == "fal" {
        let model = configured_model(config, profile, "fal");
        let (_, family) = resolve_family(&model);
        let durations = family.durations.unwrap_or((1, 15));
        let mut modalities = Vec::new();
        if family.supports_text() {
            modalities.push("text");
        }
        if family.supports_image() {
            modalities.push("image");
        }
        return Capabilities {
            modalities,
            aspect_ratios: family
                .aspect_ratios
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            resolutions: family
                .resolutions
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            min_duration: durations.0,
            max_duration: durations.1,
            supports_audio: family.audio,
            audio_always_on: family.audio_always_on,
            supports_negative_prompt: family.negative,
            supports_seed: family.seed,
            supports_upscale: true,
            max_reference_images: 0,
        };
    }
    if provider == "xai" {
        return Capabilities {
            modalities: vec!["text", "image"],
            aspect_ratios: ["1:1", "16:9", "9:16", "4:3", "3:4", "3:2", "2:3"]
                .iter()
                .map(|value| (*value).to_owned())
                .collect(),
            resolutions: vec!["480p".to_owned(), "720p".to_owned()],
            min_duration: 1,
            max_duration: 15,
            supports_audio: false,
            audio_always_on: false,
            supports_negative_prompt: false,
            supports_seed: true,
            supports_upscale: false,
            max_reference_images: 7,
        };
    }
    if provider == "deepinfra" {
        return Capabilities {
            modalities: vec!["text", "image"],
            aspect_ratios: vec!["16:9".to_owned(), "9:16".to_owned(), "1:1".to_owned()],
            resolutions: vec!["480p".to_owned(), "720p".to_owned(), "1080p".to_owned()],
            min_duration: 1,
            max_duration: 10,
            supports_audio: false,
            audio_always_on: false,
            supports_negative_prompt: true,
            supports_seed: true,
            supports_upscale: false,
            max_reference_images: 0,
        };
    }
    Capabilities {
        modalities: vec!["text", "image"],
        aspect_ratios: COMMON_ASPECT_RATIOS
            .iter()
            .map(|value| (*value).to_owned())
            .collect(),
        resolutions: COMMON_RESOLUTIONS
            .iter()
            .map(|value| (*value).to_owned())
            .collect(),
        min_duration: 1,
        max_duration: 30,
        supports_audio: true,
        audio_always_on: false,
        supports_negative_prompt: false,
        supports_seed: true,
        supports_upscale: false,
        max_reference_images: 3,
    }
}

pub(crate) fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|parsed| {
        parsed.host_str().is_some_and(|host| {
            matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") || host.starts_with("127.")
        })
    })
}

pub(crate) fn http_client(
    connect_secs: u64,
    total: Duration,
) -> Result<reqwest::Client, (String, &'static str)> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(connect_secs.min(total.as_secs())))
        .timeout(total)
        .build()
        .map_err(|error| (error.to_string(), "api_error"))
}

pub(crate) async fn post_json(
    client: &reqwest::Client,
    url: &str,
    api_key: Option<&str>,
    body: &Value,
) -> Result<(reqwest::StatusCode, Vec<u8>), String> {
    let mut request = client
        .post(url)
        .header("x-idempotency-key", uuid::Uuid::new_v4().to_string())
        .json(body);
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.map_err(request_error)?;
    let status = response.status();
    let bytes = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await?;
    Ok((status, bytes))
}

pub(crate) async fn get_json(
    client: &reqwest::Client,
    url: &str,
    api_key: Option<&str>,
) -> Result<(reqwest::StatusCode, Vec<u8>), String> {
    let mut request = client.get(url);
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.map_err(request_error)?;
    let status = response.status();
    let bytes = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await?;
    Ok((status, bytes))
}

async fn openrouter_post(
    client: &reqwest::Client,
    url: &str,
    api_key: Option<&str>,
    body: &Value,
) -> Result<(reqwest::StatusCode, Vec<u8>, Option<String>), String> {
    let mut request = client
        .post(url)
        .header("HTTP-Referer", OPENROUTER_REFERER)
        .header("X-Title", OPENROUTER_TITLE)
        .header("x-idempotency-key", uuid::Uuid::new_v4().to_string())
        .json(body);
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.map_err(request_error)?;
    let status = response.status();
    let content_type = response_content_type(&response);
    let bytes = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await?;
    Ok((status, bytes, content_type))
}

async fn openrouter_get(
    client: &reqwest::Client,
    url: &str,
    api_key: Option<&str>,
    max_bytes: usize,
) -> Result<(reqwest::StatusCode, Vec<u8>, Option<String>), String> {
    let mut request = client
        .get(url)
        .header("HTTP-Referer", OPENROUTER_REFERER)
        .header("X-Title", OPENROUTER_TITLE);
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    let response = request.send().await.map_err(request_error)?;
    let status = response.status();
    let content_type = response_content_type(&response);
    let bytes = media::read_body_bounded(response, max_bytes).await?;
    Ok((status, bytes, content_type))
}

fn response_content_type(response: &reqwest::Response) -> Option<String> {
    response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .filter(|value| !value.is_empty())
}

fn request_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "request timed out".to_owned()
    } else {
        format!("{}", error.without_url())
    }
}

struct FalVideo {
    url: Option<String>,
}

#[allow(clippy::too_many_arguments)]
async fn fal_video_submit(
    base_url: &str,
    api_key: Option<&str>,
    endpoint: &str,
    payload: &Value,
    timeout: Duration,
    managed: bool,
    gateway: &dyn ManagedGateway,
) -> Result<FalVideo, String> {
    let client = reqwest::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|error| error.to_string())?;
    let endpoint = endpoint.trim_start_matches('/');
    let url = format!("{}/{}", base_url.trim_end_matches('/'), endpoint);
    let mut submitted = None;
    for attempt in 0..2 {
        let mut request = client
            .post(&url)
            .header("x-idempotency-key", uuid::Uuid::new_v4().to_string())
            .json(payload);
        if let Some(key) = api_key.filter(|key| !key.is_empty()) {
            request = request.header("Authorization", format!("Key {key}"));
        }
        let response = request.send().await.map_err(request_error)?;
        let status = response.status();
        let bytes = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await?;
        if status.as_u16() == 429 && attempt == 0 {
            let body_text = String::from_utf8_lossy(&bytes);
            if let Some(retry_after) = media_providers::retry_after_seconds(&body_text)
                && retry_after <= 30.0
            {
                if retry_after > 0.0 {
                    tokio::time::sleep(Duration::from_secs_f64(retry_after)).await;
                }
                continue;
            }
            if managed {
                return Err(gateway
                    .translate_fal_error("endpoint", endpoint, 429, &body_text, true)
                    .unwrap_or_else(|| {
                        media_providers::managed_fal_rate_limit_message(
                            "endpoint",
                            endpoint,
                            media_providers::retry_after_seconds(&body_text),
                        )
                    }));
            }
        }
        submitted = Some((status, bytes));
        break;
    }
    let Some((status, bytes)) = submitted else {
        return Err("FAL request failed after retry".to_owned());
    };
    if !status.is_success() {
        if managed {
            let body_text = String::from_utf8_lossy(&bytes);
            if let Some(translated) =
                gateway.translate_fal_error("endpoint", endpoint, status.as_u16(), &body_text, true)
            {
                return Err(translated);
            }
        }
        return Err(format!(
            "HTTP {}: {}",
            status.as_u16(),
            media::error_detail(&bytes)
        ));
    }
    let body: Value =
        serde_json::from_slice(&bytes).map_err(|_| "FAL response was not valid JSON".to_owned())?;
    if let Some(url) = video_url_from_result(&body) {
        return Ok(FalVideo { url: Some(url) });
    }
    let Some(request_id) = body.get("request_id").and_then(Value::as_str) else {
        return Err("FAL queue response did not include request_id".to_owned());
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
        let mut request = client.get(&status_url);
        if let Some(key) = api_key.filter(|key| !key.is_empty()) {
            request = request.header("Authorization", format!("Key {key}"));
        }
        let response = request.send().await.map_err(request_error)?;
        let status = response.status();
        let bytes = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(format!(
                "HTTP {}: {}",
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
        if let Some(url) = video_url_from_result(&status_body) {
            return Ok(FalVideo { url: Some(url) });
        }
        if matches!(state.as_str(), "COMPLETED" | "SUCCESS" | "OK" | "") {
            let mut request = client.get(&response_url);
            if let Some(key) = api_key.filter(|key| !key.is_empty()) {
                request = request.header("Authorization", format!("Key {key}"));
            }
            let response = request.send().await.map_err(request_error)?;
            let status = response.status();
            let bytes = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await?;
            if !status.is_success() {
                return Err(format!(
                    "HTTP {}: {}",
                    status.as_u16(),
                    media::error_detail(&bytes)
                ));
            }
            let result: Value = serde_json::from_slice(&bytes)
                .map_err(|_| "FAL response was not valid JSON".to_owned())?;
            let url = video_url_from_result(&result);
            return Ok(FalVideo { url });
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

fn video_url_from_result(body: &Value) -> Option<String> {
    let candidate = body.get("video").or_else(|| {
        body.get("response")
            .and_then(|response| response.get("video"))
    });
    match candidate? {
        Value::String(url) => Some(url.clone()),
        Value::Object(map) => map.get("url").and_then(Value::as_str).map(str::to_owned),
        _ => None,
    }
    .filter(|url| !url.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn family_payload_clamps_and_filters() {
        let (_, pix) = resolve_family("pixverse-v6");
        let payload = build_family_payload(
            &pix,
            "a dog",
            None,
            Some(99),
            "16:9",
            "1080p",
            Some("blurry"),
            Some(true),
            Some(42),
        );
        assert_eq!(payload["duration"], "15");
        assert_eq!(payload["resolution"], "1080p");
        assert_eq!(payload["generate_audio"], true);
        assert_eq!(payload["negative_prompt"], "blurry");
        assert_eq!(payload["seed"], 42);
        assert!(payload.get("aspect_ratio").is_none());

        let (_, veo) = resolve_family("veo3.1");
        let payload =
            build_family_payload(&veo, "x", None, Some(7), "16:9", "720p", None, None, None);
        assert_eq!(payload["duration"], "6s");
        assert_eq!(payload["aspect_ratio"], "16:9");

        let (_, wan) = resolve_family("wan-3.0");
        let payload = build_family_payload(
            &wan,
            "x",
            Some("https://example.com/a.png"),
            Some(5),
            "16:9",
            "720p",
            None,
            Some(true),
            None,
        );
        assert_eq!(payload["start_image_url"], "https://example.com/a.png");
        assert_eq!(payload["duration"], 5);
        assert_eq!(payload["audio"], true);
    }

    #[test]
    fn family_resolution_accepts_endpoint_paths_and_defaults() {
        assert_eq!(resolve_family("pixverse-v6").0, "pixverse-v6");
        assert_eq!(
            resolve_family("fal-ai/pixverse/v6/text-to-video").0,
            "pixverse-v6"
        );
        assert_eq!(resolve_family("unknown").0, DEFAULT_FAL_MODEL);
        assert!(resolve_family("ltx-2.5").1.supports_image());
    }

    #[test]
    fn openrouter_catalog_parsing_clamps_payload_and_falls_back() {
        let catalog = parse_openrouter_catalog(&json!({"data": [
            {
                "id": "test/video",
                "name": "Test",
                "supported_durations": [5, 7],
                "supported_resolutions": ["480p", "768p"],
                "supported_aspect_ratios": ["16:9", "1:1"],
                "supported_frame_images": ["first_frame"],
                "generate_audio": false,
                "seed": false
            },
            {"id": "edit/only", "supported_durations": []}
        ]}));
        assert_eq!(catalog.len(), 1);
        let entry = &catalog[0];
        assert_eq!(nearest_duration(6, &entry.supported_durations), 5);
        assert_eq!(nearest_duration(99, &entry.supported_durations), 7);
        assert_eq!(
            nearest_resolution("720p", &entry.supported_resolutions),
            "768p"
        );
        assert_eq!(
            nearest_resolution("1080p", &entry.supported_resolutions),
            "768p"
        );
        assert_eq!(
            nearest_aspect_ratio("4:3", &entry.supported_aspect_ratios),
            "1:1"
        );

        let payload = build_openrouter_payload(
            Some(entry),
            "test/video",
            "cat",
            Some("https://x/frame.png"),
            &["https://x/ref.png".to_owned()],
            Some(6),
            "16:9",
            "720p",
            Some(true),
            Some(42),
        );
        assert_eq!(payload["duration"], 5);
        assert_eq!(payload["resolution"], "768p");
        assert_eq!(payload["aspect_ratio"], "16:9");
        assert!(payload.get("generate_audio").is_none());
        assert!(payload.get("seed").is_none());

        // Unknown models pass requests through unclamped so new models work before cache refresh.
        let unknown = build_openrouter_payload(
            None,
            "new/model",
            "cat",
            None,
            &[],
            Some(12),
            "21:9",
            "1080p",
            Some(true),
            Some(7),
        );
        assert_eq!(unknown["duration"], 12);
        assert_eq!(unknown["resolution"], "1080p");
        assert_eq!(unknown["aspect_ratio"], "21:9");
        assert!(unknown.get("generate_audio").is_none());

        // Default-model fallback snapshot matches the upstream offline snapshot.
        let fallback = openrouter_fallback_catalog();
        let default_entry = openrouter_entry(&fallback, OPENROUTER_DEFAULT_MODEL).unwrap();
        let caps = openrouter_capabilities(Some(&default_entry));
        assert_eq!((caps.min_duration, caps.max_duration), (5, 15));
        assert!(!caps.supports_audio);
        assert!(!caps.supports_seed);
        assert_eq!(caps.max_reference_images, 3);
        let payload = build_openrouter_payload(
            Some(&default_entry),
            OPENROUTER_DEFAULT_MODEL,
            "cat",
            None,
            &[],
            Some(20),
            "16:9",
            "720p",
            Some(true),
            Some(1),
        );
        assert_eq!(payload["duration"], 15);
        assert_eq!(payload["resolution"], "768p");
        assert!(payload.get("generate_audio").is_none());
    }

    #[test]
    fn already_safe_endpoint_and_coercion_helpers() {
        assert_eq!(coerce_int(Some(&json!("8"))), Some(8));
        assert_eq!(coerce_int(Some(&json!(""))), None);
        assert_eq!(coerce_bool(Some(&json!("YES"))), Some(true));
        assert_eq!(coerce_bool(Some(&json!("maybe"))), None);
        assert!(is_loopback("http://127.0.0.1:9000"));
        assert!(!is_loopback("https://api.fal.ai"));
    }
}
