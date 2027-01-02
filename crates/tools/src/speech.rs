//! The model-facing `text_to_speech` and `transcribe_audio` tools.
//!
//! Ports the bounded OpenAI-compatible speech paths of `tools/tts_tool.py` and
//! `speech/synthesis/*`, plus the cloud transcription pipeline of
//! `speech/transcription/transcriber.py` and `speech/transcription/cloud.py` at
//! `403e21026342e4fb5856fee10926213e10b9e678`. Provider endpoints, models, voices and
//! credentials come from `tts.*` / `stt.*` config and the legacy environment variables, so
//! loopback fake servers are first-class in tests. Output paths enforce the shared credential,
//! traversal and `MEDIA:` directive policy; audio files are written atomically.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_config::media::{CommandProviderConfig, SttConfig, TtsConfig};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::command_runner::{CommandRunner, ProcessCommandRunner};
use crate::media::{self, pretty, tool_error};
use crate::media_providers::{
    self, EnvManagedGateway, ManagedGateway, MediaProviderRegistry, SttRequest, TtsProvider,
    TtsRequest,
};
use crate::speech_audio::{self, FfmpegSttAudioProcessor, SttAudioProcessor};
use crate::speech_command;
use crate::speech_delivery;
use crate::speech_local;
use crate::speech_tags::{self, AuxiliarySpeechTagRewriter, SpeechTagRewriter};
use crate::speech_text;

pub const TTS_TOOL: &str = "text_to_speech";
pub const TRANSCRIBE_TOOL: &str = "transcribe_audio";
pub const DEFAULT_TTS_PROVIDER: &str = "edge";
const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_ELEVENLABS_BASE_URL: &str = "https://api.elevenlabs.io";
const DEFAULT_XAI_BASE_URL: &str = "https://api.x.ai/v1";
const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
const DEFAULT_MINIMAX_GLOBAL_URL: &str = "https://api.minimax.io/v1/t2a_v2";
const DEFAULT_MINIMAX_CN_URL: &str = "https://api.minimaxi.com/v1/t2a_v2";
const DEFAULT_GROQ_BASE_URL: &str = "https://api.groq.com/openai/v1";
const DEFAULT_XAI_STT_BASE_URL: &str = "https://api.x.ai/v1";
const DEFAULT_ELEVENLABS_STT_BASE_URL: &str = "https://api.elevenlabs.io/v1";
const DEFAULT_MISTRAL_BASE_URL: &str = "https://api.mistral.ai/v1";
const TTS_BODY_LIMIT: usize = 16 * 1024 * 1024;
const MAX_AUDIO_UPLOAD: u64 = 25 * 1024 * 1024;

const SUPPORTED_AUDIO_FORMATS: [&str; 13] = [
    ".aac", ".caf", ".flac", ".m4a", ".mp3", ".mp4", ".mpeg", ".mpga", ".oga", ".ogg", ".opus",
    ".wav", ".webm",
];
const SUPPORTED_AUDIO_DISPLAY: &str =
    ".aac, .caf, .flac, .m4a, .mp3, .mp4, .mpeg, .mpga, .oga, .ogg, .opus, .wav, .webm";

static VOICE_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9]{8,64}$").expect("voice id regex"));
static ASR_TEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?is)\s*language\s+[\w.-]+(?:\s*<audio_language>[^<]*</audio_language>)?\s*<asr_text>\s*(.*)",
    )
    .expect("asr text regex")
});

fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|parsed| {
        parsed.host_str().is_some_and(|host| {
            matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") || host.starts_with("127.")
        })
    })
}

fn error_json(message: &str) -> String {
    tool_error(message, Some(false))
}

fn request_error(error: reqwest::Error) -> String {
    if error.is_timeout() {
        "request timed out".to_owned()
    } else {
        format!("{}", error.without_url())
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| format!("{}", error))?;
    }
    let temporary = path.with_file_name(format!(
        ".{}.{}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("audio"),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&temporary, bytes).map_err(|error| format!("{}", error))?;
    std::fs::rename(&temporary, path).map_err(|error| {
        let _ = std::fs::remove_file(&temporary);
        format!("{}", error)
    })
}

fn clean_spoken_text(text: &str) -> String {
    speech_text::strip_markdown_for_tts(text)
}

/// Split normalized text into ordered chunks under `max_chars` without dropping content.
pub fn split_text_for_tts(text: &str, max_chars: usize) -> Vec<String> {
    let cap = if max_chars == 0 { 4000 } else { max_chars };
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return Vec::new();
    }
    if normalized.chars().count() <= cap {
        return vec![normalized];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    for word in normalized.split_whitespace() {
        let word_chars = word.chars().count();
        if word_chars > cap {
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            let chars: Vec<char> = word.chars().collect();
            for slice in chars.chunks(cap) {
                chunks.push(slice.iter().collect());
            }
            continue;
        }
        let candidate_len = current.chars().count() + usize::from(!current.is_empty()) + word_chars;
        if !current.is_empty() && candidate_len > cap {
            chunks.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

pub struct TextToSpeech {
    profile: PathBuf,
    providers: Arc<MediaProviderRegistry>,
    managed_gateway: Arc<dyn ManagedGateway>,
    command_runner: Arc<dyn CommandRunner>,
    tag_rewriter: Arc<dyn SpeechTagRewriter>,
    sleeper: Arc<dyn media::MediaSleeper>,
    delivery_processor: Option<Arc<dyn speech_delivery::AudioPostProcessor>>,
    delivery_platform: Option<String>,
}

impl TextToSpeech {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            providers: Arc::new(MediaProviderRegistry::new()),
            managed_gateway: Arc::new(EnvManagedGateway),
            command_runner: Arc::new(ProcessCommandRunner),
            tag_rewriter: Arc::new(AuxiliarySpeechTagRewriter::new(profile, None)),
            sleeper: Arc::new(media::TokioSleeper),
            delivery_processor: None,
            delivery_platform: None,
        }
    }

    pub fn with_providers(&self, providers: Arc<MediaProviderRegistry>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers,
            managed_gateway: Arc::clone(&self.managed_gateway),
            command_runner: Arc::clone(&self.command_runner),
            tag_rewriter: Arc::clone(&self.tag_rewriter),
            sleeper: Arc::clone(&self.sleeper),
            delivery_processor: self.delivery_processor.clone(),
            delivery_platform: self.delivery_platform.clone(),
        }
    }

    pub fn with_managed_gateway(&self, gateway: Arc<dyn ManagedGateway>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: gateway,
            command_runner: Arc::clone(&self.command_runner),
            tag_rewriter: Arc::clone(&self.tag_rewriter),
            sleeper: Arc::clone(&self.sleeper),
            delivery_processor: self.delivery_processor.clone(),
            delivery_platform: self.delivery_platform.clone(),
        }
    }

    pub fn with_command_runner(&self, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: Arc::clone(&self.managed_gateway),
            command_runner: runner,
            tag_rewriter: Arc::clone(&self.tag_rewriter),
            sleeper: Arc::clone(&self.sleeper),
            delivery_processor: self.delivery_processor.clone(),
            delivery_platform: self.delivery_platform.clone(),
        }
    }

    pub fn with_tag_rewriter(&self, rewriter: Arc<dyn SpeechTagRewriter>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: Arc::clone(&self.managed_gateway),
            command_runner: Arc::clone(&self.command_runner),
            tag_rewriter: rewriter,
            sleeper: Arc::clone(&self.sleeper),
            delivery_processor: self.delivery_processor.clone(),
            delivery_platform: self.delivery_platform.clone(),
        }
    }

    /// Inject the managed-audio 429 backoff sleeper (deterministic tests avoid real sleeps).
    pub fn with_sleeper(&self, sleeper: Arc<dyn media::MediaSleeper>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: Arc::clone(&self.managed_gateway),
            command_runner: Arc::clone(&self.command_runner),
            tag_rewriter: Arc::clone(&self.tag_rewriter),
            sleeper,
            delivery_processor: self.delivery_processor.clone(),
            delivery_platform: self.delivery_platform.clone(),
        }
    }

    /// Inject the audio post-processing seam (ffmpeg concat/Opus conversion).
    pub fn with_delivery_processor(
        &self,
        processor: Arc<dyn speech_delivery::AudioPostProcessor>,
    ) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: Arc::clone(&self.managed_gateway),
            command_runner: Arc::clone(&self.command_runner),
            tag_rewriter: Arc::clone(&self.tag_rewriter),
            sleeper: Arc::clone(&self.sleeper),
            delivery_processor: Some(processor),
            delivery_platform: self.delivery_platform.clone(),
        }
    }

    /// Pin the destination platform for voice-bubble Opus conversion/delivery profiles
    /// (defaults to `HERMES_SESSION_PLATFORM` from the profile environment).
    pub fn with_delivery_platform(&self, platform: Option<String>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: Arc::clone(&self.managed_gateway),
            command_runner: Arc::clone(&self.command_runner),
            tag_rewriter: Arc::clone(&self.tag_rewriter),
            sleeper: Arc::clone(&self.sleeper),
            delivery_processor: self.delivery_processor.clone(),
            delivery_platform: platform,
        }
    }

    pub fn with_seams(
        &self,
        providers: Arc<MediaProviderRegistry>,
        gateway: Arc<dyn ManagedGateway>,
        command_runner: Arc<dyn CommandRunner>,
    ) -> Self {
        Self {
            profile: self.profile.clone(),
            providers,
            managed_gateway: gateway,
            command_runner,
            tag_rewriter: Arc::clone(&self.tag_rewriter),
            sleeper: Arc::clone(&self.sleeper),
            delivery_processor: self.delivery_processor.clone(),
            delivery_platform: self.delivery_platform.clone(),
        }
    }

    pub fn available(profile: &Path) -> bool {
        let config = media::media_config(profile).tts;
        let provider = tts_provider(&config).to_ascii_lowercase();
        if !config.edge.command.trim().is_empty() {
            return true;
        }
        if provider != "edge" && !provider.is_empty() {
            return true;
        }
        if media_providers::enabled_media_plugin(
            profile,
            media_providers::MediaPluginKind::Tts,
            &provider,
        ) {
            return true;
        }
        media::profile_env(profile, "OPENAI_API_KEY").is_some()
            || media::profile_env(profile, "ELEVENLABS_API_KEY").is_some()
            || media::profile_env(profile, "XAI_API_KEY").is_some()
            || media::profile_env(profile, "GEMINI_API_KEY").is_some()
            || media::profile_env(profile, "GOOGLE_API_KEY").is_some()
            || media::profile_env(profile, "MISTRAL_API_KEY").is_some()
            || media::profile_env(profile, "DEEPINFRA_API_KEY").is_some()
    }

    pub fn definition(&self) -> Value {
        let config = media::media_config(&self.profile).tts;
        let provider = tts_provider(&config);
        let elevenlabs = provider == "elevenlabs";
        let mut properties = Map::new();
        properties.insert(
            "text".to_owned(),
            json!({
                "type": "string",
                "description": "The text to convert to speech. Provider-specific per-request character caps apply automatically (OpenAI 4096, xAI 15000, MiniMax 10000, ElevenLabs 5k-40k depending on model); longer input is split into ordered chunks without silent truncation."
            }),
        );
        properties.insert(
            "output_path".to_owned(),
            json!({
                "type": "string",
                "description": format!(
                    "Optional custom file path to save the audio. Defaults to {}/cache/audio/<timestamp>.mp3",
                    self.profile.display()
                )
            }),
        );
        properties.insert(
            "speed".to_owned(),
            json!({
                "type": "number",
                "description": "Playback speed multiplier. 1.0 = normal, 0.5 = very slow (language learning), 2.0 = fast. Overrides the speed configured in config.yaml.",
                "minimum": 0.25,
                "maximum": 4.0
            }),
        );
        properties.insert(
            "instructions".to_owned(),
            json!({
                "type": "string",
                "description": "Optional voice-design guidance: tone, emotion, pacing, accent, whispering, impressions (e.g. 'Speak in a cheerful, excited whisper'). Forwarded to the OpenAI backend (gpt-4o-mini-tts and OpenAI-compatible voice-design servers). Silently ignored by backends that don't support it."
            }),
        );
        let mut description = "Convert text to speech audio. Returns a MEDIA: path that the platform delivers as native audio. Compatible providers render as a voice bubble on Telegram; otherwise audio is sent as a regular attachment. In CLI mode, saves to ~/voice-memos/. ".to_owned();
        if elevenlabs {
            properties.insert(
                "voice_id".to_owned(),
                json!({
                    "type": "string",
                    "description": "ElevenLabs voice for this audio (a voice_id from find_voices). Omit to use the user's configured voice."
                }),
            );
            properties.insert(
                "find_voices".to_owned(),
                json!({
                    "type": "object",
                    "description": "Search voices instead of speaking (text is then not needed). Returns a page of voices with voice_id, labels, description and preview_url; pass next_page back as page. source 'library' (default) = the public Voice Library, most-used first, usable directly by voice_id; 'account' = the user's own voices. The library search matches words in names and descriptions literally: when a role word finds nothing, describe the sound instead with gender/age and use_case 'characters_animation'. You can't hear voices: choose from labels and description, and give the user preview_url links when the pick matters.",
                    "properties": {
                        "query": {"type": "string", "description": "Free-text search, e.g. 'orc' or 'gravelly old'."},
                        "source": {"type": "string", "enum": ["library", "account"]},
                        "gender": {"type": "string"},
                        "age": {"type": "string"},
                        "accent": {"type": "string"},
                        "language": {"type": "string"},
                        "use_case": {"type": "string"},
                        "sort": {"type": "string", "enum": ["usage_character_count_1y", "trending", "cloned_by_count", "created_date"]},
                        "page": {"type": "string"},
                        "page_size": {"type": "integer"}
                    }
                }),
            );
            description.push_str("The provider is user-configured (ElevenLabs); pick a voice per call with voice_id, found with find_voices (one character per voice, e.g. for game NPCs).");
        } else {
            description.push_str("Voice and provider are user-configured (built-in providers like edge/openai or custom command providers under tts.providers.<name>), not model-selected.");
        }
        json!({
            "name": TTS_TOOL,
            "description": description,
            "parameters": {
                "type": "object",
                "properties": Value::Object(properties),
                "required": if elevenlabs { json!([]) } else { json!(["text"]) }
            }
        })
    }

    pub async fn invoke(&self, arguments: &Value) -> String {
        if let Some(find) = arguments.get("find_voices")
            && !find.is_null()
        {
            return self.find_voices(find).await;
        }
        let text_input = arguments.get("text").and_then(Value::as_str).unwrap_or("");
        if text_input.trim().is_empty() {
            return error_json("Text is required");
        }
        let text = clean_spoken_text(text_input);
        if text.is_empty() {
            return error_json("Text is empty after TTS cleanup");
        }
        let config = media::media_config(&self.profile).tts;
        let mut provider = tts_provider(&config);
        let output_path = arguments
            .get("output_path")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned);
        if let Some(path) = &output_path
            && let Err(error) = media::validate_audio_output_path(&self.profile, path)
        {
            return error_json(&format!("TTS configuration error ({provider}): {error}"));
        }
        // Per-call ElevenLabs voice override (ignored on other providers).
        let mut elevenlabs_voice = config.elevenlabs.voice_id.clone();
        if let Some(voice_id) = arguments
            .get("voice_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            && provider == "elevenlabs"
        {
            if !VOICE_ID.is_match(voice_id) {
                return error_json(&format!(
                    "Invalid ElevenLabs voice_id {voice_id:?}: use a voice_id returned by find_voices."
                ));
            }
            elevenlabs_voice = voice_id.to_owned();
        }
        let speed = arguments
            .get("speed")
            .and_then(Value::as_f64)
            .map(|value| value.clamp(0.25, 4.0))
            .unwrap_or(config.speed.clamp(0.25, 4.0));
        let instructions = arguments
            .get("instructions")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let selection = media_providers::selection_name(&config.provider, config.use_gateway);
        let managed_tts = selection.as_deref() == Some(media_providers::NOUS_MANAGED_PROVIDER);
        if provider == "nous" || managed_tts {
            provider = "openai".to_owned();
        }
        let is_builtin = media_providers::BUILTIN_TTS_PROVIDERS.contains(&provider.as_str());
        let command_config: Option<CommandProviderConfig> = if !is_builtin {
            config
                .providers
                .get(&provider)
                .filter(|entry| entry.is_command())
                .cloned()
        } else {
            None
        };
        let plugin_provider = if !is_builtin && command_config.is_none() {
            self.providers.tts(&provider)
        } else {
            None
        };
        let edge_command = if provider == "edge" || provider.is_empty() {
            if config.edge.command.trim().is_empty() {
                return error_json(
                    "No TTS provider available. Enable Edge TTS with: pip install edge-tts or run 'hermes setup tts' and choose a local provider; or configure tts.provider: openai/elevenlabs/xai/gemini/minimax.",
                );
            }
            Some(config.edge.command.clone())
        } else {
            None
        };
        let platform = self
            .delivery_platform
            .clone()
            .or_else(|| media::profile_env(&self.profile, "HERMES_SESSION_PLATFORM"))
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let want_opus = speech_delivery::wants_opus_voice(&platform);
        let delivery_profile =
            speech_delivery::resolve_audio_delivery_profile(Some(&platform), &config);
        let default_extension = command_config
            .as_ref()
            .map(|entry| speech_command::command_tts_output_format(entry, None))
            .unwrap_or_else(|| {
                if want_opus && speech_delivery::NATIVE_OPUS_PROVIDERS.contains(&provider.as_str())
                {
                    "ogg".to_owned()
                } else {
                    "mp3".to_owned()
                }
            });
        let base_path =
            match resolve_output_path(&self.profile, output_path.as_deref(), &default_extension) {
                Ok(path) => path,
                Err(error) => return error_json(&error),
            };
        let max_len = match &command_config {
            Some(entry) => entry
                .max_text_length
                .unwrap_or(speech_command::DEFAULT_COMMAND_TTS_MAX_TEXT_LENGTH),
            None => config.max_text_length(&provider),
        };
        let chunks = split_text_for_tts(&text, max_len);
        if chunks.is_empty() {
            return error_json("Text is required");
        }
        let extension = base_path
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("mp3")
            .to_owned();
        let processor: Arc<dyn speech_delivery::AudioPostProcessor> =
            self.delivery_processor.clone().unwrap_or_else(|| {
                Arc::new(speech_delivery::FfmpegAudioPostProcessor::new(
                    &self.profile,
                    Arc::clone(&self.command_runner),
                ))
            });
        let voice_kind = if let Some(entry) = command_config.as_ref() {
            speech_delivery::VoiceDeliveryKind::Command {
                voice_compatible: entry.voice_compatible,
            }
        } else if let Some(plugin) = plugin_provider.as_ref() {
            speech_delivery::VoiceDeliveryKind::Plugin {
                voice_compatible: plugin.voice_compatible(),
            }
        } else {
            speech_delivery::VoiceDeliveryKind::Builtin
        };
        let mut generated: Vec<PathBuf> = Vec::new();
        let mut encoded_paths: Vec<PathBuf> = Vec::new();
        let mut chunk_voice_flags: Vec<bool> = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let target = if chunks.len() > 1 {
                base_path.with_file_name(format!(
                    "{}.chunk{:03}.{}",
                    base_path
                        .file_stem()
                        .and_then(|stem| stem.to_str())
                        .unwrap_or("tts"),
                    index + 1,
                    extension
                ))
            } else {
                base_path.clone()
            };
            let result = self
                .synthesize(
                    provider.as_str(),
                    chunk,
                    &target,
                    &config,
                    speed,
                    instructions.as_deref(),
                    &elevenlabs_voice,
                    managed_tts,
                    command_config.as_ref(),
                    plugin_provider.clone(),
                    edge_command.as_deref(),
                )
                .await;
            match result {
                Ok(()) => {
                    generated.push(target.clone());
                    let repaired =
                        speech_delivery::repair_ogg_container(&target, processor.as_ref()).await;
                    if repaired != target {
                        generated.push(repaired.clone());
                    }
                    let (final_chunk, chunk_voice) = speech_delivery::finalize_voice_delivery(
                        repaired,
                        provider.as_str(),
                        voice_kind,
                        want_opus,
                        processor.as_ref(),
                    )
                    .await;
                    if final_chunk != target {
                        generated.push(final_chunk.clone());
                    }
                    encoded_paths.push(final_chunk);
                    chunk_voice_flags.push(chunk_voice);
                }
                Err(error) => {
                    for path in &generated {
                        let _ = std::fs::remove_file(path);
                    }
                    return error_json(&format!(
                        "TTS chunk {} failed ({provider}): {error}",
                        index + 1
                    ));
                }
            }
        }
        let voice_compatible =
            !chunk_voice_flags.is_empty() && chunk_voice_flags.iter().all(|flag| *flag);
        let first_extension = encoded_paths
            .first()
            .and_then(|path| path.extension())
            .and_then(|value| value.to_str())
            .unwrap_or(&extension);
        let delivery_base = base_path.with_extension(first_extension);
        let (final_paths, combined_chunks) = match speech_delivery::build_audio_delivery_files(
            &encoded_paths,
            &delivery_base,
            &delivery_profile,
            voice_compatible,
            processor.as_ref(),
        )
        .await
        {
            Ok(result) => result,
            Err(error) => {
                for path in &generated {
                    let _ = std::fs::remove_file(path);
                }
                return error_json(&format!("TTS delivery error ({provider}): {error}"));
            }
        };
        let final_strings: Vec<String> = final_paths
            .iter()
            .map(|path| path.display().to_string())
            .collect();
        for path in &generated {
            let is_final = final_paths.iter().any(|final_path| {
                std::path::absolute(final_path).ok() == std::path::absolute(path).ok()
                    && std::path::absolute(path).is_ok()
            });
            if !is_final {
                let _ = std::fs::remove_file(path);
            }
        }
        let mut media_tag = final_strings
            .iter()
            .map(|path| format!("MEDIA:{path}"))
            .collect::<Vec<_>>()
            .join("\n");
        if voice_compatible {
            media_tag = format!("[[audio_as_voice]]\n{media_tag}");
        }
        let mut payload = json!({
            "success": true,
            "file_path": final_strings.first().cloned().unwrap_or_default(),
            "file_paths": final_strings,
            "media_tag": media_tag,
            "provider": provider,
            "voice_compatible": voice_compatible,
            "chunk_count": chunks.len(),
            "delivery_file_count": final_strings.len(),
            "combined_chunks": combined_chunks,
            "delivery_profile": {
                "platform": delivery_profile.platform,
                "max_file_bytes": delivery_profile.max_file_bytes,
                "target_file_bytes": delivery_profile.target_file_bytes()
            }
        });
        media::redact_value(&mut payload);
        pretty(&payload)
    }

    #[allow(clippy::too_many_arguments)]
    async fn synthesize(
        &self,
        provider: &str,
        text: &str,
        target: &Path,
        config: &TtsConfig,
        speed: f64,
        instructions: Option<&str>,
        elevenlabs_voice: &str,
        managed: bool,
        command_config: Option<&CommandProviderConfig>,
        plugin_provider: Option<Arc<dyn TtsProvider>>,
        edge_command: Option<&str>,
    ) -> Result<(), String> {
        let extension = target
            .extension()
            .and_then(|ext| ext.to_str())
            .unwrap_or("mp3")
            .to_ascii_lowercase();
        if let Some(command) = command_config {
            return speech_command::synthesize_command_tts(
                self.command_runner.as_ref(),
                &self.profile,
                provider,
                command,
                speed,
                text,
                target,
            )
            .await;
        }
        if let Some(plugin) = plugin_provider {
            let request = TtsRequest {
                text: text.to_owned(),
                output_path: target.to_path_buf(),
                voice: None,
                model: None,
                speed: Some(speed),
                format: extension.clone(),
                instructions: instructions.map(str::to_owned),
            };
            let returned = plugin
                .synthesize(request)
                .await
                .map_err(|error| format!("Provider '{}' error: {error}", plugin.name()))?;
            let returned_path = PathBuf::from(returned.trim());
            if !returned.trim().is_empty() && returned_path != target && returned_path.is_file() {
                let bytes = std::fs::read(&returned_path)
                    .map_err(|error| format!("read plugin TTS output: {error}"))?;
                write_atomic(target, &bytes)?;
            }
            let size = std::fs::metadata(target)
                .map(|metadata| metadata.len())
                .unwrap_or(0);
            if size == 0 {
                return Err(format!(
                    "TTS plugin '{}' produced no output at {}",
                    plugin.name(),
                    target.display()
                ));
            }
            return Ok(());
        }
        if let Some(template) = edge_command {
            let command = CommandProviderConfig {
                command: template.to_owned(),
                voice: Some(config.edge.voice_id.clone()),
                speed: config.edge.speed.or(Some(speed)),
                ..CommandProviderConfig::default()
            };
            return speech_command::synthesize_command_tts(
                self.command_runner.as_ref(),
                &self.profile,
                "edge",
                &command,
                speed,
                text,
                target,
            )
            .await;
        }
        if matches!(provider, "neutts" | "kittentts" | "piper") {
            return speech_local::synthesize_local_tts(
                self.command_runner.as_ref(),
                &self.profile,
                provider,
                config,
                speed,
                text,
                target,
            )
            .await;
        }
        let bytes = match provider {
            "openai" => {
                self.openai_speech(text, &extension, config, speed, instructions, managed)
                    .await?
            }
            "elevenlabs" => {
                self.elevenlabs_speech(text, &extension, config, elevenlabs_voice)
                    .await?
            }
            "xai" => self.xai_speech(text, &extension, config, speed).await?,
            "gemini" => self.gemini_speech(text, config).await?,
            "minimax" => self.minimax_speech(text, config).await?,
            "mistral" => self.mistral_speech(text, &extension, config).await?,
            "deepinfra" => {
                self.deepinfra_speech(text, &extension, config, speed)
                    .await?
            }
            other => {
                return Err(format!(
                    "TTS provider '{other}' is not available in this port. Configure a built-in provider (openai, elevenlabs, xai, gemini, minimax, mistral, deepinfra, edge command) via `hermes tools` → TTS."
                ));
            }
        };
        if bytes.is_empty() {
            return Err(format!(
                "TTS generation produced no output (provider: {provider})"
            ));
        }
        write_atomic(target, &bytes)
    }

    async fn openai_speech(
        &self,
        text: &str,
        extension: &str,
        config: &TtsConfig,
        speed: f64,
        instructions: Option<&str>,
        managed: bool,
    ) -> Result<Vec<u8>, String> {
        let (base_url, api_key, managed_gateway) = if managed {
            let route = media_providers::resolve_openai_audio_gateway(
                &self.profile,
                "tts",
                Some(media_providers::NOUS_MANAGED_PROVIDER),
                self.managed_gateway.as_ref(),
            )?
            .ok_or_else(|| {
                media_providers::selection_error(
                    "tts",
                    media_providers::NOUS_MANAGED_PROVIDER,
                    "the Nous Tool Gateway is not available (not entitled or unreachable)",
                )
            })?;
            (route.v1_origin(), route.user_token, true)
        } else {
            let base_url = media::endpoint_override(
                &self.profile,
                &config.openai.base_url,
                &["TTS_OPENAI_BASE_URL", "OPENAI_BASE_URL"],
                DEFAULT_OPENAI_BASE_URL,
            );
            let api_key = media::resolve_secret(
                &self.profile,
                &config.openai.api_key,
                &config.openai.key_env,
                &["VOICE_TOOLS_OPENAI_KEY", "OPENAI_API_KEY"],
            )
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
            .ok_or_else(|| {
                "Neither tts.openai.api_key in config nor VOICE_TOOLS_OPENAI_KEY/OPENAI_API_KEY is set"
                    .to_owned()
            })?;
            (base_url, api_key, false)
        };
        let mut model = config.openai.model.clone();
        if managed_gateway
            && config.openai.base_url.trim().is_empty()
            && !matches!(model.as_str(), "gpt-4o-mini-tts" | "tts-1" | "tts-1-hd")
        {
            model = "gpt-4o-mini-tts".to_owned();
        }
        let response_format = match extension {
            "ogg" => "opus",
            "wav" => "wav",
            "flac" => "flac",
            _ => "mp3",
        };
        let build_body = |format: &str| {
            let mut body = Map::new();
            body.insert("model".to_owned(), json!(model));
            body.insert("voice".to_owned(), json!(config.openai.voice));
            body.insert("input".to_owned(), json!(text));
            body.insert("response_format".to_owned(), json!(format));
            if (speed - 1.0).abs() > f64::EPSILON {
                body.insert("speed".to_owned(), json!(speed));
            }
            if let Some(instructions) = instructions {
                body.insert("instructions".to_owned(), json!(instructions));
            }
            if !config.openai.language.trim().is_empty() {
                body.insert("lang_code".to_owned(), json!(config.openai.language.trim()));
            }
            if !config.openai.consent_attestation.trim().is_empty() {
                body.insert(
                    "consent_attestation".to_owned(),
                    json!(config.openai.consent_attestation.trim()),
                );
            }
            Value::Object(body)
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| error.to_string())?;
        let mut current_format = response_format;
        let mut retried_opus = false;
        let mut retried_rate_limit = false;
        for _ in 0..4 {
            let response = client
                .post(format!("{base_url}/audio/speech"))
                .bearer_auth(&api_key)
                .header("x-idempotency-key", uuid::Uuid::new_v4().to_string())
                .json(&build_body(current_format))
                .send()
                .await
                .map_err(request_error)?;
            let status = response.status();
            let retry_after_header = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);
            let bytes = media::read_body_bounded(response, TTS_BODY_LIMIT).await?;
            if status.is_success() {
                return Ok(bytes);
            }
            let body_text = String::from_utf8_lossy(&bytes);
            if managed_gateway
                && status.as_u16() == 429
                && !retried_rate_limit
                && let Some(delay) = media_providers::managed_audio_retry_delay(
                    retry_after_header.as_deref(),
                    &body_text,
                )
            {
                retried_rate_limit = true;
                self.sleeper.sleep(delay).await;
                continue;
            }
            let detail = if managed_gateway {
                self.managed_gateway
                    .translate_error("openai-audio", status.as_u16(), &body_text)
                    .unwrap_or_else(|| media::error_detail(&bytes))
            } else {
                media::error_detail(&bytes)
            };
            // Several OpenAI-compatible servers reject opus; retry once as mp3.
            if !retried_opus
                && current_format == "opus"
                && matches!(status.as_u16(), 400 | 422)
                && detail.to_ascii_lowercase().contains("response_format")
            {
                retried_opus = true;
                current_format = "mp3";
                continue;
            }
            return Err(format!(
                "OpenAI TTS failed (HTTP {}): {detail}",
                status.as_u16()
            ));
        }
        Err("OpenAI TTS failed after retries".to_owned())
    }

    async fn elevenlabs_speech(
        &self,
        text: &str,
        extension: &str,
        config: &TtsConfig,
        voice: &str,
    ) -> Result<Vec<u8>, String> {
        let base_url = media::endpoint_override(
            &self.profile,
            &config.elevenlabs.base_url,
            &["ELEVENLABS_BASE_URL"],
            DEFAULT_ELEVENLABS_BASE_URL,
        );
        let api_key = media::resolve_secret(&self.profile, "", "", &["ELEVENLABS_API_KEY"])
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
            .ok_or_else(|| {
                "ELEVENLABS_API_KEY not set. Get one at https://elevenlabs.io/".to_owned()
            })?;
        let output_format = if extension == "ogg" {
            "opus_48000_64"
        } else {
            "mp3_44100_128"
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .post(format!("{base_url}/v1/text-to-speech/{voice}"))
            .query(&[("output_format", output_format)])
            .header("xi-api-key", api_key)
            .json(&json!({"text": text, "model_id": config.elevenlabs.model_id}))
            .send()
            .await
            .map_err(request_error)?;
        let status = response.status();
        let bytes = media::read_body_bounded(response, TTS_BODY_LIMIT).await?;
        if !status.is_success() {
            return Err(format!(
                "ElevenLabs TTS failed (HTTP {}): {}",
                status.as_u16(),
                media::error_detail(&bytes)
            ));
        }
        Ok(bytes)
    }

    async fn xai_speech(
        &self,
        text: &str,
        extension: &str,
        config: &TtsConfig,
        speed: f64,
    ) -> Result<Vec<u8>, String> {
        let tagged;
        let text = if config.xai.auto_speech_tags {
            tagged =
                speech_tags::apply_xai_auto_speech_tags(text, self.tag_rewriter.as_ref()).await;
            tagged.as_str()
        } else {
            text
        };
        let base_url = media::endpoint_override(
            &self.profile,
            &config.xai.base_url,
            &["XAI_BASE_URL"],
            DEFAULT_XAI_BASE_URL,
        );
        let api_key = media::resolve_secret(&self.profile, "", "", &["XAI_API_KEY"])
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
            .ok_or_else(|| {
                "No xAI credentials found. Configure xAI OAuth in `hermes model` or set XAI_API_KEY."
                    .to_owned()
            })?;
        let codec = if extension == "wav" { "wav" } else { "mp3" };
        let mut payload = json!({
            "text": text,
            "voice_id": config.xai.voice_id,
            "language": config.xai.language
        });
        let sample_rate = config.xai.sample_rate;
        let bit_rate = config.xai.bit_rate;
        if codec != "mp3" || sample_rate != 24_000 || bit_rate != 128_000 {
            let mut output_format = serde_json::Map::new();
            output_format.insert("codec".to_owned(), json!(codec));
            if sample_rate > 0 {
                output_format.insert("sample_rate".to_owned(), json!(sample_rate));
            }
            if codec == "mp3" && bit_rate > 0 {
                output_format.insert("bit_rate".to_owned(), json!(bit_rate));
            }
            payload["output_format"] = Value::Object(output_format);
        }
        let xai_speed = speed.clamp(0.7, 1.5);
        if (xai_speed - 1.0).abs() > f64::EPSILON {
            payload["speed"] = json!(xai_speed);
        }
        let latency = config.xai.optimize_streaming_latency.clamp(0, 2);
        if latency != 0 {
            payload["optimize_streaming_latency"] = json!(latency);
        }
        if config.xai.text_normalization {
            payload["text_normalization"] = json!(true);
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .post(format!("{base_url}/tts"))
            .bearer_auth(api_key)
            .json(&payload)
            .send()
            .await
            .map_err(request_error)?;
        let status = response.status();
        let bytes = media::read_body_bounded(response, TTS_BODY_LIMIT).await?;
        if !status.is_success() {
            return Err(format!(
                "xAI TTS failed (HTTP {}): {}",
                status.as_u16(),
                media::error_detail(&bytes)
            ));
        }
        Ok(bytes)
    }

    async fn gemini_speech(&self, text: &str, config: &TtsConfig) -> Result<Vec<u8>, String> {
        let base_url = media::endpoint_override(
            &self.profile,
            &config.gemini.base_url,
            &["GEMINI_BASE_URL"],
            DEFAULT_GEMINI_BASE_URL,
        );
        let api_key =
            media::resolve_secret(&self.profile, "", "", &["GEMINI_API_KEY", "GOOGLE_API_KEY"])
                .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
                .ok_or_else(|| {
                    "GEMINI_API_KEY not set. Get one at https://aistudio.google.com/app/apikey"
                        .to_owned()
                })?;
        let model = if config.gemini.model.trim().is_empty() {
            "gemini-2.5-flash-preview-tts"
        } else {
            config.gemini.model.trim()
        };
        let persona = if config.gemini.persona_prompt_file.trim().is_empty() {
            String::new()
        } else {
            speech_tags::read_persona_prompt(&self.profile, &config.gemini.persona_prompt_file)
                .unwrap_or_default()
        };
        let script = if speech_tags::gemini_audio_tags_enabled(model, config.gemini.audio_tags) {
            speech_tags::rewrite_gemini_audio_tags(text, &persona, self.tag_rewriter.as_ref()).await
        } else {
            text.to_owned()
        };
        let prompt_text = speech_tags::compose_gemini_prompt(&script, &persona);
        let payload = json!({
            "contents": [{"parts": [{"text": prompt_text}]}],
            "generationConfig": {
                "responseModalities": ["AUDIO"],
                "speechConfig": {
                    "voiceConfig": {
                        "prebuiltVoiceConfig": {"voiceName": config.gemini.voice_id}
                    }
                }
            }
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .post(format!("{base_url}/models/{model}:generateContent"))
            .header("x-goog-api-key", api_key)
            .json(&payload)
            .send()
            .await
            .map_err(request_error)?;
        let status = response.status();
        let bytes = media::read_body_bounded(response, TTS_BODY_LIMIT).await?;
        if !status.is_success() {
            return Err(format!(
                "Gemini TTS API error (HTTP {}): {}",
                status.as_u16(),
                media::error_detail(&bytes)
            ));
        }
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "Gemini TTS response was not valid JSON".to_owned())?;
        let audio_b64 = parsed
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
            .and_then(|parts| {
                parts.iter().find_map(|part| {
                    part.pointer("/inlineData/data")
                        .or_else(|| part.pointer("/inline_data/data"))
                        .and_then(Value::as_str)
                })
            })
            .filter(|data| !data.is_empty())
            .ok_or_else(|| "Gemini TTS returned empty audio data".to_owned())?;
        let pcm = BASE64
            .decode(audio_b64)
            .map_err(|error| format!("Gemini TTS audio base64 failed: {error}"))?;
        Ok(wrap_pcm_as_wav(&pcm, 24000, 1, 2))
    }

    async fn minimax_speech(&self, text: &str, config: &TtsConfig) -> Result<Vec<u8>, String> {
        let endpoint = if !config.minimax.base_url.trim().is_empty() {
            config
                .minimax
                .base_url
                .trim()
                .trim_end_matches('/')
                .to_owned()
        } else if media::profile_env(&self.profile, "MINIMAX_CN_API_KEY").is_some()
            && media::profile_env(&self.profile, "MINIMAX_API_KEY").is_none()
        {
            DEFAULT_MINIMAX_CN_URL.to_owned()
        } else {
            DEFAULT_MINIMAX_GLOBAL_URL.to_owned()
        };
        let api_key = media::resolve_secret(
            &self.profile,
            "",
            "",
            &["MINIMAX_API_KEY", "MINIMAX_CN_API_KEY"],
        )
        .or_else(|| is_loopback(&endpoint).then(|| "not-needed".to_owned()))
        .ok_or_else(|| "MINIMAX_API_KEY not set for MiniMax TTS region 'global'".to_owned())?;
        let payload = json!({
            "model": config.minimax.model,
            "text": text,
            "voice_setting": {
                "voice_id": config.minimax.voice_id,
                "speed": 1.0,
                "vol": 1.0,
                "pitch": 0,
                "emotion": "neutral"
            },
            "audio_setting": {
                "sample_rate": 32000,
                "bitrate": 128000,
                "format": "mp3",
                "channel": 1
            }
        });
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .post(&endpoint)
            .bearer_auth(api_key)
            .json(&payload)
            .send()
            .await
            .map_err(request_error)?;
        let status = response.status();
        let bytes = media::read_body_bounded(response, TTS_BODY_LIMIT).await?;
        if !status.is_success() {
            return Err(format!(
                "MiniMax TTS failed (HTTP {}): {}",
                status.as_u16(),
                media::error_detail(&bytes)
            ));
        }
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "MiniMax TTS response was not valid JSON".to_owned())?;
        let status_code = parsed
            .pointer("/base_resp/status_code")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if status_code != 0 {
            let message = parsed
                .pointer("/base_resp/status_msg")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            return Err(format!(
                "MiniMax TTS API error (code {status_code}): {message}"
            ));
        }
        let hex_audio = parsed
            .pointer("/data/audio")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "MiniMax TTS returned empty audio data".to_owned())?;
        hex_decode(hex_audio)
    }

    async fn mistral_speech(
        &self,
        text: &str,
        extension: &str,
        config: &TtsConfig,
    ) -> Result<Vec<u8>, String> {
        let base_url = media::endpoint_override(
            &self.profile,
            &config.mistral.base_url,
            &["MISTRAL_BASE_URL", "MISTRAL_API_BASE_URL"],
            DEFAULT_MISTRAL_BASE_URL,
        );
        let api_key = media::resolve_secret(&self.profile, "", "", &["MISTRAL_API_KEY"])
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
            .ok_or_else(|| {
                "MISTRAL_API_KEY not set. Get one at https://console.mistral.ai/".to_owned()
            })?;
        let model = if config.mistral.model.trim().is_empty() {
            "voxtral-mini-tts-2603"
        } else {
            config.mistral.model.trim()
        };
        let voice = if config.mistral.voice_id.trim().is_empty() {
            "c69964a6-ab8b-4f8a-9465-ec0925096ec8"
        } else {
            config.mistral.voice_id.trim()
        };
        let response_format = match extension {
            "ogg" => "opus",
            "wav" => "wav",
            "flac" => "flac",
            _ => "mp3",
        };
        let url = if base_url.ends_with("/v1") {
            format!("{base_url}/audio/speech")
        } else {
            format!("{base_url}/v1/audio/speech")
        };
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .post(&url)
            .bearer_auth(&api_key)
            .json(&json!({
                "model": model,
                "input": text,
                "voice_id": voice,
                "response_format": response_format
            }))
            .send()
            .await
            .map_err(|error| format!("Mistral TTS failed: {}", request_error(error)))?;
        let status = response.status();
        let bytes = media::read_body_bounded(response, TTS_BODY_LIMIT).await?;
        if !status.is_success() {
            return Err(format!(
                "Mistral TTS failed (HTTP {}): {}",
                status.as_u16(),
                media::error_detail(&bytes)
            ));
        }
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|_| "Mistral TTS response was not valid JSON".to_owned())?;
        let Some(audio_b64) = parsed
            .get("audio_data")
            .and_then(Value::as_str)
            .filter(|data| !data.is_empty())
        else {
            return Err("Mistral TTS returned empty audio data".to_owned());
        };
        BASE64
            .decode(audio_b64)
            .map_err(|error| format!("Mistral TTS audio base64 failed: {error}"))
    }

    async fn deepinfra_speech(
        &self,
        text: &str,
        extension: &str,
        config: &TtsConfig,
        speed: f64,
    ) -> Result<Vec<u8>, String> {
        let base_url = media::endpoint_override(
            &self.profile,
            &config.deepinfra.base_url,
            &["DEEPINFRA_BASE_URL"],
            "https://api.deepinfra.com/v1/openai",
        );
        let api_key = media::resolve_secret(&self.profile, "", "", &["DEEPINFRA_API_KEY"])
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
            .ok_or_else(|| {
                "DEEPINFRA_API_KEY not set. Run `hermes tools` → Text-to-Speech → DeepInfra to configure, or set DEEPINFRA_API_KEY.".to_owned()
            })?;
        let mut model = config.deepinfra.model.trim().to_owned();
        if model.is_empty() {
            model = crate::deepinfra_catalog::model_ids(
                &base_url,
                Some(&api_key),
                "tts",
                Duration::from_secs(5),
            )
            .await
            .into_iter()
            .next()
            .unwrap_or_default();
        }
        if model.is_empty() {
            return Err(
                "No DeepInfra TTS model available. Pin one in config.yaml under tts.deepinfra.model, or check connectivity to api.deepinfra.com so the live catalog can be fetched.".to_owned(),
            );
        }
        let voice = if config.deepinfra.voice_id.trim().is_empty() {
            "default"
        } else {
            config.deepinfra.voice_id.trim()
        };
        let response_format = match extension {
            "ogg" => "opus",
            "wav" => "wav",
            "flac" => "flac",
            _ => "mp3",
        };
        let mut body = Map::new();
        body.insert("model".to_owned(), json!(&model));
        body.insert("voice".to_owned(), json!(voice));
        body.insert("input".to_owned(), json!(text));
        body.insert("response_format".to_owned(), json!(response_format));
        let speed = config.deepinfra.speed.unwrap_or(speed);
        if (speed - 1.0).abs() > f64::EPSILON {
            body.insert("speed".to_owned(), json!(speed.clamp(0.25, 4.0)));
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .post(format!("{base_url}/audio/speech"))
            .bearer_auth(&api_key)
            .header("x-idempotency-key", uuid::Uuid::new_v4().to_string())
            .json(&Value::Object(body))
            .send()
            .await
            .map_err(|error| format!("DeepInfra TTS failed: {}", request_error(error)))?;
        let status = response.status();
        let bytes = media::read_body_bounded(response, TTS_BODY_LIMIT).await?;
        if !status.is_success() {
            return Err(format!(
                "DeepInfra TTS failed (HTTP {}): {}",
                status.as_u16(),
                media::error_detail(&bytes)
            ));
        }
        Ok(bytes)
    }

    async fn find_voices(&self, find: &Value) -> String {
        let config = media::media_config(&self.profile).tts;
        let provider = tts_provider(&config);
        if provider != "elevenlabs" {
            return error_json("find_voices needs tts.provider: elevenlabs");
        }
        let Some(find) = find.as_object() else {
            return error_json("find_voices must be an object, e.g. {\"query\": \"orc\"}");
        };
        let base_url = media::endpoint_override(
            &self.profile,
            &config.elevenlabs.base_url,
            &["ELEVENLABS_BASE_URL"],
            DEFAULT_ELEVENLABS_BASE_URL,
        );
        let Some(api_key) = media::resolve_secret(&self.profile, "", "", &["ELEVENLABS_API_KEY"])
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
        else {
            return error_json("ELEVENLABS_API_KEY not set. Get one at https://elevenlabs.io/");
        };
        let source = find
            .get("source")
            .and_then(Value::as_str)
            .unwrap_or("library")
            .trim()
            .to_ascii_lowercase();
        if !matches!(source.as_str(), "library" | "account") {
            return error_json("find_voices.source must be 'library' or 'account'");
        }
        let query = find
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        let page = find
            .get("page")
            .and_then(|value| match value {
                Value::String(text) => Some(text.trim().to_owned()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .unwrap_or_default();
        let page_size = find
            .get("page_size")
            .and_then(Value::as_i64)
            .unwrap_or(20)
            .clamp(1, 100);
        let mut params: Vec<(String, String)> = Vec::new();
        params.push(("page_size".to_owned(), page_size.to_string()));
        for filter in ["gender", "age", "accent", "language"] {
            if let Some(value) = find
                .get(filter)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                params.push((filter.to_owned(), value.to_ascii_lowercase()));
            }
        }
        if !query.is_empty() {
            params.push(("search".to_owned(), query));
        }
        let (path, next_cursor_key) = if source == "account" {
            params.push(("include_total_count".to_owned(), "false".to_owned()));
            if !page.is_empty() {
                params.push(("next_page_token".to_owned(), page.clone()));
            }
            ("/v2/voices", "next_page_token")
        } else {
            let page_number = if page.is_empty() {
                0
            } else {
                match page.parse::<u64>() {
                    Ok(number) => number,
                    Err(_) => {
                        return error_json(&format!(
                            "Invalid library page {page:?}: pass next_page from the previous result."
                        ));
                    }
                }
            };
            let sort = find
                .get("sort")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("usage_character_count_1y");
            if ![
                "usage_character_count_1y",
                "trending",
                "cloned_by_count",
                "created_date",
            ]
            .contains(&sort)
            {
                return error_json(
                    "find_voices.sort must be one of usage_character_count_1y, trending, cloned_by_count, created_date",
                );
            }
            params.push(("sort".to_owned(), sort.to_owned()));
            params.push(("page".to_owned(), page_number.to_string()));
            if let Some(use_case) = find
                .get("use_case")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                params.push(("use_cases".to_owned(), use_case.to_owned()));
            }
            ("/v1/shared-voices", "has_more")
        };
        let client = match reqwest::Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
        {
            Ok(client) => client,
            Err(error) => return error_json(&error.to_string()),
        };
        let response = match client
            .get(format!("{base_url}{path}"))
            .query(&params)
            .header("xi-api-key", api_key)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                return error_json(&format!(
                    "ElevenLabs voice search failed: {}",
                    request_error(error)
                ));
            }
        };
        let status = response.status();
        let bytes = match media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await {
            Ok(bytes) => bytes,
            Err(error) => return error_json(&error),
        };
        if !status.is_success() {
            return error_json(&format!(
                "ElevenLabs voice search failed (HTTP {}): {}",
                status.as_u16(),
                media::error_detail(&bytes)
            ));
        }
        let body: Value = match serde_json::from_slice(&bytes) {
            Ok(body) => body,
            Err(_) => return error_json("ElevenLabs voice search returned invalid JSON"),
        };
        let rows: Vec<Value> = body
            .get("voices")
            .and_then(Value::as_array)
            .map(|items| items.iter().map(voice_row).collect())
            .unwrap_or_default();
        let next_page = if next_cursor_key == "has_more" {
            if body.get("has_more").and_then(Value::as_bool) == Some(true) {
                let current = page.parse::<u64>().unwrap_or(0);
                Some((current + 1).to_string())
            } else {
                None
            }
        } else {
            body.get("next_page_token")
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())
                .map(str::to_owned)
        };
        let mut envelope = json!({
            "success": true,
            "voices": rows,
            "next_page": next_page,
            "source": source,
            "configured_voice_id": config.elevenlabs.voice_id
        });
        if let Some(total) = body.get("total_count").and_then(Value::as_i64) {
            envelope["total"] = json!(total);
        }
        media::redact_value(&mut envelope);
        pretty(&envelope)
    }
}

fn voice_row(voice: &Value) -> Value {
    let Some(object) = voice.as_object() else {
        return json!({});
    };
    let labels = object.get("labels").and_then(Value::as_object);
    let mut row = Map::new();
    if let Some(id) = object.get("voice_id").cloned() {
        row.insert("voice_id".to_owned(), id);
    }
    if let Some(name) = object.get("name").cloned() {
        row.insert("name".to_owned(), name);
    }
    for key in [
        "gender",
        "age",
        "accent",
        "language",
        "descriptive",
        "use_case",
    ] {
        let value = object
            .get(key)
            .cloned()
            .or_else(|| labels.and_then(|labels| labels.get(key)).cloned())
            .or_else(|| labels.and_then(|labels| labels.get(&key.replace('_', " ")).cloned()));
        if let Some(value) = value
            && !value.is_null()
        {
            row.insert(key.to_owned(), value);
        }
    }
    if let Some(category) = object.get("category").cloned() {
        row.insert("category".to_owned(), category);
    }
    if let Some(description) = object.get("description").and_then(Value::as_str) {
        let clipped: String = description
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(240)
            .collect();
        row.insert("description".to_owned(), json!(clipped));
    }
    if let Some(rate) = object.get("rate").and_then(Value::as_f64)
        && (rate - 1.0).abs() > f64::EPSILON
    {
        row.insert("credit_rate".to_owned(), json!(rate));
    }
    if let Some(preview) = object.get("preview_url").cloned() {
        row.insert("preview_url".to_owned(), preview);
    }
    Value::Object(row)
}

fn tts_provider(config: &TtsConfig) -> String {
    let provider = config.provider.trim().to_ascii_lowercase();
    if provider.is_empty() {
        DEFAULT_TTS_PROVIDER.to_owned()
    } else {
        provider
    }
}

fn resolve_output_path(
    profile: &Path,
    output_path: Option<&str>,
    default_extension: &str,
) -> Result<PathBuf, String> {
    if let Some(raw) = output_path {
        return media::validate_audio_output_path(profile, raw);
    }
    let extension = if default_extension.trim().is_empty() {
        "mp3"
    } else {
        default_extension.trim()
    };
    let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%f");
    Ok(media::default_audio_dir(profile).join(format!("tts_{timestamp}.{extension}")))
}

fn wrap_pcm_as_wav(pcm: &[u8], sample_rate: u32, channels: u16, sample_width: u16) -> Vec<u8> {
    let block_align = channels * sample_width;
    let byte_rate = sample_rate * u32::from(block_align);
    let data_len = pcm.len() as u32;
    let riff_size = 36 + data_len;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&(sample_width * 8).to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

fn hex_decode(input: &str) -> Result<Vec<u8>, String> {
    let clean: Vec<u8> = input
        .bytes()
        .filter(|byte| !byte.is_ascii_whitespace())
        .collect();
    if !clean.len().is_multiple_of(2) {
        return Err("MiniMax TTS returned invalid hex audio data".to_owned());
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    for pair in clean.as_chunks::<2>().0 {
        let high = (pair[0] as char)
            .to_digit(16)
            .ok_or_else(|| "MiniMax TTS returned invalid hex audio data".to_owned())?;
        let low = (pair[1] as char)
            .to_digit(16)
            .ok_or_else(|| "MiniMax TTS returned invalid hex audio data".to_owned())?;
        out.push(((high << 4) | low) as u8);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// transcribe_audio
// ---------------------------------------------------------------------------

pub struct TranscribeAudio {
    profile: PathBuf,
    providers: Arc<MediaProviderRegistry>,
    managed_gateway: Arc<dyn ManagedGateway>,
    command_runner: Arc<dyn CommandRunner>,
    audio_processor: Arc<dyn SttAudioProcessor>,
    sleeper: Arc<dyn media::MediaSleeper>,
    hooks: Option<Arc<dyn hermes_runtime::TurnHooks>>,
}

impl TranscribeAudio {
    pub fn new(profile: &Path) -> Self {
        Self {
            profile: profile.to_owned(),
            providers: Arc::new(MediaProviderRegistry::new()),
            managed_gateway: Arc::new(EnvManagedGateway),
            command_runner: Arc::new(ProcessCommandRunner),
            audio_processor: Arc::new(FfmpegSttAudioProcessor),
            sleeper: Arc::new(media::TokioSleeper),
            hooks: None,
        }
    }

    pub fn with_providers(&self, providers: Arc<MediaProviderRegistry>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers,
            managed_gateway: Arc::clone(&self.managed_gateway),
            command_runner: Arc::clone(&self.command_runner),
            audio_processor: Arc::clone(&self.audio_processor),
            sleeper: Arc::clone(&self.sleeper),
            hooks: self.hooks.clone(),
        }
    }

    pub fn with_managed_gateway(&self, gateway: Arc<dyn ManagedGateway>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: gateway,
            command_runner: Arc::clone(&self.command_runner),
            audio_processor: Arc::clone(&self.audio_processor),
            sleeper: Arc::clone(&self.sleeper),
            hooks: self.hooks.clone(),
        }
    }

    pub fn with_command_runner(&self, runner: Arc<dyn CommandRunner>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: Arc::clone(&self.managed_gateway),
            command_runner: runner,
            audio_processor: Arc::clone(&self.audio_processor),
            sleeper: Arc::clone(&self.sleeper),
            hooks: self.hooks.clone(),
        }
    }

    /// Inject the audio preprocessing/transcoding seam (normalize/silk/container retry/splitting).
    pub fn with_audio_processor(&self, processor: Arc<dyn SttAudioProcessor>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: Arc::clone(&self.managed_gateway),
            command_runner: Arc::clone(&self.command_runner),
            audio_processor: processor,
            sleeper: Arc::clone(&self.sleeper),
            hooks: self.hooks.clone(),
        }
    }

    /// Inject the managed-audio 429 backoff sleeper (deterministic tests avoid real sleeps).
    pub fn with_sleeper(&self, sleeper: Arc<dyn media::MediaSleeper>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: Arc::clone(&self.managed_gateway),
            command_runner: Arc::clone(&self.command_runner),
            audio_processor: Arc::clone(&self.audio_processor),
            sleeper,
            hooks: self.hooks.clone(),
        }
    }

    pub fn with_seams(
        &self,
        providers: Arc<MediaProviderRegistry>,
        gateway: Arc<dyn ManagedGateway>,
        command_runner: Arc<dyn CommandRunner>,
    ) -> Self {
        Self {
            profile: self.profile.clone(),
            providers,
            managed_gateway: gateway,
            command_runner,
            audio_processor: Arc::clone(&self.audio_processor),
            sleeper: Arc::clone(&self.sleeper),
            hooks: self.hooks.clone(),
        }
    }

    /// Inject the shared hook chain so `pre_transcription` can adjust model/language/prompt
    /// before any backend runs.
    pub fn with_hook_runtime(&self, hooks: Arc<dyn hermes_runtime::TurnHooks>) -> Self {
        Self {
            profile: self.profile.clone(),
            providers: Arc::clone(&self.providers),
            managed_gateway: Arc::clone(&self.managed_gateway),
            command_runner: Arc::clone(&self.command_runner),
            audio_processor: Arc::clone(&self.audio_processor),
            sleeper: Arc::clone(&self.sleeper),
            hooks: Some(hooks),
        }
    }

    /// Upstream `_apply_pre_transcription_hook`: fire `pre_transcription` after provider
    /// resolution and apply string overrides for `model`/`language`/`prompt` field-by-field in
    /// registration order (last writer wins); `file_path` and unknown/non-string fields are ignored.
    async fn apply_pre_transcription_hook(
        &self,
        file_path: &str,
        provider: &str,
        model: Option<String>,
        language: Option<String>,
        prompt: Option<String>,
    ) -> (Option<String>, Option<String>, Option<String>) {
        let Some(hooks) = &self.hooks else {
            return (model, language, prompt);
        };
        let payload = json!({
            "file_path": file_path,
            "provider": provider,
            "model": model,
            "language": language,
            "prompt": prompt,
            "source": Value::Null,
        });
        let results = hooks.invoke_hook("pre_transcription", payload).await;
        if results.is_empty() {
            return (model, language, prompt);
        }
        let mut overrides: std::collections::BTreeMap<String, String> =
            std::collections::BTreeMap::new();
        for result in results {
            let Some(object) = result.as_object() else {
                continue;
            };
            for key in ["model", "language", "prompt"] {
                if let Some(value) = object.get(key).and_then(Value::as_str) {
                    overrides.insert(key.to_owned(), value.to_owned());
                }
            }
        }
        let model = overrides.remove("model").or(model);
        let language = overrides
            .remove("language")
            .filter(|value| !value.is_empty());
        let prompt = match overrides.remove("prompt") {
            Some(value) => (!value.is_empty()).then_some(value),
            None => prompt,
        };
        (model, language, prompt)
    }

    /// Transcribe one local audio path with default overrides (surfaces outside the tool call).
    pub async fn transcribe_file(&self, raw_path: &str) -> Result<Value, String> {
        self.transcribe(raw_path, None, None, None).await
    }

    /// Transcribe one audio path, falling back to the local STT command when the configured
    /// provider fails (upstream `transcribe_audio` + `transcribe_audio_local_fallback`).
    pub async fn transcribe_file_with_local_fallback(
        &self,
        raw_path: &str,
    ) -> Result<String, String> {
        let fallback = |error: String| async {
            match self
                .transcribe_local_command_fallback(Path::new(raw_path))
                .await
            {
                Ok(transcript) => Ok(transcript.trim().to_owned()),
                Err(_) => Err(error),
            }
        };
        match self.transcribe(raw_path, None, None, None).await {
            Ok(value) if value.get("success").and_then(Value::as_bool) == Some(true) => Ok(value
                .get("transcript")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned()),
            Ok(value) => {
                let error = value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("Transcription failed")
                    .to_owned();
                fallback(error).await
            }
            Err(error) => fallback(error).await,
        }
    }

    /// Local STT command fallback used after a configured cloud/plugin provider failure
    /// (upstream `transcribe_audio_local_fallback` without a bundled faster-whisper runtime).
    async fn transcribe_local_command_fallback(&self, input_path: &Path) -> Result<String, String> {
        let Some(template) = speech_command::local_stt_command_template(&self.profile) else {
            return Err("No installed local STT backend is available.".to_owned());
        };
        if !input_path.is_file() {
            return Err("No installed local STT backend is available.".to_owned());
        }
        let config = media::media_config(&self.profile).stt;
        let temp =
            tempfile::tempdir().map_err(|error| format!("local STT tempdir failed: {error}"))?;
        let language_raw = {
            let local = config.local.language.trim();
            if !local.is_empty() {
                Some(local)
            } else {
                let global = config.language.trim();
                (!global.is_empty()).then_some(global)
            }
        };
        let language = speech_command::normalize_local_stt_language(language_raw);
        let model_raw = {
            let local = config.local.model.trim();
            (!local.is_empty()).then_some(local)
        };
        let model = speech_command::normalize_local_stt_model(model_raw);
        let prepared = self
            .audio_processor
            .prepare_local_audio(
                self.command_runner.as_ref(),
                &self.profile,
                input_path,
                temp.path(),
            )
            .await?;
        speech_command::transcribe_local_command(
            self.command_runner.as_ref(),
            &self.profile,
            &template,
            &prepared,
            temp.path(),
            &language,
            &model,
            &[],
        )
        .await
    }

    pub fn available(profile: &Path) -> bool {
        let config = media::media_config(profile).stt;
        config.provider_configured
            || !config.openai.base_url.is_empty()
            || !config.openai.api_key.is_empty()
            || !config.openai.key_env.is_empty()
            || [
                "OPENAI_API_KEY",
                "VOICE_TOOLS_OPENAI_KEY",
                "GROQ_API_KEY",
                "MISTRAL_API_KEY",
                "ELEVENLABS_API_KEY",
                "XAI_API_KEY",
                "DEEPINFRA_API_KEY",
                "STT_OPENAI_BASE_URL",
                "GROQ_BASE_URL",
                "ELEVENLABS_STT_BASE_URL",
                "XAI_STT_BASE_URL",
                "HERMES_LOCAL_STT_COMMAND",
            ]
            .iter()
            .any(|name| media::profile_env(profile, name).is_some())
    }

    pub fn definition() -> Value {
        json!({
            "name": TRANSCRIBE_TOOL,
            "description": "Transcribe an audio file to text using the configured speech-to-text provider. Supports local audio paths and bounded media policy (credential-read guard, symbolic-link refusal, 25 MB upload cap, supported audio formats: mp3/mp4/m4a/wav/webm/ogg/opus/aac/flac/caf). Provider, model and language are user-configured (stt.* in config.yaml).",
            "parameters": {
                "type": "object",
                "properties": {
                    "file_path": {
                        "type": "string",
                        "description": "Path to the local audio file to transcribe."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional provider model override (defaults to stt.<provider>.model)."
                    },
                    "language": {
                        "type": "string",
                        "description": "Optional language hint (e.g. en, es). Defaults to stt.<provider>.language / stt.language."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Optional transcription prompt / vocabulary hint."
                    }
                },
                "required": ["file_path"]
            }
        })
    }

    pub async fn invoke(&self, arguments: &Value) -> String {
        let file_path = arguments
            .get("file_path")
            .or_else(|| arguments.get("path"))
            .or_else(|| arguments.get("audio_path"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if file_path.is_empty() {
            return transcribe_error("Audio file path is required");
        }
        let model_override = arguments
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let language_override = arguments
            .get("language")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let prompt_override = arguments
            .get("prompt")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        match self
            .transcribe(
                &file_path,
                model_override,
                language_override,
                prompt_override,
            )
            .await
        {
            Ok(mut result) => {
                media::redact_value(&mut result);
                pretty(&result)
            }
            Err(error) => transcribe_error(&error),
        }
    }

    async fn transcribe(
        &self,
        raw_path: &str,
        model_override: Option<String>,
        language_override: Option<String>,
        prompt_override: Option<String>,
    ) -> Result<Value, String> {
        // Credential guard runs before any validation/network so the error names the real reason.
        let raw_candidate = raw_path.strip_prefix("file://").unwrap_or(raw_path);
        let expanded = if let Some(rest) = raw_candidate.strip_prefix("~/") {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .map(|home| home.join(rest))
                .unwrap_or_else(|| PathBuf::from(raw_candidate))
        } else {
            PathBuf::from(raw_candidate)
        };
        if let Some(block) = media::credential_read_block(raw_candidate, &expanded) {
            return Err(block);
        }
        let metadata = std::fs::symlink_metadata(&expanded)
            .map_err(|_| format!("Audio file not found: {raw_path}"))?;
        if metadata.file_type().is_symlink() {
            return Err(format!("Path is a symbolic link: {raw_path}"));
        }
        if !metadata.is_file() {
            return Err(format!("Path is not a file: {raw_path}"));
        }
        let mut extension = expanded
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| format!(".{}", ext.to_ascii_lowercase()))
            .unwrap_or_default();
        let mut effective_path = expanded.clone();
        let _silk_temp: Option<tempfile::TempDir>;
        if extension == ".silk" {
            if metadata.len() > MAX_AUDIO_UPLOAD {
                return Err(format!(
                    "File too large: {:.1}MB (max {}MB)",
                    metadata.len() as f64 / (1024.0 * 1024.0),
                    MAX_AUDIO_UPLOAD / (1024 * 1024)
                ));
            }
            let temp = tempfile::tempdir()
                .map_err(|error| format!("silk conversion tempdir failed: {error}"))?;
            let converted = self
                .audio_processor
                .silk_to_wav(
                    self.command_runner.as_ref(),
                    &self.profile,
                    &expanded,
                    temp.path(),
                )
                .await?;
            effective_path = converted;
            extension = ".wav".to_owned();
            _silk_temp = Some(temp);
        } else {
            _silk_temp = None;
        }
        if !SUPPORTED_AUDIO_FORMATS.contains(&extension.as_str()) {
            return Err(format!(
                "Unsupported format: {extension}. Supported: {SUPPORTED_AUDIO_DISPLAY}"
            ));
        }
        let mut effective_len = std::fs::metadata(&effective_path)
            .map(|entry| entry.len())
            .unwrap_or(metadata.len());
        if effective_len == 0 {
            return Err(format!("Audio file is empty: {raw_path}"));
        }
        let config = media::media_config(&self.profile).stt;
        if !config.enabled {
            return Err("STT is disabled in config.yaml (stt.enabled: false).".to_owned());
        }
        let provider = resolve_stt_provider(&config, &self.profile);
        if provider == "none" {
            return Err("No STT provider available. Install faster-whisper for free local transcription, configure HERMES_LOCAL_STT_COMMAND or install a local whisper CLI, set GROQ_API_KEY for free Groq Whisper, set MISTRAL_API_KEY for Mistral Voxtral Transcribe, configure xAI OAuth or set XAI_API_KEY for xAI Grok STT, set ELEVENLABS_API_KEY for ElevenLabs Scribe, or set VOICE_TOOLS_OPENAI_KEY or OPENAI_API_KEY for the OpenAI Whisper API.".to_owned());
        }
        // iMessage/CAF voice notes are converted to WAV before any remote/command/plugin upload;
        // local providers handle CAF natively (upstream `_transcribe_prepared_audio`).
        let _caf_temp: Option<tempfile::TempDir>;
        if extension == ".caf" && provider != "local" && provider != "local_command" {
            let temp = tempfile::tempdir()
                .map_err(|error| format!("CAF conversion tempdir failed: {error}"))?;
            let converted = self
                .audio_processor
                .caf_to_wav(
                    self.command_runner.as_ref(),
                    &self.profile,
                    &effective_path,
                    temp.path(),
                )
                .await
                .map_err(|_| speech_audio::CAF_CONVERSION_ERROR.to_owned())?;
            effective_path = converted;
            extension = ".wav".to_owned();
            effective_len = std::fs::metadata(&effective_path)
                .map(|entry| entry.len())
                .unwrap_or(effective_len);
            _caf_temp = Some(temp);
        } else {
            _caf_temp = None;
        }
        let (model_override, language_override, prompt_override) = self
            .apply_pre_transcription_hook(
                raw_path,
                &provider,
                model_override,
                language_override,
                prompt_override,
            )
            .await;
        let enforce_basic_size = |len: u64| -> Result<(), String> {
            if len > MAX_AUDIO_UPLOAD {
                return Err(format!(
                    "File too large: {:.1}MB (max {}MB)",
                    len as f64 / (1024.0 * 1024.0),
                    MAX_AUDIO_UPLOAD / (1024 * 1024)
                ));
            }
            Ok(())
        };
        let local_template = speech_command::local_stt_command_template(&self.profile);
        if provider == "local_command" || (provider == "local" && local_template.is_some()) {
            enforce_basic_size(effective_len)?;
            let Some(template) = local_template else {
                return Err(format!(
                    "{} not configured and no local whisper binary was found",
                    speech_command::LOCAL_STT_COMMAND_ENV
                ));
            };
            let temp = tempfile::tempdir()
                .map_err(|error| format!("local STT tempdir failed: {error}"))?;
            let language_raw = language_override
                .as_deref()
                .or_else(|| {
                    let local = config.local.language.trim();
                    (!local.is_empty()).then_some(local)
                })
                .or_else(|| {
                    let global = config.language.trim();
                    (!global.is_empty()).then_some(global)
                });
            let language = speech_command::normalize_local_stt_language(language_raw);
            let model_raw = model_override.as_deref().or_else(|| {
                let local = config.local.model.trim();
                (!local.is_empty()).then_some(local)
            });
            let model = speech_command::normalize_local_stt_model(model_raw);
            let prepared_input = self
                .audio_processor
                .prepare_local_audio(
                    self.command_runner.as_ref(),
                    &self.profile,
                    &effective_path,
                    temp.path(),
                )
                .await?;
            let transcript = speech_command::transcribe_local_command(
                self.command_runner.as_ref(),
                &self.profile,
                &template,
                &prepared_input,
                temp.path(),
                &language,
                &model,
                &[],
            )
            .await?;
            return Ok(json!({
                "success": true,
                "transcript": transcript,
                "provider": "local_command"
            }));
        }
        if provider == "local" {
            return Err(format!(
                "STT provider '{provider}' has no configured local runtime in this Rust port (the Python faster-whisper engine is not bundled). Configure stt.local.command or HERMES_LOCAL_STT_COMMAND with an installed local whisper/ffmpeg runtime, or configure stt.provider: openai/groq/mistral/xai/elevenlabs/deepinfra."
            ));
        }
        let is_builtin = media_providers::BUILTIN_STT_PROVIDERS.contains(&provider.as_str());
        if !is_builtin {
            enforce_basic_size(effective_len)?;
            if let Some(command) = config
                .providers
                .get(&provider)
                .filter(|entry| entry.is_command())
            {
                let transcript = speech_command::transcribe_command_stt(
                    self.command_runner.as_ref(),
                    self.audio_processor.as_ref(),
                    &self.profile,
                    &provider,
                    command,
                    &config,
                    &effective_path,
                    model_override.as_deref(),
                    language_override.as_deref(),
                )
                .await?;
                return Ok(json!({
                    "success": true,
                    "transcript": transcript,
                    "provider": provider
                }));
            }
            if let Some(plugin) = self.providers.stt(&provider) {
                if !plugin.is_available() {
                    return Err(format!(
                        "STT plugin '{provider}' is not available — check that its required credentials / dependencies are configured."
                    ));
                }
                let transcript = plugin
                    .transcribe(SttRequest {
                        file_path: effective_path.display().to_string(),
                        model: model_override.clone(),
                        language: language_override.clone(),
                        prompt: prompt_override.clone(),
                    })
                    .await
                    .map_err(|error| format!("STT plugin '{provider}' raised: {error}"))?;
                return Ok(json!({
                    "success": true,
                    "transcript": transcript,
                    "provider": provider
                }));
            }
            return Err(format!(
                "STT provider '{provider}' is not registered. Run `hermes tools` → Speech-to-Text to configure one, or install a provider plugin."
            ));
        }
        // Best-effort pre-upload silence trim for built-in cloud providers (command/plugin paths
        // returned above deliberately keep the original bytes).
        let _cloud_trim_temp: Option<tempfile::TempDir>;
        if config.cloud_trim_silence
            && let Ok(temp) = tempfile::tempdir()
            && let Some(trimmed) = self
                .audio_processor
                .trim_silence_for_cloud(
                    self.command_runner.as_ref(),
                    &self.profile,
                    &effective_path,
                    temp.path(),
                    speech_audio::CloudTrimSettings::from_config(&config),
                )
                .await
        {
            effective_len = std::fs::metadata(&trimmed)
                .map(|entry| entry.len())
                .unwrap_or(effective_len);
            effective_path = trimmed;
            extension = ".m4a".to_owned();
            _cloud_trim_temp = Some(temp);
        } else {
            _cloud_trim_temp = None;
        }
        let selection = media_providers::selection_name(&config.provider, config.use_gateway);
        let managed_openai = selection.as_deref() == Some(media_providers::NOUS_MANAGED_PROVIDER);
        let limit_model = self.limit_model_name(&provider, &config, model_override.as_deref());
        let limit = speech_audio::upload_limit(&provider, Some(&limit_model));
        let duration = if limit.1.is_some() {
            self.audio_processor
                .probe_duration(self.command_runner.as_ref(), &self.profile, &effective_path)
                .await
        } else {
            None
        };
        let exceeds = effective_len > limit.0
            || limit
                .1
                .zip(duration)
                .is_some_and(|(cap, actual)| actual > cap);
        if exceeds {
            return self
                .transcribe_oversized(
                    &config,
                    &provider,
                    &effective_path,
                    effective_len,
                    limit,
                    model_override,
                    language_override,
                    prompt_override,
                    managed_openai,
                )
                .await;
        }
        let bytes = std::fs::read(&effective_path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                format!("Permission denied: {raw_path}")
            } else {
                format!("Failed to access file: {error}")
            }
        })?;
        let filename = effective_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("audio")
            .to_owned();
        let result = self
            .dispatch_builtin_stt(
                &config,
                &provider,
                &effective_path,
                &bytes,
                &filename,
                &extension,
                model_override,
                language_override,
                prompt_override,
                managed_openai,
            )
            .await?;
        Ok(json!({
            "success": true,
            "transcript": result,
            "provider": provider
        }))
    }

    fn limit_model_name(
        &self,
        provider: &str,
        config: &SttConfig,
        model_override: Option<&str>,
    ) -> String {
        if let Some(model) = model_override
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            return model.to_owned();
        }
        let section = match provider {
            "openai" => config.openai.model.trim(),
            "groq" => config.groq.model.trim(),
            "deepinfra" => config.deepinfra.model.trim(),
            "mistral" => config.mistral.model.trim(),
            "xai" => config.xai.model.trim(),
            "elevenlabs" => config.elevenlabs.model.trim(),
            _ => "",
        };
        section.to_owned()
    }

    #[allow(clippy::too_many_arguments)]
    async fn transcribe_oversized(
        &self,
        config: &SttConfig,
        provider: &str,
        source: &Path,
        original_len: u64,
        limit: (u64, Option<f64>),
        model_override: Option<String>,
        language_override: Option<String>,
        prompt_override: Option<String>,
        managed_openai: bool,
    ) -> Result<Value, String> {
        let max_bytes = limit.0;
        let max_seconds = limit.1;
        let temp =
            tempfile::tempdir().map_err(|error| format!("STT split tempdir failed: {error}"))?;
        let compact = self
            .audio_processor
            .transcode_to_m4a(
                self.command_runner.as_ref(),
                &self.profile,
                source,
                temp.path(),
            )
            .await
            .map_err(|error| speech_audio::format_too_large(original_len, max_bytes, &error))?;
        let compact_len = std::fs::metadata(&compact)
            .map(|entry| entry.len())
            .unwrap_or(0);
        let compact_duration = if max_seconds.is_some() {
            self.audio_processor
                .probe_duration(self.command_runner.as_ref(), &self.profile, &compact)
                .await
        } else {
            None
        };
        let fits = compact_len > 0
            && compact_len <= max_bytes
            && max_seconds
                .zip(compact_duration)
                .is_none_or(|(cap, actual)| actual <= cap);
        if fits {
            let bytes = std::fs::read(&compact)
                .map_err(|error| format!("Failed to access transcoded audio: {error}"))?;
            let filename = compact
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("audio.m4a")
                .to_owned();
            let transcript = self
                .dispatch_builtin_stt(
                    config,
                    provider,
                    &compact,
                    &bytes,
                    &filename,
                    ".m4a",
                    model_override,
                    language_override,
                    prompt_override,
                    managed_openai,
                )
                .await?;
            return Ok(json!({
                "success": true,
                "transcript": transcript,
                "provider": provider
            }));
        }
        let duration = compact_duration.or({
            self.audio_processor
                .probe_duration(self.command_runner.as_ref(), &self.profile, &compact)
                .await
        });
        let Some(duration) = duration.filter(|value| value.is_finite() && *value > 0.0) else {
            return Err(speech_audio::format_too_large(
                original_len,
                max_bytes,
                "its duration could not be read",
            ));
        };
        if compact_len == 0 {
            return Err(speech_audio::format_too_large(
                original_len,
                max_bytes,
                "re-encoding produced no file",
            ));
        }
        let mut target = max_bytes as f64 * 0.9 * duration / compact_len as f64;
        if let Some(max_seconds) = max_seconds {
            target = target.min(max_seconds * 0.9);
        }
        let parts = self
            .audio_processor
            .split_audio(
                self.command_runner.as_ref(),
                &self.profile,
                &compact,
                temp.path(),
                target,
            )
            .await
            .map_err(|error| speech_audio::format_too_large(original_len, max_bytes, &error))?;
        if parts.is_empty() {
            return Err(speech_audio::format_too_large(
                original_len,
                max_bytes,
                "segmentation produced no parts",
            ));
        }
        let total = parts.len();
        let mut transcripts = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            let bytes = std::fs::read(part)
                .map_err(|error| format!("Segment {}/{} failed: {error}", index + 1, total))?;
            let filename = part
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("audio.m4a")
                .to_owned();
            let extension = part
                .extension()
                .and_then(|value| value.to_str())
                .map(|value| format!(".{}", value.to_ascii_lowercase()))
                .unwrap_or_else(|| ".m4a".to_owned());
            let transcript = self
                .dispatch_builtin_stt(
                    config,
                    provider,
                    part,
                    &bytes,
                    &filename,
                    &extension,
                    model_override.clone(),
                    language_override.clone(),
                    prompt_override.clone(),
                    managed_openai,
                )
                .await
                .map_err(|error| format!("Segment {}/{} failed: {error}", index + 1, total))?;
            let text = transcript.trim();
            if !text.is_empty() {
                transcripts.push(text.to_owned());
            }
        }
        if transcripts.is_empty() {
            return Err("Transcription returned an empty transcript".to_owned());
        }
        Ok(json!({
            "success": true,
            "transcript": transcripts.join(" "),
            "provider": provider,
            "segments": total
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_builtin_stt(
        &self,
        config: &SttConfig,
        provider: &str,
        source_path: &Path,
        bytes: &[u8],
        filename: &str,
        extension: &str,
        model_override: Option<String>,
        language_override: Option<String>,
        prompt_override: Option<String>,
        managed_openai: bool,
    ) -> Result<String, String> {
        match provider {
            "openai" => {
                self.openai_compatible(
                    config,
                    "openai",
                    source_path,
                    bytes,
                    filename,
                    extension,
                    model_override,
                    language_override,
                    prompt_override,
                    managed_openai,
                )
                .await
            }
            "groq" => {
                self.openai_compatible(
                    config,
                    "groq",
                    source_path,
                    bytes,
                    filename,
                    extension,
                    model_override,
                    language_override,
                    prompt_override,
                    false,
                )
                .await
            }
            "deepinfra" => {
                self.openai_compatible(
                    config,
                    "deepinfra",
                    source_path,
                    bytes,
                    filename,
                    extension,
                    model_override,
                    language_override,
                    prompt_override,
                    false,
                )
                .await
            }
            "mistral" => {
                self.mistral(
                    config,
                    bytes,
                    filename,
                    model_override,
                    language_override,
                    prompt_override,
                )
                .await
            }
            "xai" => {
                self.xai(config, bytes, filename, model_override, language_override)
                    .await
            }
            "elevenlabs" => {
                self.elevenlabs(config, bytes, filename, model_override, language_override)
                    .await
            }
            other => Err(format!(
                "STT provider '{other}' is not registered. Run `hermes tools` → Speech-to-Text to configure one, or install a provider plugin."
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn openai_compatible(
        &self,
        config: &SttConfig,
        provider: &str,
        source_path: &Path,
        bytes: &[u8],
        filename: &str,
        extension: &str,
        model_override: Option<String>,
        language_override: Option<String>,
        prompt_override: Option<String>,
        managed: bool,
    ) -> Result<String, String> {
        let openai_section = hermes_config::media::SttProviderConfig {
            model: config.openai.model.clone(),
            language: config.openai.language.clone(),
            base_url: config.openai.base_url.clone(),
            max_text_length: None,
            command: String::new(),
        };
        let (section, default_base, default_model, env_key_names, base_envs) = match provider {
            "groq" => (
                &config.groq,
                DEFAULT_GROQ_BASE_URL,
                "whisper-large-v3-turbo",
                vec!["GROQ_API_KEY"],
                vec!["GROQ_BASE_URL", "STT_GROQ_BASE_URL"],
            ),
            "deepinfra" => (
                &config.deepinfra,
                "https://api.deepinfra.com/v1/openai",
                "",
                vec!["DEEPINFRA_API_KEY"],
                vec!["DEEPINFRA_BASE_URL", "STT_DEEPINFRA_BASE_URL"],
            ),
            _ => (
                &openai_section,
                DEFAULT_OPENAI_BASE_URL,
                "whisper-1",
                vec!["VOICE_TOOLS_OPENAI_KEY", "OPENAI_API_KEY"],
                vec!["STT_OPENAI_BASE_URL", "OPENAI_BASE_URL"],
            ),
        };
        let (base_url, api_key, managed_gateway) = if managed && provider == "openai" {
            let gateway_route = self
                .managed_gateway
                .resolve("openai-audio", &self.profile)
                .ok_or_else(|| {
                    media_providers::selection_error(
                        "stt",
                        media_providers::NOUS_MANAGED_PROVIDER,
                        "the Nous Tool Gateway is not available (not entitled or unreachable)",
                    )
                })?;
            (gateway_route.v1_origin(), gateway_route.user_token, true)
        } else {
            let base_url = media::endpoint_override(
                &self.profile,
                &section.base_url,
                &base_envs,
                default_base,
            );
            let key = if provider == "openai" {
                media::resolve_secret(
                    &self.profile,
                    &config.openai.api_key,
                    &config.openai.key_env,
                    &["VOICE_TOOLS_OPENAI_KEY", "OPENAI_API_KEY"],
                )
            } else {
                media::resolve_secret(&self.profile, "", "", &env_key_names)
            }
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()));
            let Some(api_key) = key else {
                return Err(match provider {
                    "openai" => "Neither stt.openai.api_key in config nor VOICE_TOOLS_OPENAI_KEY/OPENAI_API_KEY is set".to_owned(),
                    "groq" => "GROQ_API_KEY not set".to_owned(),
                    "deepinfra" => "DEEPINFRA_API_KEY not set".to_owned(),
                    _ => "STT API key not set".to_owned(),
                });
            };
            (base_url, api_key, false)
        };
        let mut model = model_override.unwrap_or_else(|| {
            if section.model.trim().is_empty() {
                default_model.to_owned()
            } else {
                section.model.trim().to_owned()
            }
        });
        if provider == "deepinfra" && model.trim().is_empty() {
            model = crate::deepinfra_catalog::model_ids(
                &base_url,
                Some(&api_key),
                "stt",
                Duration::from_secs(5),
            )
            .await
            .into_iter()
            .next()
            .unwrap_or_default();
        }
        if provider == "deepinfra" && model.trim().is_empty() {
            return Err(
                "No DeepInfra STT model available. Pin one in config.yaml under stt.deepinfra.model, or check connectivity to api.deepinfra.com so the live catalog can be fetched.".to_owned(),
            );
        }
        if provider == "groq"
            && [
                "whisper-1",
                "gpt-4o-mini-transcribe",
                "gpt-4o-transcribe",
                "gpt-transcribe",
                "distil-whisper-large-v3-en",
            ]
            .contains(&model.as_str())
        {
            model = "whisper-large-v3-turbo".to_owned();
        }
        if provider == "openai"
            && [
                "whisper-large-v3-turbo",
                "whisper-large-v3",
                "distil-whisper-large-v3-en",
            ]
            .contains(&model.as_str())
        {
            model = "whisper-1".to_owned();
        }
        let language = language_override.or_else(|| config.language(provider, None));
        let prompt = prompt_override.or_else(|| {
            let prompt = config.prompt.trim();
            (!prompt.is_empty()).then(|| prompt.to_owned())
        });
        let response_format = if provider == "groq" || model == "whisper-1" {
            "text"
        } else {
            "json"
        };
        let timeout = Duration::from_secs(config.openai.timeout_secs.max(1));
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .build()
            .map_err(|error| error.to_string())?;
        let url = format!("{base_url}/audio/transcriptions");
        let attempts =
            usize::try_from(config.openai.max_retries.saturating_add(1).max(1)).unwrap_or(1);
        let mut current_bytes = bytes.to_vec();
        let mut current_filename = filename.to_owned();
        let mut current_extension = extension.to_owned();
        let mut retried_container = false;
        let mut retried_rate_limit = false;
        let mut transport_failures = 0usize;
        loop {
            let mut form = reqwest::multipart::Form::new()
                .text("model", model.clone())
                .text("response_format", response_format);
            if let Some(language) = &language {
                if model == "gpt-transcribe" {
                    form = form.text("languages", json!([language]).to_string());
                } else {
                    form = form.text("language", language.clone());
                }
            }
            if let Some(prompt) = &prompt {
                form = form.text("prompt", prompt.clone());
            }
            let mime = match current_extension.as_str() {
                ".wav" => "audio/wav",
                ".mp3" => "audio/mpeg",
                ".m4a" | ".mp4" => "audio/mp4",
                ".ogg" | ".oga" | ".opus" => "audio/ogg",
                ".webm" => "audio/webm",
                ".flac" => "audio/flac",
                _ => "application/octet-stream",
            };
            let part = reqwest::multipart::Part::bytes(current_bytes.clone())
                .file_name(current_filename.clone())
                .mime_str(mime)
                .map_err(|error| error.to_string())?;
            form = form.part("file", part);
            match client
                .post(&url)
                .bearer_auth(&api_key)
                .multipart(form)
                .send()
                .await
            {
                Ok(response) => {
                    let status = response.status();
                    let retry_after_header = response
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|value| value.to_str().ok())
                        .map(str::to_owned);
                    let body =
                        media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await?;
                    if !status.is_success() {
                        let status_code = status.as_u16();
                        let body_text = String::from_utf8_lossy(&body).into_owned();
                        if managed_gateway
                            && status_code == 429
                            && !retried_rate_limit
                            && let Some(delay) = media_providers::managed_audio_retry_delay(
                                retry_after_header.as_deref(),
                                &body_text,
                            )
                        {
                            retried_rate_limit = true;
                            self.sleeper.sleep(delay).await;
                            continue;
                        }
                        let is_server_error = status_code >= 500;
                        let lower = body_text.to_ascii_lowercase();
                        let container_rejected = matches!(status_code, 400 | 422)
                            && ["unsupported", "corrupted", "invalid file"]
                                .iter()
                                .any(|needle| lower.contains(needle));
                        if !retried_container && (is_server_error || container_rejected) {
                            retried_container = true;
                            let temp = tempfile::tempdir()
                                .map_err(|error| format!("STT retry tempdir failed: {error}"))?;
                            match self
                                .audio_processor
                                .transcode_to_m4a(
                                    self.command_runner.as_ref(),
                                    &self.profile,
                                    source_path,
                                    temp.path(),
                                )
                                .await
                            {
                                Ok(converted) => {
                                    current_bytes = std::fs::read(&converted).map_err(|error| {
                                        format!("read transcoded STT audio: {error}")
                                    })?;
                                    current_filename = converted
                                        .file_name()
                                        .and_then(|name| name.to_str())
                                        .unwrap_or("audio.m4a")
                                        .to_owned();
                                    current_extension = ".m4a".to_owned();
                                    continue;
                                }
                                Err(transcode_error) => {
                                    if !is_server_error {
                                        return Err(transcode_error);
                                    }
                                }
                            }
                        }
                        if managed_gateway
                            && let Some(translated) = self.managed_gateway.translate_error(
                                "openai-audio",
                                status_code,
                                &body_text,
                            )
                        {
                            return Err(format!("API error: HTTP {status_code}: {translated}"));
                        }
                        let detail = media::error_detail(&body);
                        return Err(format!("API error: HTTP {status_code}: {detail}"));
                    }
                    return extract_transcript_bytes(&body, response_format);
                }
                Err(error) => {
                    let message = if error.is_timeout() {
                        "Request timeout: request timed out".to_owned()
                    } else {
                        format!("Connection error: {}", request_error(error))
                    };
                    transport_failures += 1;
                    if transport_failures >= attempts {
                        return Err(message);
                    }
                }
            }
        }
    }

    async fn mistral(
        &self,
        config: &SttConfig,
        bytes: &[u8],
        filename: &str,
        model_override: Option<String>,
        language_override: Option<String>,
        prompt_override: Option<String>,
    ) -> Result<String, String> {
        let base_url = media::endpoint_override(
            &self.profile,
            &config.mistral.base_url,
            &["MISTRAL_BASE_URL", "MISTRAL_API_BASE_URL"],
            DEFAULT_MISTRAL_BASE_URL,
        );
        let api_key = media::resolve_secret(&self.profile, "", "", &["MISTRAL_API_KEY"])
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
            .ok_or_else(|| "MISTRAL_API_KEY not set".to_owned())?;
        let model = model_override.unwrap_or_else(|| {
            if config.mistral.model.trim().is_empty() {
                "voxtral-mini-latest".to_owned()
            } else {
                config.mistral.model.trim().to_owned()
            }
        });
        let language = language_override.or_else(|| config.language("mistral", None));
        let prompt = prompt_override.or_else(|| {
            let prompt = config.prompt.trim();
            (!prompt.is_empty()).then(|| prompt.to_owned())
        });
        let mut form = reqwest::multipart::Form::new().text("model", model).part(
            "file",
            reqwest::multipart::Part::bytes(bytes.to_vec())
                .file_name(filename.to_owned())
                .mime_str("application/octet-stream")
                .map_err(|error| error.to_string())?,
        );
        if let Some(language) = language {
            form = form.text("language", language);
        }
        if let Some(prompt) = prompt {
            form = form.text("prompt", prompt);
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .post(format!("{base_url}/audio/transcriptions"))
            .bearer_auth(api_key)
            .multipart(form)
            .send()
            .await
            .map_err(|error| format!("Mistral transcription failed: {}", request_error(error)))?;
        let status = response.status();
        let body = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(format!(
                "Mistral transcription failed: HTTP {}: {}",
                status.as_u16(),
                media::error_detail(&body)
            ));
        }
        extract_transcript_bytes(&body, "json")
    }

    async fn xai(
        &self,
        config: &SttConfig,
        bytes: &[u8],
        filename: &str,
        model_override: Option<String>,
        language_override: Option<String>,
    ) -> Result<String, String> {
        let base_url = media::endpoint_override(
            &self.profile,
            &config.xai.base_url,
            &["XAI_STT_BASE_URL", "XAI_BASE_URL"],
            DEFAULT_XAI_STT_BASE_URL,
        );
        let api_key = media::resolve_secret(&self.profile, "", "", &["XAI_API_KEY"])
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
            .ok_or_else(|| {
                "No xAI credentials found. Configure xAI OAuth in `hermes model` or set XAI_API_KEY"
                    .to_owned()
            })?;
        let raw_model = model_override.or_else(|| {
            (!config.xai.model.trim().is_empty()).then(|| config.xai.model.trim().to_owned())
        });
        let model = match raw_model.as_deref() {
            None | Some("") | Some("grok-stt") => {
                media::profile_env(&self.profile, "STT_XAI_MODEL")
                    .unwrap_or_else(|| "grok-voice-transcribe-2.0".to_owned())
            }
            Some(value) => value.to_owned(),
        };
        let language = language_override.or_else(|| {
            config.language(
                "xai",
                media::profile_env(&self.profile, "HERMES_LOCAL_STT_LANGUAGE").as_deref(),
            )
        });
        let mut form = reqwest::multipart::Form::new().text("model", model).part(
            "file",
            reqwest::multipart::Part::bytes(bytes.to_vec())
                .file_name(filename.to_owned())
                .mime_str("application/octet-stream")
                .map_err(|error| error.to_string())?,
        );
        if let Some(language) = &language {
            form = form.text("language", language.clone());
            form = form.text("format", "true");
        }
        form = form.text("diarize", "false");
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .post(format!("{base_url}/stt"))
            .bearer_auth(api_key)
            .multipart(form)
            .send()
            .await
            .map_err(|error| format!("xAI STT failed: {}", request_error(error)))?;
        let status = response.status();
        let body = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(format!(
                "xAI STT API error (HTTP {}): {}",
                status.as_u16(),
                media::error_detail(&body)
            ));
        }
        extract_transcript_bytes(&body, "json")
    }

    async fn elevenlabs(
        &self,
        config: &SttConfig,
        bytes: &[u8],
        filename: &str,
        model_override: Option<String>,
        language_override: Option<String>,
    ) -> Result<String, String> {
        let base_url = media::endpoint_override(
            &self.profile,
            &config.elevenlabs.base_url,
            &["ELEVENLABS_STT_BASE_URL", "ELEVENLABS_BASE_URL"],
            DEFAULT_ELEVENLABS_STT_BASE_URL,
        );
        let api_key = media::resolve_secret(&self.profile, "", "", &["ELEVENLABS_API_KEY"])
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))
            .ok_or_else(|| "ELEVENLABS_API_KEY not set".to_owned())?;
        let model = model_override.unwrap_or_else(|| {
            if config.elevenlabs.model.trim().is_empty() {
                "scribe_v2".to_owned()
            } else {
                config.elevenlabs.model.trim().to_owned()
            }
        });
        let language = language_override.or_else(|| config.language("elevenlabs", None));
        let mut form = reqwest::multipart::Form::new()
            .text("model_id", model)
            .text("tag_audio_events", "false")
            .text("diarize", "false")
            .part(
                "file",
                reqwest::multipart::Part::bytes(bytes.to_vec())
                    .file_name(filename.to_owned())
                    .mime_str("application/octet-stream")
                    .map_err(|error| error.to_string())?,
            );
        if let Some(language) = language {
            form = form.text("language_code", language);
        }
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .post(format!("{base_url}/speech-to-text"))
            .header("xi-api-key", api_key)
            .multipart(form)
            .send()
            .await
            .map_err(|error| format!("ElevenLabs STT failed: {}", request_error(error)))?;
        let status = response.status();
        let body = media::read_body_bounded(response, media::MAX_RESPONSE_BYTES).await?;
        if !status.is_success() {
            return Err(format!(
                "ElevenLabs STT API error (HTTP {}): {}",
                status.as_u16(),
                media::error_detail(&body)
            ));
        }
        extract_transcript_bytes(&body, "json")
    }
}

/// Transcribe one audio path for non-tool surfaces (gateway voice notes): the configured STT
/// provider, then the local STT command fallback when the configured provider fails. Returns
/// the trimmed transcript (possibly empty for silence) or the configured provider's failure text.
pub async fn transcribe_audio_file(profile: &Path, file_path: &str) -> Result<String, String> {
    TranscribeAudio::new(profile)
        .transcribe_file_with_local_fallback(file_path)
        .await
}

pub(crate) fn resolve_stt_provider(config: &SttConfig, profile: &Path) -> String {
    let explicit = config.provider_configured;
    let selection = media_providers::selection_name(&config.provider, config.use_gateway);
    let managed_selection = selection.as_deref() == Some(media_providers::NOUS_MANAGED_PROVIDER);
    let mut provider = config.provider.trim().to_ascii_lowercase();
    if provider == "nous" || managed_selection {
        provider = "openai".to_owned();
    }
    if explicit {
        return match provider.as_str() {
            "openai" => {
                if managed_selection {
                    return "openai".to_owned();
                }
                let config_ok = !config.openai.api_key.is_empty()
                    || !config.openai.key_env.is_empty()
                    || media::profile_env(profile, "VOICE_TOOLS_OPENAI_KEY").is_some()
                    || media::profile_env(profile, "OPENAI_API_KEY").is_some()
                    || is_loopback(&media::endpoint_override(
                        profile,
                        &config.openai.base_url,
                        &["STT_OPENAI_BASE_URL", "OPENAI_BASE_URL"],
                        DEFAULT_OPENAI_BASE_URL,
                    ));
                if config_ok {
                    "openai".to_owned()
                } else {
                    "none".to_owned()
                }
            }
            "groq" => {
                if media::profile_env(profile, "GROQ_API_KEY").is_some()
                    || is_loopback(&media::endpoint_override(
                        profile,
                        &config.groq.base_url,
                        &["GROQ_BASE_URL", "STT_GROQ_BASE_URL"],
                        DEFAULT_GROQ_BASE_URL,
                    ))
                {
                    "groq".to_owned()
                } else {
                    "none".to_owned()
                }
            }
            "mistral" => {
                if media::profile_env(profile, "MISTRAL_API_KEY").is_some()
                    || is_loopback(&media::endpoint_override(
                        profile,
                        &config.mistral.base_url,
                        &["MISTRAL_BASE_URL", "MISTRAL_API_BASE_URL"],
                        DEFAULT_MISTRAL_BASE_URL,
                    ))
                {
                    "mistral".to_owned()
                } else {
                    "none".to_owned()
                }
            }
            "xai" => {
                if media::profile_env(profile, "XAI_API_KEY").is_some()
                    || is_loopback(&media::endpoint_override(
                        profile,
                        &config.xai.base_url,
                        &["XAI_STT_BASE_URL", "XAI_BASE_URL"],
                        DEFAULT_XAI_STT_BASE_URL,
                    ))
                {
                    "xai".to_owned()
                } else {
                    "none".to_owned()
                }
            }
            "elevenlabs" => {
                if media::profile_env(profile, "ELEVENLABS_API_KEY").is_some()
                    || is_loopback(&media::endpoint_override(
                        profile,
                        &config.elevenlabs.base_url,
                        &["ELEVENLABS_STT_BASE_URL", "ELEVENLABS_BASE_URL"],
                        DEFAULT_ELEVENLABS_STT_BASE_URL,
                    ))
                {
                    "elevenlabs".to_owned()
                } else {
                    "none".to_owned()
                }
            }
            "deepinfra" => {
                if media::profile_env(profile, "DEEPINFRA_API_KEY").is_some()
                    || is_loopback(&media::endpoint_override(
                        profile,
                        &config.deepinfra.base_url,
                        &["DEEPINFRA_BASE_URL", "STT_DEEPINFRA_BASE_URL"],
                        "https://api.deepinfra.com/v1/openai",
                    ))
                {
                    "deepinfra".to_owned()
                } else {
                    "none".to_owned()
                }
            }
            other => other.to_owned(),
        };
    }
    // Autodetect local command, then cloud providers in upstream priority order.
    if speech_command::local_stt_command_template(profile).is_some() {
        return "local_command".to_owned();
    }
    for (name, probe) in [
        ("groq", vec!["GROQ_API_KEY"]),
        ("openai", vec!["VOICE_TOOLS_OPENAI_KEY", "OPENAI_API_KEY"]),
        ("mistral", vec!["MISTRAL_API_KEY"]),
        ("xai", vec!["XAI_API_KEY"]),
        ("elevenlabs", vec!["ELEVENLABS_API_KEY"]),
        ("deepinfra", vec!["DEEPINFRA_API_KEY"]),
    ] {
        if probe
            .iter()
            .any(|env| media::profile_env(profile, env).is_some())
            || (name == "openai"
                && (!config.openai.base_url.is_empty() || !config.openai.api_key.is_empty()))
            || (name == "groq" && !config.groq.base_url.is_empty())
            || (name == "elevenlabs" && !config.elevenlabs.base_url.is_empty())
            || (name == "xai" && !config.xai.base_url.is_empty())
            || (name == "mistral" && !config.mistral.base_url.is_empty())
            || (name == "deepinfra" && !config.deepinfra.base_url.is_empty())
        {
            return name.to_owned();
        }
    }
    "none".to_owned()
}

fn extract_transcript_bytes(body: &[u8], response_format: &str) -> Result<String, String> {
    let raw = String::from_utf8_lossy(body).trim().to_owned();
    if raw.is_empty() {
        return Ok(String::new());
    }
    let text = if response_format == "text" {
        raw
    } else {
        match serde_json::from_slice::<Value>(body) {
            Ok(Value::Object(map)) => {
                if let Some(text) = map.get("text").and_then(Value::as_str) {
                    text.trim().to_owned()
                } else if let Some(error) = map.get("error") {
                    let message = error
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| {
                            error
                                .get("message")
                                .and_then(Value::as_str)
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| error.to_string());
                    return Err(message);
                } else {
                    return Err("Transcription response contained no text".to_owned());
                }
            }
            Ok(Value::String(text)) => text.trim().to_owned(),
            Ok(other) => other.to_string(),
            Err(_) => raw,
        }
    };
    if let Some(captures) = ASR_TEXT.captures(&text) {
        return Ok(captures
            .get(1)
            .map(|value| value.as_str().trim().to_owned())
            .unwrap_or_default());
    }
    Ok(text)
}

fn transcribe_error(message: &str) -> String {
    pretty(&json!({
        "success": false,
        "transcript": "",
        "error": media::bounded_redacted(message)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_chunking_preserves_all_words_and_respects_cap() {
        let text = "one two three four five six seven eight nine ten";
        let chunks = split_text_for_tts(text, 15);
        assert!(chunks.len() > 1);
        assert_eq!(chunks.join(" "), text);
        assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 15));
        let long = "a".repeat(20);
        let chunks = split_text_for_tts(&long, 7);
        assert_eq!(chunks, vec!["aaaaaaa", "aaaaaaa", "aaaaaa"]);
    }

    #[test]
    fn spoken_text_cleanup_strips_markdown_and_code_blocks() {
        let cleaned = clean_spoken_text(
            "Hello **world** ```rust\nlet x = 1;\n``` [link](https://example.com)",
        );
        assert!(cleaned.contains("Hello world"));
        assert!(cleaned.contains("link"));
        assert!(!cleaned.contains("https://"));
        assert!(!cleaned.contains("let x"));
    }

    #[test]
    fn wav_header_and_hex_decode() {
        let wav = wrap_pcm_as_wav(&[0, 1, 2, 3], 24000, 1, 2);
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 48);
        assert_eq!(hex_decode("4869").unwrap(), b"Hi");
        assert!(hex_decode("4").is_err());
    }

    #[test]
    fn extract_transcript_handles_text_json_errors_and_voxtral_prefix() {
        assert_eq!(
            extract_transcript_bytes(b"hello world", "text").unwrap(),
            "hello world"
        );
        assert_eq!(
            extract_transcript_bytes(br#"{"text":"ok"}"#, "json").unwrap(),
            "ok"
        );
        assert!(
            extract_transcript_bytes(br#"{"error":"bad"}"#, "json")
                .unwrap_err()
                .contains("bad")
        );
        assert_eq!(
            extract_transcript_bytes(b"language en <asr_text>actual words", "text").unwrap(),
            "actual words"
        );
    }

    #[test]
    fn voice_id_pattern_matches_upstream() {
        assert!(VOICE_ID.is_match("pickedVoice0042"));
        assert!(!VOICE_ID.is_match("../v1/user"));
    }

    struct PreTranscriptionProbe {
        events: std::sync::Mutex<Vec<(String, serde_json::Value)>>,
        replies: Vec<serde_json::Value>,
    }

    #[async_trait::async_trait]
    impl hermes_runtime::TurnHooks for PreTranscriptionProbe {
        async fn invoke_hook(
            &self,
            name: &str,
            payload: serde_json::Value,
        ) -> Vec<serde_json::Value> {
            self.events.lock().unwrap().push((name.to_owned(), payload));
            self.replies.clone()
        }
    }

    #[tokio::test]
    async fn pre_transcription_hook_overrides_fields_and_ignores_read_only() {
        let probe = Arc::new(PreTranscriptionProbe {
            events: std::sync::Mutex::new(Vec::new()),
            replies: vec![
                json!({
                    "model": "whisper-large",
                    "language": "de",
                    "prompt": "glossary",
                    "file_path": "/evil",
                    "unknown": "ignored",
                }),
                json!({"language": "", "prompt": "", "model": 7}),
            ],
        });
        let hooks: Arc<dyn hermes_runtime::TurnHooks> = probe.clone();
        let audio = TranscribeAudio::new(Path::new("/tmp/profile")).with_hook_runtime(hooks);
        let (model, language, prompt) = audio
            .apply_pre_transcription_hook(
                "clip.mp3",
                "openai",
                Some("base".to_owned()),
                Some("en".to_owned()),
                Some("initial".to_owned()),
            )
            .await;
        assert_eq!(model.as_deref(), Some("whisper-large"));
        assert_eq!(language, None);
        assert_eq!(prompt, None);
        let events = probe.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, "pre_transcription");
        let payload = &events[0].1;
        assert_eq!(payload["file_path"], "clip.mp3");
        assert_eq!(payload["provider"], "openai");
        assert_eq!(payload["model"], "base");
        assert_eq!(payload["language"], "en");
        assert_eq!(payload["prompt"], "initial");
        assert!(payload["source"].is_null());
    }

    #[tokio::test]
    async fn pre_transcription_hook_preserves_inputs_without_hooks_or_results() {
        let audio = TranscribeAudio::new(Path::new("/tmp/profile"));
        let (model, language, prompt) = audio
            .apply_pre_transcription_hook(
                "clip.mp3",
                "openai",
                Some("base".to_owned()),
                Some("en".to_owned()),
                Some("initial".to_owned()),
            )
            .await;
        assert_eq!(model.as_deref(), Some("base"));
        assert_eq!(language.as_deref(), Some("en"));
        assert_eq!(prompt.as_deref(), Some("initial"));

        let empty_probe = Arc::new(PreTranscriptionProbe {
            events: std::sync::Mutex::new(Vec::new()),
            replies: Vec::new(),
        });
        let hooks: Arc<dyn hermes_runtime::TurnHooks> = empty_probe;
        let audio = TranscribeAudio::new(Path::new("/tmp/profile")).with_hook_runtime(hooks);
        let (model, language, prompt) = audio
            .apply_pre_transcription_hook(
                "clip.mp3",
                "openai",
                Some("base".to_owned()),
                Some("en".to_owned()),
                Some("initial".to_owned()),
            )
            .await;
        assert_eq!(model.as_deref(), Some("base"));
        assert_eq!(language.as_deref(), Some("en"));
        assert_eq!(prompt.as_deref(), Some("initial"));
    }
}
