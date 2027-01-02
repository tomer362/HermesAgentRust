//! Provider registry seams, plugin discovery and managed-gateway routing for the media tools.
//!
//! Mirrors the plugin-driven provider registries in upstream `agent/image_gen_registry.py`,
//! `agent/video_gen_registry.py`, `agent/tts_registry.py` and `agent/transcription_registry.py`,
//! the `plugins/<category>/<name>/plugin.yaml` discovery used by `hermes tools`, and the
//! managed Nous Tool Gateway seams in `tools/managed_tool_gateway.py` /
//! `tools/fal_common.py` / `tools/image_generation_managed.py`.
//!
//! Native Rust has no in-process Python plugin execution; hosts and tests register
//! [`ImageGenProvider`], [`VideoGenProvider`], [`TtsProvider`] and [`SttProvider`] trait objects
//! into [`MediaProviderRegistry`], while [`discover_media_plugins`] reads the profile's plugin
//! manifests for availability and provider-not-registered diagnostics.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::media;
use crate::plugins;

pub const NOUS_MANAGED_PROVIDER: &str = "nous";

pub const BUILTIN_IMAGE_PROVIDERS: [&str; 7] = [
    "fal",
    "openai",
    "krea",
    "openrouter",
    "xai",
    "deepinfra",
    "meta-ai",
];
pub const BUILTIN_VIDEO_PROVIDERS: [&str; 3] = ["fal", "xai", "openrouter"];
pub const BUILTIN_TTS_PROVIDERS: [&str; 11] = [
    "edge",
    "elevenlabs",
    "openai",
    "minimax",
    "xai",
    "mistral",
    "gemini",
    "neutts",
    "kittentts",
    "piper",
    "deepinfra",
];
pub const BUILTIN_STT_PROVIDERS: [&str; 8] = [
    "local",
    "local_command",
    "groq",
    "openai",
    "mistral",
    "xai",
    "elevenlabs",
    "deepinfra",
];

pub const KREA_MODEL_IDS: [&str; 4] = [
    "krea-2-medium",
    "krea-2-medium-turbo",
    "krea-2-large",
    "krea-3",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProviderFailure {
    pub error: String,
    pub error_type: String,
}

impl ProviderFailure {
    pub fn new(error: impl Into<String>, error_type: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            error_type: error_type.into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageGenRequest {
    pub prompt: String,
    pub aspect_ratio: String,
    pub model: Option<String>,
    pub image_url: Option<String>,
    pub reference_image_urls: Option<Vec<String>>,
    pub upscale: Option<bool>,
    pub controls: Option<serde_json::Map<String, Value>>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoGenRequest {
    pub prompt: String,
    pub model: Option<String>,
    pub image_url: Option<String>,
    pub reference_image_urls: Option<Vec<String>>,
    pub duration: Option<i64>,
    pub aspect_ratio: String,
    pub resolution: String,
    pub negative_prompt: Option<String>,
    pub audio: Option<bool>,
    pub seed: Option<i64>,
    pub upscale: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TtsRequest {
    pub text: String,
    pub output_path: PathBuf,
    pub voice: Option<String>,
    pub model: Option<String>,
    pub speed: Option<f64>,
    pub format: String,
    pub instructions: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SttRequest {
    pub file_path: String,
    pub model: Option<String>,
    pub language: Option<String>,
    pub prompt: Option<String>,
}

#[async_trait]
pub trait ImageGenProvider: Send + Sync {
    fn name(&self) -> &str;
    fn display_name(&self) -> &str {
        self.name()
    }
    fn is_available(&self) -> bool {
        true
    }
    fn capabilities(&self) -> Value {
        json!({"modalities": ["text"], "max_reference_images": 0})
    }
    fn list_models(&self) -> Vec<Value> {
        Vec::new()
    }
    fn default_model(&self) -> Option<String> {
        self.list_models()
            .first()
            .and_then(|row| row.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    }
    async fn generate(&self, request: ImageGenRequest) -> Result<Value, ProviderFailure>;
}

#[async_trait]
pub trait VideoGenProvider: Send + Sync {
    fn name(&self) -> &str;
    fn display_name(&self) -> &str {
        self.name()
    }
    fn is_available(&self) -> bool {
        true
    }
    fn capabilities(&self) -> Value {
        json!({
            "modalities": ["text"],
            "aspect_ratios": ["16:9", "9:16", "1:1"],
            "resolutions": ["480p", "720p", "1080p"],
            "max_duration": 10,
            "min_duration": 1
        })
    }
    fn list_models(&self) -> Vec<Value> {
        Vec::new()
    }
    fn default_model(&self) -> Option<String> {
        self.list_models()
            .first()
            .and_then(|row| row.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    }
    async fn generate(&self, request: VideoGenRequest) -> Result<Value, ProviderFailure>;
}

#[async_trait]
pub trait TtsProvider: Send + Sync {
    fn name(&self) -> &str;
    fn display_name(&self) -> &str {
        self.name()
    }
    fn is_available(&self) -> bool {
        true
    }
    fn voice_compatible(&self) -> bool {
        false
    }
    fn list_voices(&self) -> Vec<Value> {
        Vec::new()
    }
    fn default_voice(&self) -> Option<String> {
        self.list_voices()
            .first()
            .and_then(|row| row.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
    }
    /// Synthesize `request.text` into `request.output_path` (or a path it returns) and return the
    /// written path. Providers raise/return `Err` on failure; the tool builds the error envelope.
    async fn synthesize(&self, request: TtsRequest) -> Result<String, String>;
    /// Whether this provider opted into raw int16 little-endian mono PCM streaming
    /// (`agent/tts_provider.py::streams_pcm`). Read per resolve so state can change live.
    fn streams_pcm(&self) -> bool {
        false
    }
    /// Sample rate (Hz) for [`TtsProvider::stream_pcm`]; must be a finite number >= 1 when
    /// `streams_pcm` is true or the provider falls back to per-sentence `synthesize`.
    fn stream_sample_rate(&self) -> Option<u32> {
        None
    }
    /// Stream raw PCM chunks for `request.text` (`format` is `"pcm"`). The caller caps total
    /// bytes at the shared per-sentence cap. Default matches the upstream ABC error.
    async fn stream_pcm(&self, _request: TtsRequest) -> Result<Vec<Vec<u8>>, String> {
        Err(format!(
            "TTS provider {} does not implement streaming synthesis. Use synthesize() instead, or implement stream() if your backend supports it.",
            self.name()
        ))
    }
}

#[async_trait]
pub trait SttProvider: Send + Sync {
    fn name(&self) -> &str;
    fn display_name(&self) -> &str {
        self.name()
    }
    fn is_available(&self) -> bool {
        true
    }
    async fn transcribe(&self, request: SttRequest) -> Result<String, String>;
}

#[derive(Default)]
pub struct MediaProviderRegistry {
    image: RwLock<BTreeMap<String, Arc<dyn ImageGenProvider>>>,
    video: RwLock<BTreeMap<String, Arc<dyn VideoGenProvider>>>,
    tts: RwLock<BTreeMap<String, Arc<dyn TtsProvider>>>,
    stt: RwLock<BTreeMap<String, Arc<dyn SttProvider>>>,
}

fn provider_key(name: &str, label: &str) -> Result<String, String> {
    let key = name.trim().to_ascii_lowercase();
    if key.is_empty() {
        return Err(format!("{label} provider name must be a non-empty string"));
    }
    Ok(key)
}

fn check_builtin_collision(key: &str, label: &str, builtins: &[&str]) -> Result<(), String> {
    if builtins.contains(&key) {
        return Err(format!(
            "{label} provider '{key}' shadows a built-in name; registration ignored. Built-in {label} providers always win — pick a different name."
        ));
    }
    Ok(())
}

impl MediaProviderRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_image_provider(
        &self,
        provider: Arc<dyn ImageGenProvider>,
    ) -> Result<(), String> {
        let key = provider_key(provider.name(), "Image gen")?;
        check_builtin_collision(&key, "image gen", &BUILTIN_IMAGE_PROVIDERS)?;
        self.image
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, provider);
        Ok(())
    }

    pub fn register_video_provider(
        &self,
        provider: Arc<dyn VideoGenProvider>,
    ) -> Result<(), String> {
        let key = provider_key(provider.name(), "Video gen")?;
        check_builtin_collision(&key, "video gen", &BUILTIN_VIDEO_PROVIDERS)?;
        self.video
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, provider);
        Ok(())
    }

    pub fn register_tts_provider(&self, provider: Arc<dyn TtsProvider>) -> Result<(), String> {
        let key = provider_key(provider.name(), "TTS")?;
        check_builtin_collision(&key, "TTS", &BUILTIN_TTS_PROVIDERS)?;
        self.tts
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, provider);
        Ok(())
    }

    pub fn register_stt_provider(&self, provider: Arc<dyn SttProvider>) -> Result<(), String> {
        let key = provider_key(provider.name(), "Transcription")?;
        check_builtin_collision(&key, "STT", &BUILTIN_STT_PROVIDERS)?;
        self.stt
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, provider);
        Ok(())
    }

    pub fn image(&self, name: &str) -> Option<Arc<dyn ImageGenProvider>> {
        let key = name.trim().to_ascii_lowercase();
        self.image.read().ok()?.get(&key).cloned()
    }

    pub fn video(&self, name: &str) -> Option<Arc<dyn VideoGenProvider>> {
        let key = name.trim().to_ascii_lowercase();
        self.video.read().ok()?.get(&key).cloned()
    }

    pub fn tts(&self, name: &str) -> Option<Arc<dyn TtsProvider>> {
        let key = name.trim().to_ascii_lowercase();
        self.tts.read().ok()?.get(&key).cloned()
    }

    pub fn stt(&self, name: &str) -> Option<Arc<dyn SttProvider>> {
        let key = name.trim().to_ascii_lowercase();
        self.stt.read().ok()?.get(&key).cloned()
    }

    pub fn image_names(&self) -> Vec<String> {
        self.image
            .read()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn video_names(&self) -> Vec<String> {
        self.video
            .read()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn tts_names(&self) -> Vec<String> {
        self.tts
            .read()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn stt_names(&self) -> Vec<String> {
        self.stt
            .read()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    }
}

// ---------------------------------------------------------------------------
// Plugin manifest discovery for media provider categories
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaPluginKind {
    ImageGen,
    VideoGen,
    Tts,
    Stt,
}

impl MediaPluginKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ImageGen => "image_gen",
            Self::VideoGen => "video_gen",
            Self::Tts => "tts",
            Self::Stt => "stt",
        }
    }

    pub fn from_key_prefix(prefix: &str) -> Option<Self> {
        match prefix {
            "image_gen" => Some(Self::ImageGen),
            "video_gen" => Some(Self::VideoGen),
            "tts" => Some(Self::Tts),
            "stt" => Some(Self::Stt),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredMediaPlugin {
    pub kind: MediaPluginKind,
    pub name: String,
    pub key: String,
    pub version: String,
    pub description: String,
    pub requires_env: Vec<String>,
    pub enabled: bool,
    pub dir: PathBuf,
}

/// Discover `plugins/<image_gen|video_gen|tts|stt>/<name>/plugin.yaml` manifests under the
/// profile, with `plugins.enabled` / `plugins.disabled` selection applied.
pub fn discover_media_plugins(profile: &Path) -> Vec<DiscoveredMediaPlugin> {
    let (manifests, _) = plugins::discover_plugins(profile);
    let config = hermes_config::document::parse_document(&media::config_source(profile))
        .unwrap_or_else(|_| json!({}));
    let (enabled_set, disabled_set) = plugins::enabled_selection(&config);
    manifests
        .into_iter()
        .filter_map(|manifest| {
            let prefix = manifest.key.split('/').next().unwrap_or("");
            let kind = MediaPluginKind::from_key_prefix(prefix)?;
            let enabled = plugins::is_enabled(&manifest, &enabled_set, &disabled_set);
            Some(DiscoveredMediaPlugin {
                kind,
                name: manifest.name.clone(),
                key: manifest.key.clone(),
                version: manifest.version.clone(),
                description: manifest.description.clone(),
                requires_env: manifest.requires_env.clone(),
                enabled,
                dir: manifest.dir.clone(),
            })
        })
        .collect()
}

/// True when an enabled plugin manifest for `kind` names `provider` (by manifest name or leaf).
pub fn enabled_media_plugin(profile: &Path, kind: MediaPluginKind, provider: &str) -> bool {
    let key = provider.trim().to_ascii_lowercase();
    if key.is_empty() {
        return false;
    }
    discover_media_plugins(profile).into_iter().any(|plugin| {
        if plugin.kind != kind || !plugin.enabled {
            return false;
        }
        let leaf = plugin.key.rsplit('/').next().unwrap_or("");
        plugin.name.eq_ignore_ascii_case(&key)
            || leaf.eq_ignore_ascii_case(&key)
            || plugin.key.eq_ignore_ascii_case(&key)
    })
}

// ---------------------------------------------------------------------------
// Managed Nous Tool Gateway seam
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManagedRoute {
    pub vendor: String,
    pub gateway_origin: String,
    pub user_token: String,
}

impl ManagedRoute {
    /// `{gateway_origin}/v1` for the OpenAI-audio gateway proxy routes.
    pub fn v1_origin(&self) -> String {
        format!("{}/v1", self.gateway_origin.trim_end_matches('/'))
    }
}

/// Injectable managed tool gateway resolver and error translator.
pub trait ManagedGateway: Send + Sync {
    fn resolve(&self, vendor: &str, profile: &Path) -> Option<ManagedRoute>;

    fn translate_error(&self, vendor: &str, status: u16, body: &str) -> Option<String> {
        default_translate_managed_error(vendor, status, body)
    }

    /// FAL-specific translation with endpoint/model context and image/video wording.
    fn translate_fal_error(
        &self,
        what: &str,
        name: &str,
        status: u16,
        body: &str,
        video: bool,
    ) -> Option<String> {
        managed_fal_http_error(what, name, status, body, video)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoManagedGateway;

impl ManagedGateway for NoManagedGateway {
    fn resolve(&self, _vendor: &str, _profile: &Path) -> Option<ManagedRoute> {
        None
    }
}

/// Environment-driven gateway resolver: `TOOL_GATEWAY_USER_TOKEN` plus
/// `<VENDOR>_GATEWAY_URL` / `TOOL_GATEWAY_DOMAIN` / `TOOL_GATEWAY_SCHEME` from the profile
/// environment (mirrors `build_vendor_gateway_url` / `resolve_managed_tool_gateway`).
#[derive(Clone, Copy, Debug, Default)]
pub struct EnvManagedGateway;

impl ManagedGateway for EnvManagedGateway {
    fn resolve(&self, vendor: &str, profile: &Path) -> Option<ManagedRoute> {
        let vendor = vendor.trim().to_ascii_lowercase();
        if vendor.is_empty() {
            return None;
        }
        let token = media::profile_env(profile, "TOOL_GATEWAY_USER_TOKEN")?;
        let explicit_env = format!(
            "{}_GATEWAY_URL",
            vendor.to_ascii_uppercase().replace('-', "_")
        );
        let gateway_origin = if let Some(explicit) = media::profile_env(profile, &explicit_env) {
            explicit.trim_end_matches('/').to_owned()
        } else {
            let scheme = media::profile_env(profile, "TOOL_GATEWAY_SCHEME")
                .map(|value| value.to_ascii_lowercase())
                .unwrap_or_else(|| "https".to_owned());
            if !matches!(scheme.as_str(), "http" | "https") {
                return None;
            }
            let domain = media::profile_env(profile, "TOOL_GATEWAY_DOMAIN")
                .map(|value| value.trim_matches('/').to_owned())
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "nousresearch.com".to_owned());
            format!("{scheme}://{vendor}-gateway.{domain}")
        };
        if gateway_origin.is_empty() {
            return None;
        }
        Some(ManagedRoute {
            vendor,
            gateway_origin,
            user_token: token,
        })
    }
}

/// Uniform honest-error contract for a selected-but-broken provider.
pub fn selection_error(section: &str, selection: &str, failure: &str) -> String {
    format!(
        "{section} is configured to use {selection} (set via hermes tools), but {failure}. Run 'hermes tools' to change it."
    )
}

/// Resolve the FAL queue route for the stored selection: `nous` → managed only; another
/// selection → direct only; unconfigured → direct when a key exists, else managed if available.
pub fn resolve_fal_gateway(
    profile: &Path,
    section: &str,
    selection: Option<&str>,
    gateway: &dyn ManagedGateway,
    direct_key_present: bool,
) -> Result<Option<ManagedRoute>, String> {
    match selection {
        Some(NOUS_MANAGED_PROVIDER) => {
            gateway
                .resolve("fal-queue", profile)
                .map(Some)
                .ok_or_else(|| {
                    selection_error(
                        section,
                        NOUS_MANAGED_PROVIDER,
                        "the Nous Tool Gateway is not available (not entitled or unreachable)",
                    )
                })
        }
        Some(_) => Ok(None),
        None => {
            if direct_key_present {
                Ok(None)
            } else {
                Ok(gateway.resolve("fal-queue", profile))
            }
        }
    }
}

/// Resolve the Krea image gateway under the stored `image_gen` selection. Mirrors upstream
/// `plugins/image_gen/krea._resolve_managed_krea_gateway`: `nous` (or legacy `use_gateway`)
/// routes managed-only; another vendor selection pins direct; unset uses a direct key when
/// present, else the managed gateway when available (missing gateway returns `None`, leaving
/// the caller's actionable auth error).
pub fn resolve_krea_gateway(
    profile: &Path,
    section: &str,
    selection: Option<&str>,
    gateway: &dyn ManagedGateway,
    direct_key_present: bool,
) -> Result<Option<ManagedRoute>, String> {
    match selection {
        Some(NOUS_MANAGED_PROVIDER) => {
            gateway.resolve("krea", profile).map(Some).ok_or_else(|| {
                selection_error(
                    section,
                    NOUS_MANAGED_PROVIDER,
                    "the Nous Tool Gateway is not available (not entitled or unreachable)",
                )
            })
        }
        Some(_) => Ok(None),
        None => {
            if direct_key_present {
                Ok(None)
            } else {
                Ok(gateway.resolve("krea", profile))
            }
        }
    }
}

/// Resolve the managed OpenAI-audio route only for the explicit `nous` selection.
pub fn resolve_openai_audio_gateway(
    profile: &Path,
    section: &str,
    selection: Option<&str>,
    gateway: &dyn ManagedGateway,
) -> Result<Option<ManagedRoute>, String> {
    if selection != Some(NOUS_MANAGED_PROVIDER) {
        return Ok(None);
    }
    gateway
        .resolve("openai-audio", profile)
        .map(Some)
        .ok_or_else(|| {
            selection_error(
                section,
                NOUS_MANAGED_PROVIDER,
                "the Nous Tool Gateway is not available (not entitled or unreachable)",
            )
        })
}

/// Parse a managed FAL `BILLING_ERROR` response body into the upstream human-readable tail.
pub fn managed_fal_billing_error(body: &str, what: &str) -> Option<String> {
    let payload: Value = serde_json::from_str(body).ok()?;
    let error = payload.get("error")?;
    if error.get("code").and_then(Value::as_str) != Some("BILLING_ERROR") {
        return None;
    }
    let details = error.get("details").and_then(Value::as_object);
    let upstream = details
        .and_then(|details| details.get("upstreamPayload"))
        .and_then(Value::as_object);
    let code = upstream
        .and_then(|upstream| upstream.get("code"))
        .and_then(Value::as_str)
        .or_else(|| {
            details
                .and_then(|details| details.get("chargeIntentErrorCode"))
                .and_then(Value::as_str)
        })
        .unwrap_or("billing_error");
    let detail = upstream
        .and_then(|upstream| upstream.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("Nous Portal rejected the charge authorization");
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .filter(|message| !message.trim().is_empty())
        .unwrap_or("Charge authorization failed");
    Some(format!(
        "{message} (BILLING_ERROR; {code}: {detail}). This is a Nous Portal billing configuration issue, not a missing local API key. The managed route cannot run this {what} until Nous enables its billing meter; a direct FAL_KEY is an optional bypass."
    ))
}

/// Managed OpenAI-audio gateway 429 retry cap (mirrors the managed FAL rate-limit safety cap).
pub const MANAGED_AUDIO_RATE_LIMIT_RETRY_CAP_SECONDS: f64 = 30.0;

/// Parse a managed-audio rate-limit delay from a `Retry-After` header or a JSON body carrying
/// `error.retryAfter`, `retry_after`, `retryAfter` or `retry_after_ms`. Returns `None` when the
/// status carries no usable delay or when the requested wait exceeds the 30s retry cap.
pub fn managed_audio_retry_delay(retry_after_header: Option<&str>, body: &str) -> Option<Duration> {
    let header_value = retry_after_header
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<f64>().ok());
    let body_value = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|payload| {
            let numeric = |value: &Value| {
                value.as_f64().or_else(|| {
                    value
                        .as_str()
                        .and_then(|text| text.trim().parse::<f64>().ok())
                })
            };
            numeric(
                payload
                    .pointer("/error/retryAfter")
                    .or_else(|| payload.get("retryAfter"))
                    .or_else(|| payload.get("retry_after"))?,
            )
            .or_else(|| {
                payload
                    .get("retry_after_ms")
                    .and_then(numeric)
                    .map(|millis| millis / 1000.0)
            })
        });
    let seconds = header_value.or(body_value)?;
    if seconds.is_finite() && (0.0..=MANAGED_AUDIO_RATE_LIMIT_RETRY_CAP_SECONDS).contains(&seconds)
    {
        Some(Duration::from_secs_f64(seconds))
    } else {
        None
    }
}

pub fn retry_after_seconds(body: &str) -> Option<f64> {
    let payload: Value = serde_json::from_str(body).ok()?;
    payload
        .pointer("/error/retryAfter")
        .and_then(Value::as_f64)
        .or_else(|| {
            payload
                .pointer("/error/retryAfter")
                .and_then(Value::as_str)
                .and_then(|text| text.trim().parse::<f64>().ok())
        })
        .filter(|value| value.is_finite() && *value >= 0.0)
}

pub fn managed_fal_rate_limit_message(what: &str, name: &str, retry_after: Option<f64>) -> String {
    let hint = match retry_after {
        Some(seconds) => format!("retry after {seconds}s"),
        None => "no Retry-After given".to_owned(),
    };
    format!(
        "Nous Subscription gateway rate-limited {what} '{name}' (HTTP 429; {hint}). The model is enabled — retry later instead of switching models or setting FAL_KEY."
    )
}

/// Translate a managed FAL gateway HTTP error to upstream's remediation messages.
pub fn managed_fal_http_error(
    what: &str,
    name: &str,
    status: u16,
    body: &str,
    video: bool,
) -> Option<String> {
    if !(400..500).contains(&status) {
        return None;
    }
    if let Some(billing) = managed_fal_billing_error(body, what) {
        return Some(format!(
            "Nous Subscription gateway rejected {what} '{name}' (HTTP {status}): {billing}"
        ));
    }
    if status == 429 {
        return Some(managed_fal_rate_limit_message(
            what,
            name,
            retry_after_seconds(body),
        ));
    }
    let surface = if video {
        "Pick a different model via `hermes tools` → Video Generation."
    } else {
        "Pick a different model via `hermes tools` → Image Generation."
    };
    let mut message = format!(
        "Nous Subscription gateway rejected {what} '{name}' (HTTP {status}). This model may not yet be enabled on the Nous Portal's FAL proxy. Either:\n  • Set FAL_KEY in your environment to use FAL.ai directly, or\n  • {surface}"
    );
    if matches!(status, 401..=403) {
        message.push_str(
            "\n\nNous Tool Gateway is unavailable. Run `hermes model` to refresh your Nous Portal login and billing status.",
        );
    }
    Some(message)
}

/// Default gateway error translation for all managed vendors.
pub fn default_translate_managed_error(vendor: &str, status: u16, body: &str) -> Option<String> {
    let detail = media::error_detail(body.as_bytes());
    match vendor {
        "fal-queue" => managed_fal_http_error("model", "request", status, body, false),
        "krea" => {
            if let Some(billing) = managed_fal_billing_error(body, "model") {
                return Some(format!(
                    "Nous Subscription Krea gateway rejected the model (HTTP {status}): {billing}"
                ));
            }
            match status {
                402 => Some(
                    "Insufficient credits or payment required on the Nous Tool Gateway. Please top up your Nous Portal account and try again."
                        .to_owned(),
                ),
                429 => Some(
                    "Nous Subscription gateway rate-limited the request (HTTP 429). Retry later instead of switching providers."
                        .to_owned(),
                ),
                401 | 403 => Some(
                    "Nous Tool Gateway authorization failed. Run `hermes model` to refresh your Nous Portal login and billing status."
                        .to_owned(),
                ),
                _ => None,
            }
        }
        "openai-audio" => match status {
            402 => Some(
                "Insufficient credits or payment required on the Nous Tool Gateway. Please top up your Nous Portal account and try again."
                    .to_owned(),
            ),
            429 => Some(
                "Nous Subscription gateway rate-limited the audio request (HTTP 429). Retry later instead of switching providers."
                    .to_owned(),
            ),
            401 | 403 => Some(
                "Nous Tool Gateway authorization failed. Run `hermes model` to refresh your Nous Portal login and billing status."
                    .to_owned(),
            ),
            413 => Some(format!(
                "The audio request was too large for the managed gateway (HTTP 413): {detail}"
            )),
            _ => None,
        },
        _ => None,
    }
}

/// Gateway-aware HTTP error text: use the gateway's translation when present, else the plain
/// vendor error detail.
pub fn gateway_error_text(
    gateway: &dyn ManagedGateway,
    vendor: &str,
    status: u16,
    body: &[u8],
) -> String {
    let body_text = String::from_utf8_lossy(body);
    gateway
        .translate_error(vendor, status, &body_text)
        .unwrap_or_else(|| format!("HTTP {status}: {}", media::error_detail(body)))
}

/// Managed image gateway backend for the stored `image_gen.model` (upstream
/// `managed_backend_for_model`).
pub fn managed_image_backend_for_model(
    model_id: Option<&str>,
    is_fal_model: impl Fn(&str) -> bool,
) -> &'static str {
    let candidate = model_id.map(str::trim).unwrap_or("");
    if candidate.is_empty() || is_fal_model(candidate) {
        return "fal";
    }
    if KREA_MODEL_IDS.contains(&candidate) {
        return "krea";
    }
    "portal"
}

/// Gateway a request dispatches to under the stored `image_gen.provider` / `image_gen.model`
/// (upstream `managed_route`). `None` means a direct/BYO provider owns the request.
pub fn managed_image_route(
    provider: Option<&str>,
    model_id: Option<&str>,
    is_fal_model: impl Fn(&str) -> bool,
) -> Option<&'static str> {
    let provider = provider.map(str::trim).filter(|value| !value.is_empty());
    if let Some(provider) = provider
        && !provider.eq_ignore_ascii_case(NOUS_MANAGED_PROVIDER)
    {
        return None;
    }
    let backend = managed_image_backend_for_model(model_id, is_fal_model);
    if backend == "portal" && provider.is_none() {
        return Some("fal");
    }
    Some(backend)
}

/// Normalize the configured provider selection, including legacy `use_gateway: true`.
pub fn selection_name(provider: &str, use_gateway: bool) -> Option<String> {
    if use_gateway {
        return Some(NOUS_MANAGED_PROVIDER.to_owned());
    }
    let value = provider.trim().to_ascii_lowercase();
    (!value.is_empty()).then_some(value)
}

/// Declared creative controls from an image provider's `capabilities()`.
pub fn declared_controls(
    provider: &dyn ImageGenProvider,
    controls: Option<&Value>,
) -> Option<Value> {
    let controls = controls?.as_object()?;
    let capabilities = provider.capabilities();
    let declared = capabilities
        .get("creative_controls")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    let mut filtered = serde_json::Map::new();
    for (name, value) in controls {
        if declared.contains(&name.as_str()) {
            filtered.insert(name.clone(), value.clone());
        }
    }
    (!filtered.is_empty()).then_some(Value::Object(filtered))
}

/// Maximum inline image chars declared by a video provider's capabilities.
pub fn video_inline_budget(provider: &dyn VideoGenProvider) -> Option<usize> {
    provider
        .capabilities()
        .get("max_inline_image_chars")
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .filter(|value| *value > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct FakeImage {
        name: String,
    }

    #[async_trait]
    impl ImageGenProvider for FakeImage {
        fn name(&self) -> &str {
            &self.name
        }

        fn capabilities(&self) -> Value {
            json!({"modalities": ["text", "image"], "creative_controls": ["intensity"]})
        }

        async fn generate(&self, request: ImageGenRequest) -> Result<Value, ProviderFailure> {
            Ok(json!({
                "success": true,
                "image": format!("fake://{}", request.prompt),
                "provider": self.name,
                "model": request.model.clone().unwrap_or_default()
            }))
        }
    }

    #[tokio::test]
    async fn registry_registers_lists_looks_up_and_rejects_invalid_names() {
        let registry = MediaProviderRegistry::new();
        registry
            .register_image_provider(Arc::new(FakeImage {
                name: "zeta".to_owned(),
            }))
            .unwrap();
        registry
            .register_image_provider(Arc::new(FakeImage {
                name: "Alpha".to_owned(),
            }))
            .unwrap();
        assert_eq!(registry.image_names(), vec!["alpha", "zeta"]);
        assert!(registry.image("ALPHA").is_some());
        assert!(registry.image("missing").is_none());
        let empty = registry.register_image_provider(Arc::new(FakeImage {
            name: "  ".to_owned(),
        }));
        assert!(empty.unwrap_err().contains("non-empty"));
        // Built-in names cannot be shadowed through the registry seam.
        assert!(
            registry
                .register_image_provider(Arc::new(FakeImage {
                    name: "fal".to_owned(),
                }))
                .is_err()
        );
    }

    #[test]
    fn builtin_tts_and_stt_registration_is_ignored() {
        struct FakeTts;
        #[async_trait]
        impl TtsProvider for FakeTts {
            fn name(&self) -> &str {
                "openai"
            }
            async fn synthesize(&self, _request: TtsRequest) -> Result<String, String> {
                Ok(String::new())
            }
        }
        let registry = MediaProviderRegistry::new();
        let error = registry
            .register_tts_provider(Arc::new(FakeTts))
            .unwrap_err();
        assert!(error.contains("shadows a built-in"), "{error}");
        assert!(registry.tts("openai").is_none());
    }

    #[test]
    fn managed_image_route_matches_upstream_gateway_routing() {
        let is_fal = |id: &str| id == "fal-ai/flux-2/klein/9b";
        assert_eq!(
            managed_image_route(Some("nous"), Some("fal-ai/flux-2/klein/9b"), is_fal),
            Some("fal")
        );
        assert_eq!(
            managed_image_route(Some("nous"), Some("krea-3"), is_fal),
            Some("krea")
        );
        assert_eq!(
            managed_image_route(Some("nous"), Some("vendor/portal-image"), is_fal),
            Some("portal")
        );
        // Unset provider keeps Portal models on the in-tree FAL path.
        assert_eq!(
            managed_image_route(None, Some("vendor/portal-image"), is_fal),
            Some("fal")
        );
        // Direct provider owns every model.
        assert_eq!(
            managed_image_route(Some("openai"), Some("krea-3"), is_fal),
            None
        );
        assert_eq!(selection_name("nous", false).as_deref(), Some("nous"));
        assert_eq!(selection_name("openai", true).as_deref(), Some("nous"));
    }

    #[test]
    fn fal_gateway_billing_and_4xx_translation_matches_upstream_copy() {
        let body = r#"{
            "error": {
                "code": "BILLING_ERROR",
                "message": "Charge authorization failed",
                "details": {
                    "upstreamPayload": {
                        "code": "unsupported_pricing_meter",
                        "error": "Unsupported resolver usage meter"
                    }
                }
            }
        }"#;
        let billing = managed_fal_billing_error(body, "model").unwrap();
        assert!(billing.contains("Charge authorization failed"));
        assert!(billing.contains("BILLING_ERROR"));
        assert!(billing.contains("unsupported_pricing_meter"));
        let translated =
            managed_fal_http_error("model", "fal-ai/nano-banana-pro", 409, body, false).unwrap();
        assert!(translated.contains("fal-ai/nano-banana-pro"));
        assert!(translated.contains("409"));
        assert!(!translated.contains("may not yet be enabled"));

        let forbidden =
            managed_fal_http_error("model", "fal-ai/nano-banana-pro", 403, "{}", false).unwrap();
        assert!(forbidden.contains("FAL_KEY"));
        assert!(forbidden.contains("hermes tools"));
        assert!(forbidden.contains("Nous Tool Gateway is unavailable"));

        let rate = managed_fal_http_error(
            "model",
            "fal-ai/gpt-image-2",
            429,
            r#"{"error":{"code":"RATE_LIMIT_EXCEEDED","retryAfter":120}}"#,
            false,
        )
        .unwrap();
        assert!(rate.contains("120"));
        assert!(rate.contains("rate-limited"));
        assert!(!rate.contains("may not yet be enabled"));
        assert_eq!(
            retry_after_seconds(r#"{"error":{"retryAfter":0}}"#),
            Some(0.0)
        );
        assert!(managed_fal_http_error("model", "x", 500, "{}", false).is_none());
    }

    #[test]
    fn krea_gateway_selection_is_strict_for_nous_and_auto_for_unset() {
        struct FakeGateway;
        impl ManagedGateway for FakeGateway {
            fn resolve(&self, vendor: &str, _profile: &Path) -> Option<ManagedRoute> {
                (vendor == "krea").then(|| ManagedRoute {
                    vendor: "krea".to_owned(),
                    gateway_origin: "http://127.0.0.1:4010".to_owned(),
                    user_token: "nous-token".to_owned(),
                })
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let gateway = FakeGateway;
        assert!(
            resolve_krea_gateway(profile, "image_gen", Some("nous"), &gateway, true)
                .unwrap()
                .is_some()
        );
        assert!(
            resolve_krea_gateway(profile, "image_gen", Some("krea"), &gateway, false)
                .unwrap()
                .is_none()
        );
        assert!(
            resolve_krea_gateway(profile, "image_gen", None, &gateway, true)
                .unwrap()
                .is_none()
        );
        assert!(
            resolve_krea_gateway(profile, "image_gen", None, &gateway, false)
                .unwrap()
                .is_some()
        );
        let unavailable =
            resolve_krea_gateway(profile, "image_gen", Some("nous"), &NoManagedGateway, false);
        assert!(
            unavailable
                .unwrap_err()
                .contains("image_gen is configured to use nous")
        );
    }

    #[test]
    fn env_gateway_reads_profile_token_and_vendor_url() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        std::fs::write(
            profile.join(".env"),
            "TOOL_GATEWAY_USER_TOKEN=nous-token\nFAL_QUEUE_GATEWAY_URL=http://127.0.0.1:3009\n",
        )
        .unwrap();
        let route = EnvManagedGateway.resolve("fal-queue", profile).unwrap();
        assert_eq!(route.gateway_origin, "http://127.0.0.1:3009");
        assert_eq!(route.user_token, "nous-token");
        let krea = EnvManagedGateway.resolve("krea", profile).unwrap();
        assert_eq!(krea.gateway_origin, "https://krea-gateway.nousresearch.com");
        std::fs::write(
            profile.join(".env"),
            "FAL_QUEUE_GATEWAY_URL=http://127.0.0.1:3009\n",
        )
        .unwrap();
        assert!(EnvManagedGateway.resolve("fal-queue", profile).is_none());
    }

    #[test]
    fn discovery_reads_media_plugin_manifests_with_enablement() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path();
        let plugin_dir = profile.join("plugins/image_gen/fake");
        std::fs::create_dir_all(&plugin_dir).unwrap();
        std::fs::write(
            plugin_dir.join("plugin.yaml"),
            "name: fake\nversion: 1.2.0\ndescription: Fake image backend\nkind: backend\nrequires_env:\n  - FAKE_KEY\n",
        )
        .unwrap();
        // Disabled until enabled in config.
        let plugins = discover_media_plugins(profile);
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0].kind, MediaPluginKind::ImageGen);
        assert_eq!(plugins[0].name, "fake");
        assert!(!plugins[0].enabled);
        assert!(!enabled_media_plugin(
            profile,
            MediaPluginKind::ImageGen,
            "fake"
        ));

        std::fs::write(
            profile.join("config.yaml"),
            "plugins:\n  enabled: [image_gen/fake]\n",
        )
        .unwrap();
        let plugins = discover_media_plugins(profile);
        assert!(plugins[0].enabled);
        assert!(enabled_media_plugin(
            profile,
            MediaPluginKind::ImageGen,
            "fake"
        ));
        assert!(!enabled_media_plugin(
            profile,
            MediaPluginKind::VideoGen,
            "fake"
        ));
    }

    #[test]
    fn declared_controls_filters_to_capabilities() {
        let provider = FakeImage {
            name: "recorder".to_owned(),
        };
        let controls = json!({"intensity": 80, "creativity": "raw"});
        let filtered = declared_controls(&provider, Some(&controls)).unwrap();
        assert_eq!(filtered, json!({"intensity": 80}));
    }
}
