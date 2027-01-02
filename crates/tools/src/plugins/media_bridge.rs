//! Native media registry adapters for plugin-registered provider objects.
//!
//! `MediaProviderRegistry` owns `Arc<dyn ImageGenProvider/VideoGenProvider/TtsProvider/SttProvider>`
//! trait objects. Plugins running in the external Python worker keep their live objects in the
//! worker and expose validated [`super::host::PluginObjectProviderRegistration`] descriptors plus
//! the `provider_call` protocol method. The adapters here bridge descriptors into the native
//! media registry by invoking the upstream method names (`generate`, `synthesize`, `transcribe`)
//! through [`super::host::PluginHost::call_object_provider`], so the media tools select and call
//! plugin providers without knowing they live out of process.

use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Map, Value, json};

use super::host::{PluginHost, PluginObjectProviderRegistration};
use crate::media_providers::{
    ImageGenProvider, ImageGenRequest, ProviderFailure, SttProvider, SttRequest, TtsProvider,
    TtsRequest, VideoGenProvider, VideoGenRequest,
};
use crate::speech_tts_streaming::STREAM_SENTENCE_BYTE_CAP;

const MAX_PROVIDER_ERROR_CHARS: usize = 512;

fn bounded_error(error: impl std::fmt::Display) -> String {
    let text = error.to_string();
    if text.chars().count() <= MAX_PROVIDER_ERROR_CHARS {
        text
    } else {
        let mut bounded: String = text.chars().take(MAX_PROVIDER_ERROR_CHARS).collect();
        bounded.push_str("… [truncated]");
        bounded
    }
}

fn string_attribute(registration: &PluginObjectProviderRegistration, key: &str) -> Option<String> {
    registration
        .attributes
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn bool_attribute(registration: &PluginObjectProviderRegistration, key: &str) -> Option<bool> {
    registration.attributes.get(key).and_then(Value::as_bool)
}

/// Python-style truthiness for a plugin attribute (`bool`, `int`/`float`, non-empty flag string).
fn truthy_attribute(registration: &PluginObjectProviderRegistration, key: &str) -> bool {
    match registration.attributes.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "" | "0" | "false" | "no" | "off" | "none"
        ),
        _ => false,
    }
}

/// Validated `stream_sample_rate` attribute: a finite number >= 1 Hz (booleans refused).
fn stream_sample_rate_attribute(registration: &PluginObjectProviderRegistration) -> Option<u32> {
    let value = registration.attributes.get("stream_sample_rate")?;
    if value.is_boolean() {
        return None;
    }
    let rate = value.as_f64()?;
    if !rate.is_finite() || rate < 1.0 || rate > f64::from(u32::MAX) {
        return None;
    }
    Some(rate as u32)
}

fn array_attribute(registration: &PluginObjectProviderRegistration, key: &str) -> Vec<Value> {
    registration
        .attributes
        .get(key)
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

fn insert_optional_string(map: &mut Map<String, Value>, key: &str, value: &Option<String>) {
    if let Some(value) = value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        map.insert(key.to_owned(), json!(value));
    }
}

fn invocation_error(kind: &str, name: &str, error: super::worker::WorkerError) -> ProviderFailure {
    ProviderFailure::new(
        format!(
            "plugin {kind} provider '{name}' failed: {}",
            bounded_error(error)
        ),
        "provider_error",
    )
}

fn object_result(value: Value) -> Result<Value, ProviderFailure> {
    match value {
        Value::Object(map) => {
            if map.get("success").and_then(Value::as_bool) == Some(false) {
                let message = map
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("plugin provider returned success=false")
                    .to_owned();
                let kind = map
                    .get("error_type")
                    .and_then(Value::as_str)
                    .unwrap_or("provider_error")
                    .to_owned();
                return Err(ProviderFailure::new(message, kind));
            }
            Ok(Value::Object(map))
        }
        Value::String(text) => {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&text) {
                return object_result(Value::Object(map));
            }
            Err(ProviderFailure::new(
                "plugin provider returned a non-object result",
                "provider_contract",
            ))
        }
        _ => Err(ProviderFailure::new(
            "plugin provider returned a non-object result",
            "provider_contract",
        )),
    }
}

fn string_result(value: Value, keys: &[&str], failure: &str) -> Result<String, ProviderFailure> {
    match value {
        Value::String(text) => Ok(text),
        Value::Object(map) => {
            if map.get("success").and_then(Value::as_bool) == Some(false) {
                let message = map
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("plugin provider returned success=false")
                    .to_owned();
                let kind = map
                    .get("error_type")
                    .and_then(Value::as_str)
                    .unwrap_or("provider_error")
                    .to_owned();
                return Err(ProviderFailure::new(message, kind));
            }
            for key in keys {
                if let Some(text) = map.get(*key).and_then(Value::as_str) {
                    return Ok(text.to_owned());
                }
            }
            Err(ProviderFailure::new(failure, "provider_contract"))
        }
        _ => Err(ProviderFailure::new(failure, "provider_contract")),
    }
}

/// `register_image_gen_provider` object bridged into [`ImageGenProvider`].
pub struct PluginImageGenProvider {
    host: Arc<PluginHost>,
    name: String,
    display_name: String,
    available: bool,
    capabilities: Value,
    models: Vec<Value>,
}

impl PluginImageGenProvider {
    pub fn new(host: Arc<PluginHost>, registration: PluginObjectProviderRegistration) -> Self {
        let display_name = string_attribute(&registration, "display_name")
            .unwrap_or_else(|| registration.name.clone());
        let capabilities = registration
            .attributes
            .get("capabilities")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({"modalities": ["text"], "max_reference_images": 0}));
        let models = array_attribute(&registration, "models");
        let available = bool_attribute(&registration, "available")
            .or_else(|| bool_attribute(&registration, "is_available"))
            .unwrap_or(true);
        let name = registration.name.clone();
        Self {
            host,
            name,
            display_name,
            available,
            capabilities,
            models,
        }
    }
}

#[async_trait]
impl ImageGenProvider for PluginImageGenProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn is_available(&self) -> bool {
        self.available
    }

    fn capabilities(&self) -> Value {
        self.capabilities.clone()
    }

    fn list_models(&self) -> Vec<Value> {
        self.models.clone()
    }

    async fn generate(&self, request: ImageGenRequest) -> Result<Value, ProviderFailure> {
        let mut kwargs = Map::new();
        kwargs.insert("aspect_ratio".to_owned(), json!(request.aspect_ratio));
        insert_optional_string(&mut kwargs, "model", &request.model);
        insert_optional_string(&mut kwargs, "image_url", &request.image_url);
        if let Some(refs) = &request.reference_image_urls {
            kwargs.insert("reference_image_urls".to_owned(), json!(refs));
        }
        if let Some(upscale) = request.upscale {
            kwargs.insert("upscale".to_owned(), json!(upscale));
        }
        if let Some(controls) = &request.controls {
            for (key, value) in controls {
                kwargs.insert(key.clone(), value.clone());
            }
        }
        let value = self
            .host
            .call_object_provider(
                "image_gen",
                &self.name,
                "generate",
                vec![json!(request.prompt)],
                Value::Object(kwargs),
            )
            .await
            .map_err(|error| invocation_error("image_gen", &self.name, error))?;
        object_result(value)
    }
}

/// `register_video_gen_provider` object bridged into [`VideoGenProvider`].
pub struct PluginVideoGenProvider {
    host: Arc<PluginHost>,
    name: String,
    display_name: String,
    available: bool,
    capabilities: Value,
    models: Vec<Value>,
}

impl PluginVideoGenProvider {
    pub fn new(host: Arc<PluginHost>, registration: PluginObjectProviderRegistration) -> Self {
        let display_name = string_attribute(&registration, "display_name")
            .unwrap_or_else(|| registration.name.clone());
        let capabilities = registration
            .attributes
            .get("capabilities")
            .cloned()
            .filter(Value::is_object)
            .unwrap_or_else(|| {
                json!({
                    "modalities": ["text"],
                    "aspect_ratios": ["16:9", "9:16", "1:1"],
                    "resolutions": ["480p", "720p", "1080p"],
                    "max_duration": 10,
                    "min_duration": 1
                })
            });
        let models = array_attribute(&registration, "models");
        let available = bool_attribute(&registration, "available")
            .or_else(|| bool_attribute(&registration, "is_available"))
            .unwrap_or(true);
        Self {
            host,
            name: registration.name,
            display_name,
            available,
            capabilities,
            models,
        }
    }
}

#[async_trait]
impl VideoGenProvider for PluginVideoGenProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn is_available(&self) -> bool {
        self.available
    }

    fn capabilities(&self) -> Value {
        self.capabilities.clone()
    }

    fn list_models(&self) -> Vec<Value> {
        self.models.clone()
    }

    async fn generate(&self, request: VideoGenRequest) -> Result<Value, ProviderFailure> {
        let mut kwargs = Map::new();
        insert_optional_string(&mut kwargs, "model", &request.model);
        insert_optional_string(&mut kwargs, "image_url", &request.image_url);
        if let Some(refs) = &request.reference_image_urls {
            kwargs.insert("reference_image_urls".to_owned(), json!(refs));
        }
        if let Some(duration) = request.duration {
            kwargs.insert("duration".to_owned(), json!(duration));
        }
        if !request.aspect_ratio.trim().is_empty() {
            kwargs.insert("aspect_ratio".to_owned(), json!(request.aspect_ratio));
        }
        if !request.resolution.trim().is_empty() {
            kwargs.insert("resolution".to_owned(), json!(request.resolution));
        }
        insert_optional_string(&mut kwargs, "negative_prompt", &request.negative_prompt);
        if let Some(audio) = request.audio {
            kwargs.insert("audio".to_owned(), json!(audio));
        }
        if let Some(seed) = request.seed {
            kwargs.insert("seed".to_owned(), json!(seed));
        }
        if let Some(upscale) = request.upscale {
            kwargs.insert("upscale".to_owned(), json!(upscale));
        }
        let value = self
            .host
            .call_object_provider(
                "video_gen",
                &self.name,
                "generate",
                vec![json!(request.prompt)],
                Value::Object(kwargs),
            )
            .await
            .map_err(|error| invocation_error("video_gen", &self.name, error))?;
        object_result(value)
    }
}

/// `register_tts_provider` object bridged into [`TtsProvider`].
pub struct PluginTtsProvider {
    host: Arc<PluginHost>,
    name: String,
    display_name: String,
    available: bool,
    voice_compatible: bool,
    streams_pcm: bool,
    stream_sample_rate: Option<u32>,
}

impl PluginTtsProvider {
    pub fn new(host: Arc<PluginHost>, registration: PluginObjectProviderRegistration) -> Self {
        let display_name = string_attribute(&registration, "display_name")
            .unwrap_or_else(|| registration.name.clone());
        let available = bool_attribute(&registration, "available")
            .or_else(|| bool_attribute(&registration, "is_available"))
            .unwrap_or(true);
        let voice_compatible = bool_attribute(&registration, "voice_compatible").unwrap_or(false);
        let streams_pcm = truthy_attribute(&registration, "streams_pcm");
        let stream_sample_rate = stream_sample_rate_attribute(&registration);
        Self {
            host,
            name: registration.name,
            display_name,
            available,
            voice_compatible,
            streams_pcm,
            stream_sample_rate,
        }
    }
}

#[async_trait]
impl TtsProvider for PluginTtsProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn is_available(&self) -> bool {
        self.available
    }

    fn voice_compatible(&self) -> bool {
        self.voice_compatible
    }

    fn streams_pcm(&self) -> bool {
        self.streams_pcm
    }

    fn stream_sample_rate(&self) -> Option<u32> {
        self.stream_sample_rate
    }

    async fn synthesize(&self, request: TtsRequest) -> Result<String, String> {
        let mut kwargs = Map::new();
        insert_optional_string(&mut kwargs, "voice", &request.voice);
        insert_optional_string(&mut kwargs, "model", &request.model);
        if let Some(speed) = request.speed {
            kwargs.insert("speed".to_owned(), json!(speed));
        }
        if !request.format.trim().is_empty() {
            kwargs.insert("format".to_owned(), json!(request.format));
        }
        insert_optional_string(&mut kwargs, "instructions", &request.instructions);
        let output_path = request.output_path.to_string_lossy().into_owned();
        let value = self
            .host
            .call_object_provider(
                "tts",
                &self.name,
                "synthesize",
                vec![json!(request.text), json!(output_path)],
                Value::Object(kwargs),
            )
            .await
            .map_err(bounded_error)?;
        string_result(
            value,
            &["path", "output_path", "file", "audio"],
            "plugin TTS provider returned no output path",
        )
        .map_err(|failure| failure.error)
    }

    async fn stream_pcm(&self, request: TtsRequest) -> Result<Vec<Vec<u8>>, String> {
        let mut kwargs = Map::new();
        insert_optional_string(&mut kwargs, "voice", &request.voice);
        insert_optional_string(&mut kwargs, "model", &request.model);
        if let Some(speed) = request.speed {
            kwargs.insert("speed".to_owned(), json!(speed));
        }
        kwargs.insert("format".to_owned(), json!("pcm"));
        let value = self
            .host
            .call_object_provider(
                "tts",
                &self.name,
                "stream",
                vec![json!(request.text)],
                Value::Object(kwargs),
            )
            .await
            .map_err(bounded_error)?;
        parse_pcm_stream_chunks(&value)
    }
}

fn parse_pcm_stream_chunks(value: &Value) -> Result<Vec<Vec<u8>>, String> {
    let chunks = value
        .get("chunks")
        .and_then(Value::as_array)
        .ok_or_else(|| "plugin TTS stream returned no chunks".to_owned())?;
    let mut out = Vec::new();
    let mut total = 0usize;
    for item in chunks {
        let encoded = item
            .as_str()
            .ok_or_else(|| "plugin TTS stream chunk is not base64 text".to_owned())?;
        if encoded.is_empty() {
            continue;
        }
        let bytes = BASE64
            .decode(encoded)
            .map_err(|error| format!("plugin TTS stream chunk is not valid base64: {error}"))?;
        total = total.saturating_add(bytes.len());
        if total > STREAM_SENTENCE_BYTE_CAP {
            break;
        }
        out.push(bytes);
    }
    Ok(out)
}

/// `register_transcription_provider` object bridged into [`SttProvider`].
pub struct PluginSttProvider {
    host: Arc<PluginHost>,
    name: String,
    display_name: String,
    available: bool,
}

impl PluginSttProvider {
    pub fn new(host: Arc<PluginHost>, registration: PluginObjectProviderRegistration) -> Self {
        let display_name = string_attribute(&registration, "display_name")
            .unwrap_or_else(|| registration.name.clone());
        let available = bool_attribute(&registration, "available")
            .or_else(|| bool_attribute(&registration, "is_available"))
            .unwrap_or(true);
        Self {
            host,
            name: registration.name,
            display_name,
            available,
        }
    }
}

#[async_trait]
impl SttProvider for PluginSttProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn display_name(&self) -> &str {
        &self.display_name
    }

    fn is_available(&self) -> bool {
        self.available
    }

    async fn transcribe(&self, request: SttRequest) -> Result<String, String> {
        let mut kwargs = Map::new();
        insert_optional_string(&mut kwargs, "model", &request.model);
        insert_optional_string(&mut kwargs, "language", &request.language);
        insert_optional_string(&mut kwargs, "prompt", &request.prompt);
        let value = self
            .host
            .call_object_provider(
                "transcription",
                &self.name,
                "transcribe",
                vec![json!(request.file_path)],
                Value::Object(kwargs),
            )
            .await
            .map_err(bounded_error)?;
        string_result(
            value,
            &["transcript", "text"],
            "plugin transcription provider returned no transcript",
        )
        .map_err(|failure| failure.error)
    }
}

impl PluginHost {
    /// Register all object providers hosted by this plugin host into a native
    /// [`crate::media_providers::MediaProviderRegistry`]. Returns the display names of
    /// providers accepted by the registry; collisions/diagnostics stay in the host log.
    pub async fn register_media_providers(
        self: &Arc<Self>,
        registry: &crate::media_providers::MediaProviderRegistry,
    ) -> Vec<String> {
        let mut registered = Vec::new();
        for registration in self.object_provider_registrations().await {
            let name = registration.name.clone();
            let kind = registration.kind.clone();
            let result = match kind.as_str() {
                "image_gen" => registry.register_image_provider(Arc::new(
                    PluginImageGenProvider::new(Arc::clone(self), registration),
                )),
                "video_gen" => registry.register_video_provider(Arc::new(
                    PluginVideoGenProvider::new(Arc::clone(self), registration),
                )),
                "tts" => registry.register_tts_provider(Arc::new(PluginTtsProvider::new(
                    Arc::clone(self),
                    registration,
                ))),
                "transcription" => registry.register_stt_provider(Arc::new(
                    PluginSttProvider::new(Arc::clone(self), registration),
                )),
                _ => continue,
            };
            if result.is_ok() {
                registered.push(format!("{kind}:{name}"));
            }
        }
        registered
    }
}
