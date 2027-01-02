//! Parsers for the media and speech sections of `config.yaml`: `image_gen`, `video_gen`,
//! `tts`, `stt` and `auxiliary.vision`.
//!
//! Upstream reads these sections permissively in `tools/image_generation_tool.py`,
//! `plugins/image_gen/*`, `tools/video_generation_tool.py`, `plugins/video_gen/*`,
//! `tools/tts_tool.py`, `speech/transcription/*` and `tools/vision_tools.py`. A missing or
//! malformed section keeps the upstream defaults; a wrong-typed scalar falls back to the
//! default for that key.

use std::collections::BTreeMap;
use std::io;

use saphyr::{Scalar, Yaml};

use crate::yaml::{document_for, field, scalar};

fn string_or(node: Option<&Yaml<'_>>, default: &str) -> String {
    match node.and_then(scalar) {
        Some(Scalar::String(text)) => text.trim().to_owned(),
        Some(Scalar::Integer(number)) => number.to_string(),
        Some(Scalar::Boolean(flag)) => flag.to_string(),
        Some(Scalar::Null) | None => default.to_owned(),
        _ => default.to_owned(),
    }
}

fn optional_string(node: Option<&Yaml<'_>>) -> Option<String> {
    let value = string_or(node, "");
    (!value.is_empty()).then_some(value)
}

fn bool_or(node: Option<&Yaml<'_>>, default: bool) -> bool {
    match node.and_then(scalar) {
        Some(Scalar::Boolean(flag)) => flag,
        Some(Scalar::Integer(number)) => number != 0,
        Some(Scalar::String(text)) => {
            let value = text.trim().to_ascii_lowercase();
            if value.is_empty() {
                default
            } else {
                matches!(value.as_str(), "1" | "true" | "yes" | "on" | "enabled")
            }
        }
        _ => default,
    }
}

fn f64_or(node: Option<&Yaml<'_>>, default: f64) -> f64 {
    let parsed = match node.and_then(scalar) {
        Some(Scalar::FloatingPoint(number)) => Some(f64::from(number)),
        Some(Scalar::Integer(number)) => Some(number as f64),
        Some(Scalar::String(text)) => text.trim().parse::<f64>().ok(),
        Some(Scalar::Boolean(flag)) => Some(f64::from(u8::from(flag))),
        _ => None,
    };
    parsed.filter(|value| value.is_finite()).unwrap_or(default)
}

fn u64_or(node: Option<&Yaml<'_>>, default: u64) -> u64 {
    match node.and_then(scalar) {
        Some(Scalar::Integer(number)) if number >= 0 => number as u64,
        Some(Scalar::FloatingPoint(number)) if number.into_inner() >= 0.0 => {
            number.into_inner() as u64
        }
        Some(Scalar::String(text)) => text.trim().parse::<u64>().unwrap_or(default),
        _ => default,
    }
}

fn mapping<'doc, 'input>(node: &'doc Yaml<'input>, name: &str) -> Option<&'doc Yaml<'input>> {
    field(node, name).filter(|child| child.is_mapping())
}

fn mapping_entries<'doc, 'input>(node: &'doc Yaml<'input>) -> Vec<(String, &'doc Yaml<'input>)> {
    let Some(mapping) = node.as_mapping() else {
        return Vec::new();
    };
    mapping
        .iter()
        .filter_map(|(key, value)| match scalar(key) {
            Some(Scalar::String(name)) => Some((name.trim().to_owned(), value)),
            _ => None,
        })
        .filter(|(name, _)| !name.is_empty())
        .collect()
}

fn string_list(node: Option<&Yaml<'_>>) -> Vec<String> {
    node.and_then(|node| node.as_sequence())
        .map(|items| {
            items
                .iter()
                .filter_map(scalar)
                .filter_map(|value| match value {
                    Scalar::String(text) => Some(text.trim().to_owned()),
                    _ => None,
                })
                .filter(|text| !text.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// `tts.providers.<name>` / `stt.providers.<name>` command provider declaration (or the
/// legacy `<section>.<name>` block for a non-builtin name).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CommandProviderConfig {
    pub provider_type: String,
    pub command: String,
    pub timeout_secs: Option<f64>,
    pub format: Option<String>,
    pub output_format: Option<String>,
    pub max_text_length: Option<usize>,
    pub voice_compatible: bool,
    pub env_passthrough: Vec<String>,
    pub normalize: bool,
    pub language: Option<String>,
    pub model: Option<String>,
    pub voice: Option<String>,
    pub speed: Option<f64>,
}

impl CommandProviderConfig {
    /// A command provider has an empty or `command` type and a non-empty command template.
    pub fn is_command(&self) -> bool {
        matches!(
            self.provider_type.trim().to_ascii_lowercase().as_str(),
            "" | "command"
        ) && !self.command.trim().is_empty()
    }

    pub fn timeout_seconds(&self, default: f64) -> f64 {
        self.timeout_secs
            .filter(|value| value.is_finite() && *value > 0.0)
            .unwrap_or(default)
    }

    pub fn output_format(&self, allowed: &[&str], default: &str) -> String {
        let candidate = self
            .format
            .as_deref()
            .or(self.output_format.as_deref())
            .unwrap_or(default)
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        if allowed.contains(&candidate.as_str()) {
            candidate
        } else {
            default.to_owned()
        }
    }
}

fn parse_command_config(node: &Yaml<'_>) -> CommandProviderConfig {
    let Some(_) = node.as_mapping() else {
        return CommandProviderConfig::default();
    };
    CommandProviderConfig {
        provider_type: string_or(field(node, "type"), ""),
        command: string_or(field(node, "command"), ""),
        timeout_secs: field(node, "timeout")
            .or_else(|| field(node, "timeout_seconds"))
            .and_then(|node| match scalar(node) {
                Some(Scalar::FloatingPoint(value)) => Some(f64::from(value)),
                Some(Scalar::Integer(value)) => Some(value as f64),
                Some(Scalar::String(text)) => text.trim().parse::<f64>().ok(),
                _ => None,
            })
            .filter(|value| value.is_finite() && *value > 0.0),
        format: optional_string(field(node, "format")),
        output_format: optional_string(field(node, "output_format")),
        max_text_length: field(node, "max_text_length")
            .and_then(scalar)
            .and_then(|value| match value {
                Scalar::Integer(number) if number > 0 => Some(number as usize),
                Scalar::String(text) => text.trim().parse::<usize>().ok().filter(|n| *n > 0),
                _ => None,
            }),
        voice_compatible: bool_or(field(node, "voice_compatible"), false),
        env_passthrough: string_list(field(node, "env_passthrough")),
        normalize: bool_or(field(node, "normalize"), false),
        language: optional_string(field(node, "language")),
        model: optional_string(field(node, "model")),
        voice: optional_string(field(node, "voice")),
        speed: field(node, "speed")
            .and_then(scalar)
            .and_then(|value| match value {
                Scalar::FloatingPoint(number) => Some(f64::from(number)),
                Scalar::Integer(number) => Some(number as f64),
                Scalar::String(text) => text.trim().parse::<f64>().ok(),
                _ => None,
            })
            .filter(|value| value.is_finite()),
    }
}

fn parse_command_providers(
    section: &Yaml<'_>,
    builtins: &[&str],
    known_sections: &[&str],
) -> BTreeMap<String, CommandProviderConfig> {
    let mut providers = BTreeMap::new();
    if let Some(providers_node) = mapping(section, "providers") {
        for (name, node) in mapping_entries(providers_node) {
            let key = name.to_ascii_lowercase();
            if builtins.contains(&key.as_str()) {
                continue;
            }
            let config = parse_command_config(node);
            providers.insert(key, config);
        }
    }
    for (name, node) in mapping_entries(section) {
        let key = name.to_ascii_lowercase();
        if key == "providers"
            || builtins.contains(&key.as_str())
            || known_sections.contains(&key.as_str())
            || providers.contains_key(&key)
        {
            continue;
        }
        if !node.is_mapping() {
            continue;
        }
        let config = parse_command_config(node);
        if config.is_command() {
            providers.insert(key, config);
        }
    }
    providers
}

const BUILTIN_TTS_PROVIDER_NAMES: [&str; 11] = [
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

const BUILTIN_STT_PROVIDER_NAMES: [&str; 8] = [
    "local",
    "local_command",
    "groq",
    "openai",
    "mistral",
    "xai",
    "elevenlabs",
    "deepinfra",
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageOpenAiConfig {
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub key_env: String,
    pub provider: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageFalConfig {
    pub model: String,
    pub base_url: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImageKreaConfig {
    pub model: String,
    pub base_url: String,
    pub fallback_to_fal: bool,
}

impl Default for ImageKreaConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            base_url: String::new(),
            fallback_to_fal: true,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageProviderEndpointConfig {
    pub model: String,
    pub base_url: String,
}

impl ImageProviderEndpointConfig {
    fn parse(section: Option<&Yaml<'_>>) -> Self {
        Self {
            model: string_or(section.and_then(|node| field(node, "model")), ""),
            base_url: string_or(section.and_then(|node| field(node, "base_url")), ""),
        }
    }
}

/// xAI Imagine storage settings shared by the image and video providers
/// (`image_gen.xai.storage` / `video_gen.xai.storage`). Storage is on by default so xAI
/// returns permanent public URLs instead of minutes-long temporary CDN links.
#[derive(Clone, Debug, PartialEq)]
pub struct XaiStorageConfig {
    pub enabled: bool,
    pub public_url: bool,
    pub expires_after: Option<u64>,
}

pub const DEFAULT_XAI_STORAGE_EXPIRES_AFTER_SECONDS: u64 = 2 * 24 * 60 * 60;
pub const MAX_XAI_STORAGE_EXPIRES_AFTER_SECONDS: u64 = 30 * 24 * 60 * 60;

impl Default for XaiStorageConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            public_url: true,
            expires_after: None,
        }
    }
}

impl XaiStorageConfig {
    fn parse(section: Option<&Yaml<'_>>) -> Self {
        let Some(storage) = section.filter(|node| node.is_mapping()) else {
            return Self::default();
        };
        Self {
            enabled: bool_or(field(storage, "enabled"), true),
            public_url: bool_or(field(storage, "public_url"), true),
            expires_after: field(storage, "expires_after")
                .and_then(|node| scalar(node))
                .and_then(|scalar| match scalar {
                    Scalar::String(text) => {
                        let lower = text.trim().to_ascii_lowercase();
                        if matches!(
                            lower.as_str(),
                            "" | "default"
                                | "none"
                                | "null"
                                | "never"
                                | "permanent"
                                | "forever"
                                | "0"
                        ) {
                            None
                        } else {
                            lower
                                .parse::<u64>()
                                .map(|value| value.min(MAX_XAI_STORAGE_EXPIRES_AFTER_SECONDS))
                                .unwrap_or(DEFAULT_XAI_STORAGE_EXPIRES_AFTER_SECONDS)
                                .into()
                        }
                    }
                    Scalar::Integer(number) => {
                        if number <= 0 {
                            None
                        } else {
                            Some((number as u64).min(MAX_XAI_STORAGE_EXPIRES_AFTER_SECONDS))
                        }
                    }
                    Scalar::FloatingPoint(number) => {
                        let value = number.into_inner();
                        if !value.is_finite() || value <= 0.0 {
                            None
                        } else {
                            Some((value as u64).min(MAX_XAI_STORAGE_EXPIRES_AFTER_SECONDS))
                        }
                    }
                    Scalar::Boolean(_) | Scalar::Null => {
                        Some(DEFAULT_XAI_STORAGE_EXPIRES_AFTER_SECONDS)
                    }
                }),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageXaiConfig {
    pub model: String,
    pub base_url: String,
    pub storage: XaiStorageConfig,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageGenConfig {
    pub provider: String,
    pub model: String,
    pub use_gateway: bool,
    pub openai: ImageOpenAiConfig,
    pub fal: ImageFalConfig,
    pub krea: ImageKreaConfig,
    pub openrouter: ImageProviderEndpointConfig,
    pub xai: ImageXaiConfig,
    pub deepinfra: ImageProviderEndpointConfig,
    pub meta_ai: ImageProviderEndpointConfig,
}

impl ImageGenConfig {
    pub fn parse_section(section: Option<&Yaml<'_>>) -> Self {
        let Some(section) = section.filter(|node| node.is_mapping()) else {
            return Self::default();
        };
        let openai = mapping(section, "openai");
        let fal = mapping(section, "fal");
        let krea = mapping(section, "krea");
        let openrouter = mapping(section, "openrouter");
        let xai = mapping(section, "xai");
        let deepinfra = mapping(section, "deepinfra");
        let meta_ai = mapping(section, "meta-ai").or_else(|| mapping(section, "meta_ai"));
        Self {
            provider: string_or(field(section, "provider"), ""),
            model: string_or(field(section, "model"), ""),
            use_gateway: bool_or(field(section, "use_gateway"), false),
            openai: ImageOpenAiConfig {
                model: string_or(openai.and_then(|node| field(node, "model")), ""),
                base_url: string_or(openai.and_then(|node| field(node, "base_url")), ""),
                api_key: string_or(openai.and_then(|node| field(node, "api_key")), ""),
                key_env: string_or(openai.and_then(|node| field(node, "key_env")), ""),
                provider: string_or(openai.and_then(|node| field(node, "provider")), ""),
            },
            fal: ImageFalConfig {
                model: string_or(fal.and_then(|node| field(node, "model")), ""),
                base_url: string_or(fal.and_then(|node| field(node, "base_url")), ""),
            },
            krea: ImageKreaConfig {
                model: string_or(krea.and_then(|node| field(node, "model")), ""),
                base_url: string_or(krea.and_then(|node| field(node, "base_url")), ""),
                fallback_to_fal: bool_or(
                    krea.and_then(|node| field(node, "fallback_to_fal")),
                    true,
                ),
            },
            openrouter: ImageProviderEndpointConfig::parse(openrouter),
            xai: ImageXaiConfig {
                model: string_or(xai.and_then(|node| field(node, "model")), ""),
                base_url: string_or(xai.and_then(|node| field(node, "base_url")), ""),
                storage: XaiStorageConfig::parse(xai.and_then(|node| mapping(node, "storage"))),
            },
            deepinfra: ImageProviderEndpointConfig::parse(deepinfra),
            meta_ai: ImageProviderEndpointConfig::parse(meta_ai),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoFalConfig {
    pub model: String,
    pub base_url: String,
    pub download_output: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct VideoXaiConfig {
    pub model: String,
    pub base_url: String,
    pub download_output: bool,
    pub storage: XaiStorageConfig,
}

impl Default for VideoXaiConfig {
    fn default() -> Self {
        Self {
            model: String::new(),
            base_url: String::new(),
            download_output: true,
            storage: XaiStorageConfig::default(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoOpenRouterConfig {
    pub model: String,
    pub base_url: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoDeepInfraConfig {
    pub model: String,
    pub base_url: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoGenConfig {
    pub provider: String,
    pub model: String,
    pub use_gateway: bool,
    pub fal: VideoFalConfig,
    pub xai: VideoXaiConfig,
    pub openrouter: VideoOpenRouterConfig,
    pub deepinfra: VideoDeepInfraConfig,
}

impl VideoGenConfig {
    pub fn parse_section(section: Option<&Yaml<'_>>) -> Self {
        let Some(section) = section.filter(|node| node.is_mapping()) else {
            return Self::default();
        };
        let fal = mapping(section, "fal");
        let xai = mapping(section, "xai");
        let openrouter = mapping(section, "openrouter");
        let deepinfra = mapping(section, "deepinfra");
        Self {
            provider: string_or(field(section, "provider"), ""),
            model: string_or(field(section, "model"), ""),
            use_gateway: bool_or(field(section, "use_gateway"), false),
            fal: VideoFalConfig {
                model: string_or(fal.and_then(|node| field(node, "model")), ""),
                base_url: string_or(fal.and_then(|node| field(node, "base_url")), ""),
                download_output: bool_or(fal.and_then(|node| field(node, "download_output")), true),
            },
            xai: VideoXaiConfig {
                model: string_or(xai.and_then(|node| field(node, "model")), ""),
                base_url: string_or(xai.and_then(|node| field(node, "base_url")), ""),
                download_output: bool_or(xai.and_then(|node| field(node, "download_output")), true),
                storage: XaiStorageConfig::parse(xai.and_then(|node| mapping(node, "storage"))),
            },
            openrouter: VideoOpenRouterConfig {
                model: string_or(openrouter.and_then(|node| field(node, "model")), ""),
                base_url: string_or(openrouter.and_then(|node| field(node, "base_url")), ""),
            },
            deepinfra: VideoDeepInfraConfig {
                model: string_or(deepinfra.and_then(|node| field(node, "model")), ""),
                base_url: string_or(deepinfra.and_then(|node| field(node, "base_url")), ""),
            },
        }
    }
}

/// `tts.streaming`: sentence chunker gate and streaming provider selection.
#[derive(Clone, Debug, PartialEq)]
pub struct TtsStreamingConfig {
    /// `tts.streaming.min_len`: shortest first sentence spoken on its own (default 20, floor 1).
    pub min_len: usize,
    /// `tts.streaming.provider`: pinned streamer name or `auto` (blank = configured provider).
    pub provider: String,
}

impl Default for TtsStreamingConfig {
    fn default() -> Self {
        Self {
            min_len: 20,
            provider: String::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TtsOpenAiConfig {
    pub model: String,
    pub voice: String,
    pub base_url: String,
    pub api_key: String,
    pub key_env: String,
    pub max_text_length: Option<usize>,
    /// `tts.openai.consent_attestation`: forwarded as the OpenAI-compatible body field.
    pub consent_attestation: String,
    /// `tts.openai.language`: sent as `lang_code` on OpenAI-compatible servers.
    pub language: String,
    /// `tts.openai.pcm_sample_rate`: expected streaming PCM rate (endpoint headers override).
    pub pcm_sample_rate: u32,
}

impl Default for TtsOpenAiConfig {
    fn default() -> Self {
        Self {
            model: "gpt-4o-mini-tts".to_owned(),
            voice: "alloy".to_owned(),
            base_url: String::new(),
            api_key: String::new(),
            key_env: String::new(),
            max_text_length: None,
            consent_attestation: String::new(),
            language: String::new(),
            pcm_sample_rate: 24_000,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TtsElevenlabsConfig {
    pub voice_id: String,
    pub model_id: String,
    /// `tts.elevenlabs.streaming_model_id` (fallback to `model_id`).
    pub streaming_model_id: String,
    pub base_url: String,
    pub max_text_length: Option<usize>,
}

impl Default for TtsElevenlabsConfig {
    fn default() -> Self {
        Self {
            voice_id: "pNInz6obpgDQGcFmaJgB".to_owned(),
            model_id: "eleven_multilingual_v2".to_owned(),
            streaming_model_id: String::new(),
            base_url: String::new(),
            max_text_length: None,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TtsXaiConfig {
    pub voice_id: String,
    pub language: String,
    pub base_url: String,
    pub auto_speech_tags: bool,
    pub max_text_length: Option<usize>,
    /// `tts.xai.optimize_streaming_latency` (clamped 0..2 on the wire).
    pub optimize_streaming_latency: i64,
    /// `tts.xai.sample_rate` (default 24000).
    pub sample_rate: u32,
    /// `tts.xai.bit_rate` (MP3 bitrate, default 128000).
    pub bit_rate: u32,
    /// `tts.xai.text_normalization` (optional body field).
    pub text_normalization: bool,
    /// `tts.xai.streaming_url`: WebSocket endpoint override for streaming TTS.
    pub streaming_url: String,
}

impl Default for TtsXaiConfig {
    fn default() -> Self {
        Self {
            voice_id: "eve".to_owned(),
            language: "en".to_owned(),
            base_url: String::new(),
            auto_speech_tags: false,
            max_text_length: None,
            optimize_streaming_latency: 0,
            sample_rate: 24_000,
            bit_rate: 128_000,
            text_normalization: false,
            streaming_url: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TtsProviderConfig {
    pub model: String,
    pub voice_id: String,
    pub base_url: String,
    pub speed: Option<f64>,
    pub command: String,
    pub persona_prompt_file: String,
    pub audio_tags: bool,
    pub max_text_length: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TtsLocalConfig {
    pub command: String,
    pub model: String,
    pub voice: String,
    pub speed: Option<f64>,
    pub ref_audio: String,
    pub ref_text: String,
    pub timeout_secs: Option<f64>,
    pub max_text_length: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TtsDeliveryProfileConfig {
    pub max_file_bytes: Option<u64>,
    pub safety_ratio: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TtsConfig {
    pub provider: String,
    pub speed: f64,
    pub use_gateway: bool,
    pub streaming: TtsStreamingConfig,
    pub openai: TtsOpenAiConfig,
    pub elevenlabs: TtsElevenlabsConfig,
    pub xai: TtsXaiConfig,
    pub gemini: TtsProviderConfig,
    pub minimax: TtsProviderConfig,
    pub mistral: TtsProviderConfig,
    pub edge: TtsProviderConfig,
    pub deepinfra: TtsProviderConfig,
    pub neutts: TtsLocalConfig,
    pub kittentts: TtsLocalConfig,
    pub piper: TtsLocalConfig,
    pub providers: BTreeMap<String, CommandProviderConfig>,
    /// `tts.delivery_profiles.<platform>.{max_file_bytes,safety_ratio}` overrides.
    pub delivery_profiles: BTreeMap<String, TtsDeliveryProfileConfig>,
    pub provider_max_text_length: Option<usize>,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            provider: "edge".to_owned(),
            speed: 1.0,
            use_gateway: false,
            streaming: TtsStreamingConfig::default(),
            openai: TtsOpenAiConfig::default(),
            elevenlabs: TtsElevenlabsConfig::default(),
            xai: TtsXaiConfig::default(),
            gemini: TtsProviderConfig {
                model: "gemini-2.5-flash-preview-tts".to_owned(),
                voice_id: "Kore".to_owned(),
                ..TtsProviderConfig::default()
            },
            minimax: TtsProviderConfig {
                model: "speech-02-hd".to_owned(),
                voice_id: "English_expressive_narrator".to_owned(),
                ..TtsProviderConfig::default()
            },
            mistral: TtsProviderConfig {
                model: "voxtral-mini-tts-2603".to_owned(),
                voice_id: "c69964a6-ab8b-4f8a-9465-ec0925096ec8".to_owned(),
                ..TtsProviderConfig::default()
            },
            edge: TtsProviderConfig {
                voice_id: "en-US-AriaNeural".to_owned(),
                ..TtsProviderConfig::default()
            },
            deepinfra: TtsProviderConfig {
                voice_id: "default".to_owned(),
                ..TtsProviderConfig::default()
            },
            neutts: TtsLocalConfig {
                model: "neuphonic/neutts-air-q4-gguf".to_owned(),
                ..TtsLocalConfig::default()
            },
            kittentts: TtsLocalConfig {
                model: "KittenML/kitten-tts-nano-0.8-int8".to_owned(),
                voice: "Jasper".to_owned(),
                ..TtsLocalConfig::default()
            },
            piper: TtsLocalConfig {
                voice: "en_US-lessac-medium".to_owned(),
                ..TtsLocalConfig::default()
            },
            providers: BTreeMap::new(),
            delivery_profiles: BTreeMap::new(),
            provider_max_text_length: None,
        }
    }
}

impl TtsConfig {
    pub fn parse_section(section: Option<&Yaml<'_>>) -> Self {
        let default = Self::default();
        let Some(section) = section.filter(|node| node.is_mapping()) else {
            return default;
        };
        let text_len = |node: Option<&Yaml<'_>>| -> Option<usize> {
            field(node?, "max_text_length")
                .and_then(scalar)
                .and_then(|value| match value {
                    Scalar::Integer(number) if number > 0 => Some(number as usize),
                    Scalar::String(text) => text.trim().parse::<usize>().ok().filter(|n| *n > 0),
                    _ => None,
                })
        };
        let streaming = mapping(section, "streaming");
        let openai = mapping(section, "openai");
        let elevenlabs = mapping(section, "elevenlabs");
        let xai = mapping(section, "xai");
        let gemini = mapping(section, "gemini");
        let minimax = mapping(section, "minimax");
        let mistral = mapping(section, "mistral");
        let edge = mapping(section, "edge");
        let deepinfra = mapping(section, "deepinfra");
        let neutts = mapping(section, "neutts");
        let kittentts = mapping(section, "kittentts");
        let piper = mapping(section, "piper");
        let speed_value = |node: Option<&Yaml<'_>>| -> Option<f64> {
            field(node?, "speed")
                .and_then(scalar)
                .and_then(|value| match value {
                    Scalar::FloatingPoint(number) => Some(f64::from(number)),
                    Scalar::Integer(number) => Some(number as f64),
                    Scalar::String(text) => text.trim().parse::<f64>().ok(),
                    _ => None,
                })
                .filter(|value| value.is_finite())
        };
        let timeout_value = |node: Option<&Yaml<'_>>| -> Option<f64> {
            field(node?, "timeout")
                .or_else(|| field(node?, "timeout_seconds"))
                .and_then(scalar)
                .and_then(|value| match value {
                    Scalar::FloatingPoint(number) => Some(f64::from(number)),
                    Scalar::Integer(number) => Some(number as f64),
                    Scalar::String(text) => text.trim().parse::<f64>().ok(),
                    _ => None,
                })
                .filter(|value| value.is_finite() && *value > 0.0)
        };
        let local_section = |node: Option<&Yaml<'_>>, default: &TtsLocalConfig| -> TtsLocalConfig {
            TtsLocalConfig {
                command: string_or(node.and_then(|node| field(node, "command")), ""),
                model: string_or(node.and_then(|node| field(node, "model")), &default.model),
                voice: string_or(
                    node.and_then(|node| field(node, "voice").or_else(|| field(node, "voice_id"))),
                    &default.voice,
                ),
                speed: speed_value(node),
                ref_audio: string_or(node.and_then(|node| field(node, "ref_audio")), ""),
                ref_text: string_or(node.and_then(|node| field(node, "ref_text")), ""),
                timeout_secs: timeout_value(node),
                max_text_length: text_len(node),
            }
        };
        let audio_tags_value = |node: Option<&Yaml<'_>>| -> bool {
            let Some(node) = node else { return false };
            if let Some(mapping) = field(node, "audio_tags").filter(|child| child.is_mapping()) {
                return bool_or(field(mapping, "enabled"), false);
            }
            bool_or(field(node, "audio_tags"), false)
        };
        let providers = parse_command_providers(
            section,
            &BUILTIN_TTS_PROVIDER_NAMES,
            &[
                "provider",
                "speed",
                "use_gateway",
                "streaming",
                "openai",
                "elevenlabs",
                "xai",
                "gemini",
                "minimax",
                "mistral",
                "edge",
                "deepinfra",
                "neutts",
                "kittentts",
                "piper",
                "providers",
                "delivery_profiles",
            ],
        );
        let mut delivery_profiles = BTreeMap::new();
        if let Some(profiles_node) = mapping(section, "delivery_profiles") {
            for (platform, node) in mapping_entries(profiles_node) {
                let key = platform.trim().to_ascii_lowercase();
                if key.is_empty() || !node.is_mapping() {
                    continue;
                }
                let max_file_bytes =
                    field(node, "max_file_bytes")
                        .and_then(scalar)
                        .and_then(|value| match value {
                            Scalar::Integer(number) if number > 0 => Some(number as u64),
                            Scalar::String(text) => {
                                text.trim().parse::<u64>().ok().filter(|value| *value > 0)
                            }
                            _ => None,
                        });
                let safety_ratio = field(node, "safety_ratio")
                    .and_then(scalar)
                    .and_then(|value| match value {
                        Scalar::FloatingPoint(number) => Some(f64::from(number)),
                        Scalar::Integer(number) => Some(number as f64),
                        Scalar::String(text) => text.trim().parse::<f64>().ok(),
                        _ => None,
                    })
                    .filter(|value| value.is_finite() && *value > 0.0 && *value <= 1.0);
                delivery_profiles.insert(
                    key,
                    TtsDeliveryProfileConfig {
                        max_file_bytes,
                        safety_ratio,
                    },
                );
            }
        }
        let integer_value = |node: Option<&Yaml<'_>>, key: &str| -> Option<i64> {
            field(node?, key)
                .and_then(scalar)
                .and_then(|value| match value {
                    Scalar::Integer(number) => Some(number),
                    Scalar::FloatingPoint(number) => {
                        let float = f64::from(number);
                        float.is_finite().then(|| float.trunc() as i64)
                    }
                    Scalar::String(text) => text.trim().parse::<i64>().ok(),
                    _ => None,
                })
        };
        let positive_integer_value = |node: Option<&Yaml<'_>>, key: &str| -> Option<i64> {
            integer_value(node, key).filter(|value| *value > 0)
        };
        let min_len = integer_value(streaming, "min_len")
            .map(|value| value.max(1) as usize)
            .unwrap_or(default.streaming.min_len);
        let pcm_sample_rate = positive_integer_value(openai, "pcm_sample_rate")
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(default.openai.pcm_sample_rate);
        let xai_sample_rate = positive_integer_value(xai, "sample_rate")
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(default.xai.sample_rate);
        let xai_bit_rate = positive_integer_value(xai, "bit_rate")
            .and_then(|value| u32::try_from(value).ok())
            .unwrap_or(default.xai.bit_rate);
        let xai_latency = xai
            .and_then(|node| field(node, "optimize_streaming_latency"))
            .and_then(scalar)
            .and_then(|value| match value {
                Scalar::Integer(number) => Some(number),
                Scalar::FloatingPoint(number) => Some(f64::from(number).trunc() as i64),
                Scalar::String(text) => text.trim().parse::<i64>().ok(),
                _ => None,
            })
            .unwrap_or(default.xai.optimize_streaming_latency);
        let streaming_provider = string_or(
            streaming.and_then(|node| field(node, "provider")),
            &default.streaming.provider,
        )
        .trim()
        .to_ascii_lowercase();
        Self {
            provider: string_or(field(section, "provider"), &default.provider),
            speed: f64_or(field(section, "speed"), default.speed),
            use_gateway: bool_or(field(section, "use_gateway"), false),
            streaming: TtsStreamingConfig {
                min_len,
                provider: streaming_provider,
            },
            openai: TtsOpenAiConfig {
                model: string_or(
                    openai.and_then(|node| field(node, "model")),
                    &default.openai.model,
                ),
                voice: string_or(
                    openai.and_then(|node| field(node, "voice")),
                    &default.openai.voice,
                ),
                base_url: string_or(openai.and_then(|node| field(node, "base_url")), ""),
                api_key: string_or(openai.and_then(|node| field(node, "api_key")), ""),
                key_env: string_or(openai.and_then(|node| field(node, "key_env")), ""),
                max_text_length: text_len(openai),
                consent_attestation: string_or(
                    openai.and_then(|node| field(node, "consent_attestation")),
                    "",
                ),
                language: string_or(openai.and_then(|node| field(node, "language")), ""),
                pcm_sample_rate,
            },
            elevenlabs: TtsElevenlabsConfig {
                voice_id: string_or(
                    elevenlabs.and_then(|node| field(node, "voice_id")),
                    &default.elevenlabs.voice_id,
                ),
                model_id: string_or(
                    elevenlabs.and_then(|node| field(node, "model_id")),
                    &default.elevenlabs.model_id,
                ),
                streaming_model_id: string_or(
                    elevenlabs.and_then(|node| field(node, "streaming_model_id")),
                    "",
                )
                .trim()
                .to_owned(),
                base_url: string_or(elevenlabs.and_then(|node| field(node, "base_url")), ""),
                max_text_length: text_len(elevenlabs),
            },
            xai: TtsXaiConfig {
                voice_id: string_or(
                    xai.and_then(|node| field(node, "voice_id")),
                    &default.xai.voice_id,
                ),
                language: string_or(
                    xai.and_then(|node| field(node, "language")),
                    &default.xai.language,
                ),
                base_url: string_or(xai.and_then(|node| field(node, "base_url")), ""),
                auto_speech_tags: bool_or(
                    xai.and_then(|node| field(node, "auto_speech_tags")),
                    false,
                ),
                max_text_length: text_len(xai),
                optimize_streaming_latency: xai_latency,
                sample_rate: xai_sample_rate,
                bit_rate: xai_bit_rate,
                text_normalization: bool_or(
                    xai.and_then(|node| field(node, "text_normalization")),
                    false,
                ),
                streaming_url: string_or(xai.and_then(|node| field(node, "streaming_url")), ""),
            },
            gemini: TtsProviderConfig {
                model: string_or(
                    gemini.and_then(|node| field(node, "model")),
                    &default.gemini.model,
                ),
                voice_id: string_or(
                    gemini.and_then(|node| field(node, "voice")),
                    &default.gemini.voice_id,
                ),
                base_url: string_or(gemini.and_then(|node| field(node, "base_url")), ""),
                speed: speed_value(gemini),
                command: string_or(gemini.and_then(|node| field(node, "command")), ""),
                persona_prompt_file: string_or(
                    gemini.and_then(|node| field(node, "persona_prompt_file")),
                    "",
                ),
                audio_tags: audio_tags_value(gemini),
                max_text_length: text_len(gemini),
            },
            minimax: TtsProviderConfig {
                model: string_or(
                    minimax.and_then(|node| field(node, "model")),
                    &default.minimax.model,
                ),
                voice_id: string_or(
                    minimax.and_then(|node| field(node, "voice_id")),
                    &default.minimax.voice_id,
                ),
                base_url: string_or(minimax.and_then(|node| field(node, "base_url")), ""),
                speed: speed_value(minimax),
                command: string_or(minimax.and_then(|node| field(node, "command")), ""),
                persona_prompt_file: String::new(),
                audio_tags: false,
                max_text_length: text_len(minimax),
            },
            mistral: TtsProviderConfig {
                model: string_or(
                    mistral.and_then(|node| field(node, "model")),
                    &default.mistral.model,
                ),
                voice_id: string_or(
                    mistral
                        .and_then(|node| field(node, "voice_id").or_else(|| field(node, "voice"))),
                    &default.mistral.voice_id,
                ),
                base_url: string_or(mistral.and_then(|node| field(node, "base_url")), ""),
                speed: speed_value(mistral),
                command: string_or(mistral.and_then(|node| field(node, "command")), ""),
                persona_prompt_file: String::new(),
                audio_tags: false,
                max_text_length: text_len(mistral),
            },
            edge: TtsProviderConfig {
                voice_id: string_or(
                    edge.and_then(|node| field(node, "voice")),
                    &default.edge.voice_id,
                ),
                speed: speed_value(edge),
                command: string_or(edge.and_then(|node| field(node, "command")), ""),
                persona_prompt_file: String::new(),
                audio_tags: false,
                max_text_length: text_len(edge),
                ..TtsProviderConfig::default()
            },
            deepinfra: TtsProviderConfig {
                model: string_or(deepinfra.and_then(|node| field(node, "model")), ""),
                voice_id: string_or(
                    deepinfra
                        .and_then(|node| field(node, "voice").or_else(|| field(node, "voice_id"))),
                    &default.deepinfra.voice_id,
                ),
                base_url: string_or(deepinfra.and_then(|node| field(node, "base_url")), ""),
                speed: speed_value(deepinfra),
                command: string_or(deepinfra.and_then(|node| field(node, "command")), ""),
                persona_prompt_file: String::new(),
                audio_tags: false,
                max_text_length: text_len(deepinfra),
            },
            neutts: local_section(neutts, &default.neutts),
            kittentts: local_section(kittentts, &default.kittentts),
            piper: local_section(piper, &default.piper),
            providers,
            delivery_profiles,
            provider_max_text_length: None,
        }
    }

    /// Upstream `PROVIDER_MAX_TEXT_LENGTH` plus the ElevenLabs model table and config overrides.
    pub fn max_text_length(&self, provider: &str) -> usize {
        let key = provider.trim().to_ascii_lowercase();
        if !BUILTIN_TTS_PROVIDER_NAMES.contains(&key.as_str())
            && let Some(command) = self.providers.get(&key)
            && command.is_command()
        {
            return command.max_text_length.unwrap_or(5000);
        }
        let provider_cfg = match key.as_str() {
            "openai" => self.openai.max_text_length,
            "elevenlabs" => self.elevenlabs.max_text_length,
            "xai" => self.xai.max_text_length,
            "gemini" => self.gemini.max_text_length,
            "minimax" => self.minimax.max_text_length,
            "mistral" => self.mistral.max_text_length,
            "edge" => self.edge.max_text_length,
            "deepinfra" => self.deepinfra.max_text_length,
            "neutts" => self.neutts.max_text_length,
            "kittentts" => self.kittentts.max_text_length,
            "piper" => self.piper.max_text_length,
            _ => None,
        };
        if let Some(limit) = provider_cfg {
            return limit;
        }
        match key.as_str() {
            "edge" => 5000,
            "openai" => 4096,
            "xai" => 15000,
            "minimax" => 10000,
            "mistral" => 4000,
            "gemini" => 32000,
            "elevenlabs" => match self.elevenlabs.model_id.as_str() {
                "eleven_v3" | "eleven_ttv_v3" => 5000,
                "eleven_flash_v2" => 30000,
                "eleven_flash_v2_5" => 40000,
                _ => 10000,
            },
            "deepinfra" => 4000,
            "neutts" => 2000,
            "kittentts" => 2000,
            "piper" => 5000,
            _ => 4000,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SttOpenAiConfig {
    pub model: String,
    pub language: String,
    pub base_url: String,
    pub api_key: String,
    pub key_env: String,
    pub timeout_secs: u64,
    pub max_retries: u32,
    /// `stt.openai.streaming_model`: Realtime transcription model (blank -> `gpt-live-transcribe`).
    pub streaming_model: String,
}

impl Default for SttOpenAiConfig {
    fn default() -> Self {
        Self {
            model: "whisper-1".to_owned(),
            language: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            key_env: String::new(),
            timeout_secs: 60,
            max_retries: 1,
            streaming_model: String::new(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SttProviderConfig {
    pub model: String,
    pub language: String,
    pub base_url: String,
    pub max_text_length: Option<usize>,
    pub command: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SttConfig {
    pub enabled: bool,
    pub provider: String,
    pub provider_configured: bool,
    pub use_gateway: bool,
    pub language: String,
    pub prompt: String,
    /// `stt.streaming`: opt-in live transcription sessions (default off).
    pub streaming: bool,
    /// `stt.cloud_trim_silence`: best-effort pre-upload silence trim for built-in cloud STT.
    pub cloud_trim_silence: bool,
    /// `stt.cloud_trim_threshold_db`: silence threshold in dB (default -40).
    pub cloud_trim_threshold_db: i64,
    /// `stt.cloud_trim_keep_ms`: pause length kept between words (default 300 ms).
    pub cloud_trim_keep_ms: u64,
    pub local: SttProviderConfig,
    pub local_timeout_secs: Option<f64>,
    pub openai: SttOpenAiConfig,
    pub groq: SttProviderConfig,
    pub xai: SttProviderConfig,
    pub elevenlabs: SttProviderConfig,
    pub mistral: SttProviderConfig,
    pub deepinfra: SttProviderConfig,
    pub providers: BTreeMap<String, CommandProviderConfig>,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: "local".to_owned(),
            provider_configured: false,
            use_gateway: false,
            language: "en".to_owned(),
            prompt: "Hermes, Teknium, Nous Research, kanban".to_owned(),
            streaming: false,
            cloud_trim_silence: true,
            cloud_trim_threshold_db: -40,
            cloud_trim_keep_ms: 300,
            local: SttProviderConfig {
                model: "base".to_owned(),
                ..SttProviderConfig::default()
            },
            local_timeout_secs: None,
            openai: SttOpenAiConfig::default(),
            groq: SttProviderConfig {
                model: "whisper-large-v3-turbo".to_owned(),
                ..SttProviderConfig::default()
            },
            xai: SttProviderConfig::default(),
            elevenlabs: SttProviderConfig {
                model: "scribe_v2".to_owned(),
                ..SttProviderConfig::default()
            },
            mistral: SttProviderConfig {
                model: "voxtral-mini-latest".to_owned(),
                ..SttProviderConfig::default()
            },
            deepinfra: SttProviderConfig::default(),
            providers: BTreeMap::new(),
        }
    }
}

impl SttConfig {
    pub fn parse_section(section: Option<&Yaml<'_>>) -> Self {
        let default = Self::default();
        let Some(section) = section.filter(|node| node.is_mapping()) else {
            return default;
        };
        let local = mapping(section, "local");
        let openai = mapping(section, "openai");
        let groq = mapping(section, "groq");
        let xai = mapping(section, "xai");
        let elevenlabs = mapping(section, "elevenlabs");
        let mistral = mapping(section, "mistral");
        let deepinfra = mapping(section, "deepinfra");
        let provider_configured = field(section, "provider").is_some();
        let provider = string_or(field(section, "provider"), &default.provider).to_lowercase();
        let providers = parse_command_providers(
            section,
            &BUILTIN_STT_PROVIDER_NAMES,
            &[
                "enabled",
                "provider",
                "use_gateway",
                "language",
                "prompt",
                "streaming",
                "cloud_trim_silence",
                "cloud_trim_threshold_db",
                "cloud_trim_keep_ms",
                "local",
                "openai",
                "groq",
                "xai",
                "elevenlabs",
                "mistral",
                "deepinfra",
                "providers",
            ],
        );
        let threshold_raw = match field(section, "cloud_trim_threshold_db").and_then(scalar) {
            Some(Scalar::Integer(number)) => Some(number),
            Some(Scalar::FloatingPoint(number)) => Some(number.into_inner() as i64),
            Some(Scalar::String(text)) => text.trim().parse::<i64>().ok(),
            _ => None,
        };
        Self {
            enabled: bool_or(field(section, "enabled"), true),
            provider,
            provider_configured,
            use_gateway: bool_or(field(section, "use_gateway"), false),
            language: string_or(field(section, "language"), &default.language),
            prompt: string_or(field(section, "prompt"), &default.prompt),
            streaming: bool_or(field(section, "streaming"), false),
            cloud_trim_silence: bool_or(field(section, "cloud_trim_silence"), true),
            cloud_trim_threshold_db: threshold_raw.unwrap_or(default.cloud_trim_threshold_db),
            cloud_trim_keep_ms: u64_or(
                field(section, "cloud_trim_keep_ms"),
                default.cloud_trim_keep_ms,
            ),
            local: SttProviderConfig {
                model: string_or(
                    local.and_then(|node| field(node, "model")),
                    &default.local.model,
                ),
                language: string_or(local.and_then(|node| field(node, "language")), ""),
                base_url: String::new(),
                max_text_length: None,
                command: string_or(local.and_then(|node| field(node, "command")), ""),
            },
            local_timeout_secs: local
                .and_then(|node| field(node, "timeout").or_else(|| field(node, "timeout_seconds")))
                .and_then(scalar)
                .and_then(|value| match value {
                    Scalar::FloatingPoint(number) => Some(f64::from(number)),
                    Scalar::Integer(number) => Some(number as f64),
                    Scalar::String(text) => text.trim().parse::<f64>().ok(),
                    _ => None,
                })
                .filter(|value| value.is_finite() && *value > 0.0),
            openai: SttOpenAiConfig {
                model: string_or(
                    openai.and_then(|node| field(node, "model")),
                    &default.openai.model,
                ),
                language: string_or(openai.and_then(|node| field(node, "language")), ""),
                base_url: string_or(openai.and_then(|node| field(node, "base_url")), ""),
                api_key: string_or(openai.and_then(|node| field(node, "api_key")), ""),
                key_env: string_or(openai.and_then(|node| field(node, "key_env")), ""),
                timeout_secs: u64_or(
                    openai.and_then(|node| field(node, "timeout")),
                    default.openai.timeout_secs,
                ),
                max_retries: u64_or(
                    openai.and_then(|node| field(node, "max_retries")),
                    u64::from(default.openai.max_retries),
                ) as u32,
                streaming_model: string_or(
                    openai.and_then(|node| field(node, "streaming_model")),
                    "",
                ),
            },
            groq: SttProviderConfig {
                model: string_or(
                    groq.and_then(|node| field(node, "model")),
                    &default.groq.model,
                ),
                language: string_or(groq.and_then(|node| field(node, "language")), ""),
                base_url: string_or(groq.and_then(|node| field(node, "base_url")), ""),
                max_text_length: None,
                command: String::new(),
            },
            xai: SttProviderConfig {
                model: string_or(xai.and_then(|node| field(node, "model")), ""),
                language: string_or(xai.and_then(|node| field(node, "language")), ""),
                base_url: string_or(xai.and_then(|node| field(node, "base_url")), ""),
                max_text_length: None,
                command: String::new(),
            },
            elevenlabs: SttProviderConfig {
                model: string_or(
                    elevenlabs.and_then(|node| field(node, "model_id")),
                    &default.elevenlabs.model,
                ),
                language: string_or(elevenlabs.and_then(|node| field(node, "language_code")), ""),
                base_url: string_or(elevenlabs.and_then(|node| field(node, "base_url")), ""),
                max_text_length: None,
                command: String::new(),
            },
            mistral: SttProviderConfig {
                model: string_or(
                    mistral.and_then(|node| field(node, "model")),
                    &default.mistral.model,
                ),
                language: string_or(mistral.and_then(|node| field(node, "language")), ""),
                base_url: string_or(mistral.and_then(|node| field(node, "base_url")), ""),
                max_text_length: None,
                command: String::new(),
            },
            deepinfra: SttProviderConfig {
                model: string_or(deepinfra.and_then(|node| field(node, "model")), ""),
                language: string_or(deepinfra.and_then(|node| field(node, "language")), ""),
                base_url: string_or(deepinfra.and_then(|node| field(node, "base_url")), ""),
                max_text_length: None,
                command: String::new(),
            },
            providers,
        }
    }

    /// `stt.<provider>.language` > `stt.language` > env variable > none.
    pub fn language(&self, provider: &str, env: Option<&str>) -> Option<String> {
        let section = match provider {
            "local" => &self.local,
            "openai" => return self.openai_language(),
            "groq" => &self.groq,
            "xai" => &self.xai,
            "elevenlabs" => &self.elevenlabs,
            "mistral" => &self.mistral,
            "deepinfra" => &self.deepinfra,
            _ => &self.local,
        };
        [
            Some(section.language.as_str()),
            Some(self.language.as_str()),
            env,
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_owned)
    }

    fn openai_language(&self) -> Option<String> {
        [self.openai.language.as_str(), self.language.as_str()]
            .into_iter()
            .map(str::trim)
            .find(|value| !value.is_empty())
            .map(str::to_owned)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct VisionAuxConfig {
    pub provider: String,
    pub model: String,
    pub base_url: String,
    pub api_key: String,
    pub key_env: String,
    pub timeout_secs: u64,
    pub download_timeout_secs: u64,
    /// `auxiliary.vision.temperature`: sampling temperature forwarded on the vision request.
    pub temperature: f64,
    /// `auxiliary.vision.max_tokens`: optional output cap forwarded on the vision request.
    pub max_tokens: Option<u64>,
}

impl Default for VisionAuxConfig {
    fn default() -> Self {
        Self {
            provider: "auto".to_owned(),
            model: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            key_env: String::new(),
            timeout_secs: 120,
            download_timeout_secs: 30,
            temperature: 0.1,
            max_tokens: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MediaConfig {
    pub image_gen: ImageGenConfig,
    pub video_gen: VideoGenConfig,
    pub tts: TtsConfig,
    pub stt: SttConfig,
    pub vision: VisionAuxConfig,
    pub vision_section: VisionSection,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VisionSection {
    pub embed_target_bytes: Option<usize>,
    /// `vision.max_calls_per_image`: explicit per-image embed cap (0 = unlimited);
    /// `None` falls back to the delegated-subagent cap (3) or unlimited on the main agent.
    pub max_calls_per_image: Option<i64>,
}

/// `agent.image_input_mode` plus the explicit main `model.provider`/`model` name used by
/// `vision_analyze`'s native multimodal attach route selector (`agent/image_routing.py`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageInputPolicy {
    pub mode: String,
    pub main_provider: Option<String>,
    pub main_model: Option<String>,
}

impl MediaConfig {
    /// Parse all media/speech sections. A missing or non-mapping document returns defaults.
    pub fn parse(document: &str) -> io::Result<Self> {
        let root = document_for(document)?;
        let image_gen =
            ImageGenConfig::parse_section(root.as_ref().and_then(|node| field(node, "image_gen")));
        let video_gen =
            VideoGenConfig::parse_section(root.as_ref().and_then(|node| field(node, "video_gen")));
        let tts = TtsConfig::parse_section(root.as_ref().and_then(|node| field(node, "tts")));
        let stt = SttConfig::parse_section(root.as_ref().and_then(|node| field(node, "stt")));
        let aux_vision = root
            .as_ref()
            .and_then(|node| field(node, "auxiliary"))
            .filter(|node| node.is_mapping())
            .and_then(|node| mapping(node, "vision"));
        let vision = VisionAuxConfig {
            provider: string_or(aux_vision.and_then(|node| field(node, "provider")), "auto"),
            model: string_or(aux_vision.and_then(|node| field(node, "model")), ""),
            base_url: string_or(aux_vision.and_then(|node| field(node, "base_url")), ""),
            api_key: string_or(aux_vision.and_then(|node| field(node, "api_key")), ""),
            key_env: string_or(aux_vision.and_then(|node| field(node, "key_env")), ""),
            timeout_secs: u64_or(aux_vision.and_then(|node| field(node, "timeout")), 120),
            download_timeout_secs: u64_or(
                aux_vision.and_then(|node| field(node, "download_timeout")),
                30,
            ),
            temperature: f64_or(aux_vision.and_then(|node| field(node, "temperature")), 0.1),
            max_tokens: aux_vision
                .and_then(|node| field(node, "max_tokens"))
                .map(|node| u64_or(Some(node), 0))
                .filter(|value| *value > 0),
        };
        let vision_section_node = root
            .as_ref()
            .and_then(|node| field(node, "vision"))
            .filter(|node| node.is_mapping());
        let vision_section = VisionSection {
            embed_target_bytes: vision_section_node
                .and_then(|node| field(node, "embed_target_bytes"))
                .and_then(scalar)
                .and_then(|value| match value {
                    Scalar::Integer(number) if number > 0 => Some(number as usize),
                    _ => None,
                }),
            max_calls_per_image: vision_section_node
                .and_then(|node| field(node, "max_calls_per_image"))
                .and_then(scalar)
                .and_then(|value| match value {
                    Scalar::Integer(number) => Some(number.max(0)),
                    Scalar::String(text) => {
                        text.trim().parse::<i64>().ok().map(|number| number.max(0))
                    }
                    _ => None,
                }),
        };
        Ok(Self {
            image_gen,
            video_gen,
            tts,
            stt,
            vision,
            vision_section,
        })
    }
}

/// `agent.image_input_mode` + main `model.provider`/`model` name for native vision routing.
pub fn image_input_policy(document: &str) -> io::Result<ImageInputPolicy> {
    let root = document_for(document)?;
    let agent = root
        .as_ref()
        .and_then(|node| field(node, "agent"))
        .filter(|node| node.is_mapping());
    let mode = string_or(
        agent.and_then(|node| field(node, "image_input_mode")),
        "auto",
    )
    .trim()
    .to_ascii_lowercase();
    let model_node = root
        .as_ref()
        .and_then(|node| field(node, "model"))
        .filter(|node| node.is_mapping());
    let main_provider = optional_string(model_node.and_then(|node| field(node, "provider")));
    let main_model = model_node
        .and_then(|node| {
            field(node, "model")
                .or_else(|| field(node, "default"))
                .or_else(|| field(node, "name"))
        })
        .and_then(|node| match scalar(node) {
            Some(Scalar::String(text)) => Some(text.trim().to_owned()),
            Some(Scalar::Integer(number)) => Some(number.to_string()),
            _ => None,
        })
        .filter(|value| !value.is_empty());
    Ok(ImageInputPolicy {
        mode: if mode.is_empty() {
            "auto".to_owned()
        } else {
            mode
        },
        main_provider,
        main_model,
    })
}

/// `security.allow_private_urls` (mirrors `WebConfig`'s private-URL policy key).
pub fn allow_private_urls(document: &str) -> io::Result<Option<bool>> {
    let root = document_for(document)?;
    let Some(security) = root
        .as_ref()
        .and_then(|node| field(node, "security"))
        .filter(|node| node.is_mapping())
    else {
        return Ok(None);
    };
    Ok(field(security, "allow_private_urls")
        .and_then(scalar)
        .and_then(|value| match value {
            Scalar::Boolean(flag) => Some(flag),
            Scalar::Integer(number) => Some(number != 0),
            _ => None,
        }))
}

/// Keep unused helper referenced for future optional config keys.
#[allow(dead_code)]
fn _optional_string(node: Option<&Yaml<'_>>) -> Option<String> {
    optional_string(node)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_upstream_values() {
        let config = MediaConfig::parse("").unwrap();
        assert_eq!(config.image_gen.provider, "");
        assert_eq!(config.video_gen.provider, "");
        assert_eq!(config.tts.provider, "edge");
        assert_eq!(config.tts.streaming.min_len, 20);
        assert!(config.tts.streaming.provider.is_empty());
        assert_eq!(config.tts.openai.model, "gpt-4o-mini-tts");
        assert_eq!(config.tts.openai.voice, "alloy");
        assert_eq!(config.tts.openai.pcm_sample_rate, 24_000);
        assert!(config.tts.openai.consent_attestation.is_empty());
        assert_eq!(config.tts.xai.sample_rate, 24_000);
        assert_eq!(config.tts.xai.bit_rate, 128_000);
        assert_eq!(config.tts.xai.optimize_streaming_latency, 0);
        assert_eq!(config.stt.provider, "local");
        assert!(!config.stt.provider_configured);
        assert_eq!(config.stt.openai.model, "whisper-1");
        assert_eq!(config.stt.openai.timeout_secs, 60);
        assert_eq!(config.vision.provider, "auto");
        assert_eq!(config.vision.timeout_secs, 120);
        assert_eq!(config.vision.temperature, 0.1);
        assert_eq!(config.tts.max_text_length("openai"), 4096);
        assert_eq!(config.tts.max_text_length("xai"), 15000);
        assert_eq!(config.tts.max_text_length("elevenlabs"), 10000);
    }

    #[test]
    fn parses_media_sections_and_overrides() {
        let document = r#"
image_gen:
  provider: openai
  model: gpt-image-2-medium
  openai:
    base_url: http://127.0.0.1:9000/v1
    key_env: MY_IMAGE_KEY
    model: gpt-image-2-high
  fal:
    base_url: http://127.0.0.1:9001
video_gen:
  provider: fal
  model: pixverse-v6
  fal:
    model: veo3.1
    base_url: http://127.0.0.1:9002
tts:
  provider: openai
  speed: 1.5
  openai:
    base_url: http://127.0.0.1:9003/v1
    model: tts-1
    voice: nova
    max_text_length: 1234
  elevenlabs:
    model_id: eleven_flash_v2_5
stt:
  provider: openai
  language: es
  openai:
    base_url: http://127.0.0.1:9004/v1
    model: gpt-4o-mini-transcribe
    timeout: 12
    max_retries: 3
auxiliary:
  vision:
    provider: openai
    model: vision-model
    base_url: http://127.0.0.1:9005/v1
    timeout: 45
    download_timeout: 9
    temperature: 0.35
vision:
  embed_target_bytes: 4096
security:
  allow_private_urls: true
"#;
        let config = MediaConfig::parse(document).unwrap();
        assert_eq!(config.image_gen.provider, "openai");
        assert_eq!(config.image_gen.openai.base_url, "http://127.0.0.1:9000/v1");
        assert_eq!(config.image_gen.openai.key_env, "MY_IMAGE_KEY");
        assert_eq!(config.image_gen.openai.model, "gpt-image-2-high");
        assert_eq!(config.image_gen.fal.base_url, "http://127.0.0.1:9001");
        assert_eq!(config.video_gen.provider, "fal");
        assert_eq!(config.video_gen.fal.model, "veo3.1");
        assert_eq!(config.video_gen.fal.base_url, "http://127.0.0.1:9002");
        assert_eq!(config.tts.provider, "openai");
        assert_eq!(config.tts.speed, 1.5);
        assert_eq!(config.tts.openai.model, "tts-1");
        assert_eq!(config.tts.openai.voice, "nova");
        assert_eq!(config.tts.max_text_length("openai"), 1234);
        assert_eq!(config.tts.max_text_length("elevenlabs"), 40000);
        assert_eq!(config.stt.provider, "openai");
        assert!(config.stt.provider_configured);
        assert_eq!(config.stt.openai.timeout_secs, 12);
        assert_eq!(config.stt.openai.max_retries, 3);
        assert_eq!(config.stt.language("openai", None).as_deref(), Some("es"));
        assert_eq!(config.vision.provider, "openai");
        assert_eq!(config.vision.model, "vision-model");
        assert_eq!(config.vision.timeout_secs, 45);
        assert_eq!(config.vision.download_timeout_secs, 9);
        assert_eq!(config.vision.temperature, 0.35);
        assert_eq!(config.vision_section.embed_target_bytes, Some(4096));
        assert_eq!(allow_private_urls(document).unwrap(), Some(true));
    }

    #[test]
    fn parses_tts_streaming_and_vendor_knobs() {
        let document = r#"
tts:
  streaming:
    min_len: 6
    provider: Auto
  openai:
    consent_attestation: "I have consent"
    language: pt-BR
    pcm_sample_rate: "22050"
  elevenlabs:
    streaming_model_id: eleven_flash_v2_5
  xai:
    optimize_streaming_latency: 2
    sample_rate: 44100
    bit_rate: 64000
    text_normalization: true
    streaming_url: ws://127.0.0.1:9/tts
"#;
        let config = MediaConfig::parse(document).unwrap();
        assert_eq!(config.tts.streaming.min_len, 6);
        assert_eq!(config.tts.streaming.provider, "auto");
        assert_eq!(config.tts.openai.consent_attestation, "I have consent");
        assert_eq!(config.tts.openai.language, "pt-BR");
        assert_eq!(config.tts.openai.pcm_sample_rate, 22_050);
        assert_eq!(
            config.tts.elevenlabs.streaming_model_id,
            "eleven_flash_v2_5"
        );
        assert_eq!(config.tts.xai.optimize_streaming_latency, 2);
        assert_eq!(config.tts.xai.sample_rate, 44_100);
        assert_eq!(config.tts.xai.bit_rate, 64_000);
        assert!(config.tts.xai.text_normalization);
        assert_eq!(config.tts.xai.streaming_url, "ws://127.0.0.1:9/tts");
        assert!(config.tts.providers.is_empty());

        let clamped = MediaConfig::parse(
            "tts:\n  streaming:\n    min_len: 0\n  openai:\n    pcm_sample_rate: bogus\n  xai:\n    sample_rate: -5\n",
        )
        .unwrap();
        assert_eq!(clamped.tts.streaming.min_len, 1);
        assert_eq!(clamped.tts.openai.pcm_sample_rate, 24_000);
        assert_eq!(clamped.tts.xai.sample_rate, 24_000);
    }

    #[test]
    fn wrong_types_fall_back_and_bad_yaml_errors() {
        let config =
            MediaConfig::parse("tts:\n  provider: 7\n  speed: nope\nstt: nope\nimage_gen: [a]\n")
                .unwrap();
        assert_eq!(config.tts.provider, "7");
        assert_eq!(config.tts.speed, 1.0);
        assert_eq!(config.stt.provider, "local");
        assert_eq!(config.image_gen.provider, "");
        assert!(MediaConfig::parse("a: [unclosed").is_err());
    }

    #[test]
    fn parses_command_providers_deepinfra_gateway_and_output_download_keys() {
        let document = r#"
image_gen:
  provider: nous
  use_gateway: true
video_gen:
  provider: nous
  fal:
    download_output: false
  xai:
    download_output: false
  deepinfra:
    model: deepinfra/wan
    base_url: http://127.0.0.1:9/video
tts:
  provider: piper-cli
  deepinfra:
    model: chatterbox
    voice: clone
    base_url: http://127.0.0.1:9
  providers:
    piper-cli:
      type: command
      command: "piper --out {output_path}"
      timeout: 12
      output_format: wav
      max_text_length: 777
      voice_compatible: true
      env_passthrough: [MY_KEY]
    openai:
      command: "ignored builtin"
  legacy-cli:
    command: "legacy --out {output_path}"
stt:
  provider: fake-stt
  use_gateway: true
  streaming: true
  cloud_trim_silence: false
  cloud_trim_threshold_db: -45
  cloud_trim_keep_ms: 250
  openai:
    streaming_model: gpt-live-transcribe
  providers:
    fake-stt:
      type: command
      command: "fake --in {input_path}"
      language: es
      normalize: true
  legacy-stt:
    command: "legacy-stt {input_path}"
"#;
        let config = MediaConfig::parse(document).unwrap();
        assert!(config.image_gen.use_gateway);
        assert!(!config.video_gen.fal.download_output);
        assert!(!config.video_gen.xai.download_output);
        assert!(config.video_gen.openrouter.base_url.is_empty());
        assert_eq!(config.video_gen.deepinfra.model, "deepinfra/wan");
        assert_eq!(
            config.video_gen.deepinfra.base_url,
            "http://127.0.0.1:9/video"
        );
        assert_eq!(config.tts.deepinfra.model, "chatterbox");
        assert_eq!(config.tts.deepinfra.voice_id, "clone");
        assert_eq!(config.tts.deepinfra.base_url, "http://127.0.0.1:9");
        let piper = config.tts.providers.get("piper-cli").unwrap();
        assert!(piper.is_command());
        assert_eq!(piper.timeout_seconds(120.0), 12.0);
        assert_eq!(piper.output_format(&["wav"], "mp3"), "wav");
        assert_eq!(piper.max_text_length, Some(777));
        assert!(piper.voice_compatible);
        assert_eq!(piper.env_passthrough, vec!["MY_KEY"]);
        assert!(!config.tts.providers.contains_key("openai"));
        assert!(config.tts.providers.get("legacy-cli").unwrap().is_command());
        assert_eq!(config.tts.max_text_length("piper-cli"), 777);
        assert_eq!(config.tts.max_text_length("legacy-cli"), 5000);
        assert!(config.stt.enabled);
        assert!(config.stt.use_gateway);
        assert!(config.stt.streaming);
        assert!(!config.stt.cloud_trim_silence);
        assert_eq!(config.stt.cloud_trim_threshold_db, -45);
        assert_eq!(config.stt.cloud_trim_keep_ms, 250);
        assert_eq!(config.stt.openai.streaming_model, "gpt-live-transcribe");
        let fake_stt = config.stt.providers.get("fake-stt").unwrap();
        assert!(fake_stt.is_command());
        assert_eq!(fake_stt.language.as_deref(), Some("es"));
        assert!(fake_stt.normalize);
        assert!(config.stt.providers.get("legacy-stt").unwrap().is_command());
    }

    #[test]
    fn parses_external_image_provider_endpoints_and_xai_storage() {
        let document = r#"
image_gen:
  provider: xai
  openrouter:
    model: openai/gpt-image-2
    base_url: http://127.0.0.1:1/or
  xai:
    model: grok-imagine-image-2.0
    base_url: http://127.0.0.1:2/xai
    storage:
      enabled: false
      public_url: false
      expires_after: 120
  deepinfra:
    model: vendor/img
    base_url: http://127.0.0.1:3/di
  meta-ai:
    model: muse-image-1.0
    base_url: http://127.0.0.1:4/meta
video_gen:
  xai:
    storage:
      expires_after: definitely-not-a-duration
"#;
        let config = MediaConfig::parse(document).unwrap();
        assert_eq!(config.image_gen.openrouter.model, "openai/gpt-image-2");
        assert_eq!(
            config.image_gen.openrouter.base_url,
            "http://127.0.0.1:1/or"
        );
        assert_eq!(config.image_gen.xai.model, "grok-imagine-image-2.0");
        assert_eq!(config.image_gen.xai.base_url, "http://127.0.0.1:2/xai");
        assert!(!config.image_gen.xai.storage.enabled);
        assert!(!config.image_gen.xai.storage.public_url);
        assert_eq!(config.image_gen.xai.storage.expires_after, Some(120));
        assert_eq!(config.image_gen.deepinfra.model, "vendor/img");
        assert_eq!(config.image_gen.meta_ai.base_url, "http://127.0.0.1:4/meta");
        assert!(config.video_gen.xai.storage.enabled);
        assert!(config.video_gen.xai.storage.public_url);
        assert_eq!(
            config.video_gen.xai.storage.expires_after,
            Some(DEFAULT_XAI_STORAGE_EXPIRES_AFTER_SECONDS)
        );
        let defaults = MediaConfig::parse("").unwrap();
        assert!(defaults.image_gen.xai.storage.enabled);
        assert_eq!(defaults.image_gen.xai.storage.expires_after, None);
    }

    #[test]
    fn parses_tts_delivery_profiles_vision_caps_and_image_input_policy() {
        let document = r#"
agent:
  image_input_mode: Native
model:
  provider: openai
  model: gpt-6-astra
tts:
  delivery_profiles:
    telegram:
      max_file_bytes: 12345
      safety_ratio: 0.5
    discord:
      max_file_bytes: nope
      safety_ratio: 2
vision:
  max_calls_per_image: 3
  embed_target_bytes: 4096
"#;
        let config = MediaConfig::parse(document).unwrap();
        let telegram = config.tts.delivery_profiles.get("telegram").unwrap();
        assert_eq!(telegram.max_file_bytes, Some(12345));
        assert_eq!(telegram.safety_ratio, Some(0.5));
        let discord = config.tts.delivery_profiles.get("discord").unwrap();
        assert_eq!(discord.max_file_bytes, None);
        assert_eq!(discord.safety_ratio, None);
        assert_eq!(config.vision_section.max_calls_per_image, Some(3));
        assert!(!config.tts.providers.contains_key("delivery_profiles"));
        let policy = image_input_policy(document).unwrap();
        assert_eq!(policy.mode, "native");
        assert_eq!(policy.main_provider.as_deref(), Some("openai"));
        assert_eq!(policy.main_model.as_deref(), Some("gpt-6-astra"));
        let defaults = MediaConfig::parse("").unwrap();
        assert_eq!(defaults.vision_section.max_calls_per_image, None);
        assert_eq!(image_input_policy("").unwrap().mode, "auto");
        let negative = MediaConfig::parse("vision:\n  max_calls_per_image: -4\n").unwrap();
        assert_eq!(negative.vision_section.max_calls_per_image, Some(0));
    }
}
