//! Parsers for the media and speech sections of `config.yaml`: `image_gen`, `video_gen`,
//! `tts`, `stt` and `auxiliary.vision`.
//!
//! Upstream reads these sections permissively in `tools/image_generation_tool.py`,
//! `plugins/image_gen/*`, `tools/video_generation_tool.py`, `plugins/video_gen/*`,
//! `tools/tts_tool.py`, `speech/transcription/*` and `tools/vision_tools.py`. A missing or
//! malformed section keeps the upstream defaults; a wrong-typed scalar falls back to the
//! default for that key.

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

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ImageGenConfig {
    pub provider: String,
    pub model: String,
    pub openai: ImageOpenAiConfig,
    pub fal: ImageFalConfig,
}

impl ImageGenConfig {
    pub fn parse_section(section: Option<&Yaml<'_>>) -> Self {
        let Some(section) = section.filter(|node| node.is_mapping()) else {
            return Self::default();
        };
        let openai = mapping(section, "openai");
        let fal = mapping(section, "fal");
        Self {
            provider: string_or(field(section, "provider"), ""),
            model: string_or(field(section, "model"), ""),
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
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoFalConfig {
    pub model: String,
    pub base_url: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoXaiConfig {
    pub model: String,
    pub base_url: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoOpenRouterConfig {
    pub model: String,
    pub base_url: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct VideoGenConfig {
    pub provider: String,
    pub model: String,
    pub fal: VideoFalConfig,
    pub xai: VideoXaiConfig,
    pub openrouter: VideoOpenRouterConfig,
}

impl VideoGenConfig {
    pub fn parse_section(section: Option<&Yaml<'_>>) -> Self {
        let Some(section) = section.filter(|node| node.is_mapping()) else {
            return Self::default();
        };
        let fal = mapping(section, "fal");
        let xai = mapping(section, "xai");
        let openrouter = mapping(section, "openrouter");
        Self {
            provider: string_or(field(section, "provider"), ""),
            model: string_or(field(section, "model"), ""),
            fal: VideoFalConfig {
                model: string_or(fal.and_then(|node| field(node, "model")), ""),
                base_url: string_or(fal.and_then(|node| field(node, "base_url")), ""),
            },
            xai: VideoXaiConfig {
                model: string_or(xai.and_then(|node| field(node, "model")), ""),
                base_url: string_or(xai.and_then(|node| field(node, "base_url")), ""),
            },
            openrouter: VideoOpenRouterConfig {
                model: string_or(openrouter.and_then(|node| field(node, "model")), ""),
                base_url: string_or(openrouter.and_then(|node| field(node, "base_url")), ""),
            },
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
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TtsElevenlabsConfig {
    pub voice_id: String,
    pub model_id: String,
    pub base_url: String,
    pub max_text_length: Option<usize>,
}

impl Default for TtsElevenlabsConfig {
    fn default() -> Self {
        Self {
            voice_id: "pNInz6obpgDQGcFmaJgB".to_owned(),
            model_id: "eleven_multilingual_v2".to_owned(),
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
}

impl Default for TtsXaiConfig {
    fn default() -> Self {
        Self {
            voice_id: "eve".to_owned(),
            language: "en".to_owned(),
            base_url: String::new(),
            auto_speech_tags: false,
            max_text_length: None,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TtsProviderConfig {
    pub model: String,
    pub voice_id: String,
    pub base_url: String,
    pub max_text_length: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TtsConfig {
    pub provider: String,
    pub speed: f64,
    pub openai: TtsOpenAiConfig,
    pub elevenlabs: TtsElevenlabsConfig,
    pub xai: TtsXaiConfig,
    pub gemini: TtsProviderConfig,
    pub minimax: TtsProviderConfig,
    pub mistral: TtsProviderConfig,
    pub edge: TtsProviderConfig,
    pub provider_max_text_length: Option<usize>,
}

impl Default for TtsConfig {
    fn default() -> Self {
        Self {
            provider: "edge".to_owned(),
            speed: 1.0,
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
        let openai = mapping(section, "openai");
        let elevenlabs = mapping(section, "elevenlabs");
        let xai = mapping(section, "xai");
        let gemini = mapping(section, "gemini");
        let minimax = mapping(section, "minimax");
        let mistral = mapping(section, "mistral");
        let edge = mapping(section, "edge");
        Self {
            provider: string_or(field(section, "provider"), &default.provider),
            speed: f64_or(field(section, "speed"), default.speed),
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
                max_text_length: text_len(minimax),
            },
            mistral: TtsProviderConfig {
                model: string_or(
                    mistral.and_then(|node| field(node, "model")),
                    &default.mistral.model,
                ),
                voice_id: string_or(
                    mistral.and_then(|node| field(node, "voice_id")),
                    &default.mistral.voice_id,
                ),
                base_url: string_or(mistral.and_then(|node| field(node, "base_url")), ""),
                max_text_length: text_len(mistral),
            },
            edge: TtsProviderConfig {
                voice_id: string_or(
                    edge.and_then(|node| field(node, "voice")),
                    &default.edge.voice_id,
                ),
                max_text_length: text_len(edge),
                ..TtsProviderConfig::default()
            },
            provider_max_text_length: None,
        }
    }

    /// Upstream `PROVIDER_MAX_TEXT_LENGTH` plus the ElevenLabs model table and config overrides.
    pub fn max_text_length(&self, provider: &str) -> usize {
        let provider_cfg = match provider {
            "openai" => self.openai.max_text_length,
            "elevenlabs" => self.elevenlabs.max_text_length,
            "xai" => self.xai.max_text_length,
            "gemini" => self.gemini.max_text_length,
            "minimax" => self.minimax.max_text_length,
            "mistral" => self.mistral.max_text_length,
            "edge" => self.edge.max_text_length,
            _ => None,
        };
        if let Some(limit) = provider_cfg {
            return limit;
        }
        match provider {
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
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct SttProviderConfig {
    pub model: String,
    pub language: String,
    pub base_url: String,
    pub max_text_length: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SttConfig {
    pub enabled: bool,
    pub provider: String,
    pub provider_configured: bool,
    pub language: String,
    pub prompt: String,
    pub local: SttProviderConfig,
    pub openai: SttOpenAiConfig,
    pub groq: SttProviderConfig,
    pub xai: SttProviderConfig,
    pub elevenlabs: SttProviderConfig,
    pub mistral: SttProviderConfig,
    pub deepinfra: SttProviderConfig,
}

impl Default for SttConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: "local".to_owned(),
            provider_configured: false,
            language: "en".to_owned(),
            prompt: "Hermes, Teknium, Nous Research, kanban".to_owned(),
            local: SttProviderConfig {
                model: "base".to_owned(),
                ..SttProviderConfig::default()
            },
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
        Self {
            enabled: bool_or(field(section, "enabled"), true),
            provider,
            provider_configured,
            language: string_or(field(section, "language"), &default.language),
            prompt: string_or(field(section, "prompt"), &default.prompt),
            local: SttProviderConfig {
                model: string_or(
                    local.and_then(|node| field(node, "model")),
                    &default.local.model,
                ),
                language: string_or(local.and_then(|node| field(node, "language")), ""),
                base_url: String::new(),
                max_text_length: None,
            },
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
            },
            groq: SttProviderConfig {
                model: string_or(
                    groq.and_then(|node| field(node, "model")),
                    &default.groq.model,
                ),
                language: string_or(groq.and_then(|node| field(node, "language")), ""),
                base_url: string_or(groq.and_then(|node| field(node, "base_url")), ""),
                max_text_length: None,
            },
            xai: SttProviderConfig {
                model: string_or(xai.and_then(|node| field(node, "model")), ""),
                language: string_or(xai.and_then(|node| field(node, "language")), ""),
                base_url: string_or(xai.and_then(|node| field(node, "base_url")), ""),
                max_text_length: None,
            },
            elevenlabs: SttProviderConfig {
                model: string_or(
                    elevenlabs.and_then(|node| field(node, "model_id")),
                    &default.elevenlabs.model,
                ),
                language: string_or(elevenlabs.and_then(|node| field(node, "language_code")), ""),
                base_url: string_or(elevenlabs.and_then(|node| field(node, "base_url")), ""),
                max_text_length: None,
            },
            mistral: SttProviderConfig {
                model: string_or(
                    mistral.and_then(|node| field(node, "model")),
                    &default.mistral.model,
                ),
                language: string_or(mistral.and_then(|node| field(node, "language")), ""),
                base_url: string_or(mistral.and_then(|node| field(node, "base_url")), ""),
                max_text_length: None,
            },
            deepinfra: SttProviderConfig {
                model: string_or(deepinfra.and_then(|node| field(node, "model")), ""),
                language: string_or(deepinfra.and_then(|node| field(node, "language")), ""),
                base_url: string_or(deepinfra.and_then(|node| field(node, "base_url")), ""),
                max_text_length: None,
            },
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
        assert_eq!(config.tts.openai.model, "gpt-4o-mini-tts");
        assert_eq!(config.tts.openai.voice, "alloy");
        assert_eq!(config.stt.provider, "local");
        assert!(!config.stt.provider_configured);
        assert_eq!(config.stt.openai.model, "whisper-1");
        assert_eq!(config.stt.openai.timeout_secs, 60);
        assert_eq!(config.vision.provider, "auto");
        assert_eq!(config.vision.timeout_secs, 120);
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
        assert_eq!(config.vision_section.embed_target_bytes, Some(4096));
        assert_eq!(allow_private_urls(document).unwrap(), Some(true));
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
}
