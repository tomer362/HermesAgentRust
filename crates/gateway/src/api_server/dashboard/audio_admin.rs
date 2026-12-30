//! Dashboard audio/voice routes (`/api/audio/*`).
//!
//! Bounded port of `hermes_cli/web_routers/audio.py` + `speech/voice/client_config.py` +
//! `speech/voice/live.py`: client-direct voice config resolution, GPT-Live mode/status, ElevenLabs
//! voice listing, base64 TTS speak, base64 audio transcription upload, TTS/STT lease warm-up
//! toggles and the GPT-Live WebRTC SDP session exchange through an injectable `AudioRuntime` seam
//! (default drives the shared Rust speech tools + bounded HTTP calls; tests inject fakes). Live
//! streaming WebSockets `/api/audio/speak-stream` and `/api/audio/transcribe-stream` remain gaps.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use base64::Engine;
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, redact::redact_text, scope};
use hermes_config::env_file;
use hermes_config::media::MediaConfig;
use hermes_tools::media::media_config;

const MAX_TRANSCRIPTION_UPLOAD_BYTES: usize = 25 * 1024 * 1024;
const MAX_VOICES_RESPONSE_BYTES: usize = 1024 * 1024;
const DEFAULT_LIVE_MODEL: &str = "gpt-live-1";
const DEFAULT_LIVE_VOICE: &str = "marin";
const DEFAULT_LIVE_BASE_URL: &str = "https://api.openai.com/v1";

#[derive(Debug)]
pub(super) struct SpeakOutput {
    pub(super) bytes: Vec<u8>,
    pub(super) mime_type: String,
    pub(super) provider: Option<String>,
}

#[derive(Debug)]
pub(super) struct TranscribeOutput {
    pub(super) transcript: String,
    pub(super) provider: Option<String>,
}

#[derive(Debug)]
pub(super) enum SpeakError {
    BadRequest(String),
    Internal(String),
}

#[derive(Debug)]
pub(super) enum TranscribeError {
    BadRequest(String),
    Internal(String),
}

#[derive(Debug)]
pub(super) enum VoicesError {
    Unauthorized,
    Upstream(String),
}

#[derive(Debug)]
pub(super) enum LiveError {
    NoKey(String),
    Upstream(String),
}

#[derive(Default)]
pub(super) struct LeaseState {
    tts: HashSet<String>,
}

#[async_trait]
pub(super) trait AudioRuntime: Send + Sync {
    async fn speak(&self, profile: &Path, text: &str) -> Result<SpeakOutput, SpeakError>;
    async fn transcribe(
        &self,
        profile: &Path,
        audio: &[u8],
        mime_type: &str,
    ) -> Result<TranscribeOutput, TranscribeError>;
    async fn elevenlabs_voices(&self, profile: &Path, api_key: &str) -> Result<Value, VoicesError>;
    async fn voice_live_session(
        &self,
        profile: &Path,
        sdp: &str,
        history: Option<&Value>,
    ) -> Result<Value, LiveError>;
    async fn warm_tts(&self, profile: &Path, lease: &str) -> Result<Value, String>;
    async fn warm_stt(&self, profile: &Path, lease: &str) -> Result<Value, String>;
}

pub(super) struct DefaultAudioRuntime;

fn audio_extension_for_mime(mime: &str) -> &'static str {
    match mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "audio/aac" => ".aac",
        "audio/flac" => ".flac",
        "audio/m4a" | "audio/x-m4a" => ".m4a",
        "audio/mp3" | "audio/mpeg" => ".mp3",
        "audio/mp4" => ".mp4",
        "audio/ogg" => ".ogg",
        "audio/wav" | "audio/x-wav" | "audio/wave" => ".wav",
        "audio/webm" | "video/webm" => ".webm",
        _ => ".webm",
    }
}

fn speak_mime_for_extension(path: &str) -> &'static str {
    match Path::new(path)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "mp3" => "audio/mpeg",
        "ogg" => "audio/ogg",
        "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "flac" => "audio/flac",
        _ => "audio/mpeg",
    }
}

fn parse_speech_json(raw: &str) -> Result<Value, String> {
    serde_json::from_str::<Value>(raw).map_err(|_| "Invalid TTS response".to_owned())
}

#[async_trait]
impl AudioRuntime for DefaultAudioRuntime {
    async fn speak(&self, profile: &Path, text: &str) -> Result<SpeakOutput, SpeakError> {
        let tool = hermes_tools::speech::TextToSpeech::new(profile);
        let raw = tool.invoke(&json!({"text": text})).await;
        let value = parse_speech_json(&raw).map_err(SpeakError::Internal)?;
        if value.get("success").and_then(Value::as_bool) != Some(true) {
            let error = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Speech synthesis failed");
            return Err(SpeakError::BadRequest(redact_text(error)));
        }
        let file_path = value
            .get("file_path")
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
            .ok_or_else(|| SpeakError::Internal("Audio file missing".to_owned()))?;
        let metadata = std::fs::symlink_metadata(file_path)
            .map_err(|_| SpeakError::Internal("Audio file missing".to_owned()))?;
        if !metadata.file_type().is_file() || metadata.len() > 64 * 1024 * 1024 {
            return Err(SpeakError::Internal("Audio file missing".to_owned()));
        }
        let bytes = std::fs::read(file_path)
            .map_err(|error| SpeakError::Internal(format!("Could not read audio: {error}")));
        let _ = std::fs::remove_file(file_path);
        let bytes = bytes?;
        Ok(SpeakOutput {
            bytes,
            mime_type: speak_mime_for_extension(file_path).to_owned(),
            provider: value
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    async fn transcribe(
        &self,
        profile: &Path,
        audio: &[u8],
        mime_type: &str,
    ) -> Result<TranscribeOutput, TranscribeError> {
        let directory = profile.join("cache").join("audio");
        let _ = std::fs::create_dir_all(&directory);
        let extension = audio_extension_for_mime(mime_type);
        let temp = tempfile::Builder::new()
            .prefix("hermes-desktop-voice-")
            .suffix(extension)
            .tempfile_in(&directory)
            .map_err(|error| TranscribeError::Internal(error.to_string()))?;
        std::fs::write(temp.path(), audio)
            .map_err(|error| TranscribeError::Internal(error.to_string()))?;
        let tool = hermes_tools::speech::TranscribeAudio::new(profile);
        let raw = tool
            .invoke(&json!({"file_path": temp.path().display().to_string()}))
            .await;
        let value = serde_json::from_str::<Value>(&raw)
            .map_err(|_| TranscribeError::Internal("Invalid transcription response".to_owned()))?;
        if value.get("success").and_then(Value::as_bool) != Some(true) {
            let error = value
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("Transcription failed");
            if error.to_ascii_lowercase().contains("empty transcript") {
                return Ok(TranscribeOutput {
                    transcript: String::new(),
                    provider: value
                        .get("provider")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                });
            }
            return Err(TranscribeError::BadRequest(redact_text(error)));
        }
        Ok(TranscribeOutput {
            transcript: value
                .get("transcript")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            provider: value
                .get("provider")
                .and_then(Value::as_str)
                .map(str::to_owned),
        })
    }

    async fn elevenlabs_voices(
        &self,
        _profile: &Path,
        api_key: &str,
    ) -> Result<Value, VoicesError> {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .map_err(|error| VoicesError::Upstream(error.to_string()))?;
        let response = client
            .get("https://api.elevenlabs.io/v1/voices")
            .header("Accept", "application/json")
            .header("xi-api-key", api_key)
            .send()
            .await
            .map_err(|error| VoicesError::Upstream(error.to_string()))?;
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            return Err(VoicesError::Unauthorized);
        }
        if status >= 400 {
            return Err(VoicesError::Upstream(format!(
                "ElevenLabs answered {status}"
            )));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|error| VoicesError::Upstream(error.to_string()))?;
        if bytes.len() > MAX_VOICES_RESPONSE_BYTES {
            return Err(VoicesError::Upstream(
                "voice list response too large".to_owned(),
            ));
        }
        let payload: Value = serde_json::from_slice(&bytes)
            .map_err(|error| VoicesError::Upstream(error.to_string()))?;
        let mut voices: Vec<Value> = Vec::new();
        if let Some(items) = payload.get("voices").and_then(Value::as_array) {
            for voice in items {
                let Some(voice_id) = voice
                    .get("voice_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                else {
                    continue;
                };
                let name = voice
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .unwrap_or(voice_id);
                let category = voice
                    .get("category")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let label = if category.is_empty() {
                    name.to_owned()
                } else {
                    format!("{name} ({category})")
                };
                voices.push(json!({"voice_id": voice_id, "name": name, "label": label}));
            }
        }
        voices.sort_by(|left, right| {
            left["label"]
                .as_str()
                .unwrap_or("")
                .to_ascii_lowercase()
                .cmp(&right["label"].as_str().unwrap_or("").to_ascii_lowercase())
        });
        Ok(json!({"available": true, "voices": voices}))
    }

    async fn voice_live_session(
        &self,
        profile: &Path,
        sdp: &str,
        history: Option<&Value>,
    ) -> Result<Value, LiveError> {
        let config = read_config_value(profile);
        let live = config
            .get("voice")
            .and_then(|voice| voice.get("gpt_live"))
            .and_then(Value::as_object);
        let env = profile_env_map(profile);
        let configured_key = live
            .and_then(|live| live.get("api_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let api_key = if !configured_key.is_empty() {
            configured_key.to_owned()
        } else if let Some(key) = env
            .get("VOICE_TOOLS_OPENAI_KEY")
            .filter(|value| !value.trim().is_empty())
        {
            key.trim().to_owned()
        } else {
            env.get("OPENAI_API_KEY")
                .map(|value| value.trim().to_owned())
                .unwrap_or_default()
        };
        if api_key.is_empty() {
            return Err(LiveError::NoKey(
                "GPT-Live needs an OpenAI API key (OPENAI_API_KEY or voice.gpt_live.api_key)"
                    .to_owned(),
            ));
        }
        let base_url = live
            .and_then(|live| live.get("base_url"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(DEFAULT_LIVE_BASE_URL)
            .trim_end_matches('/')
            .to_owned();
        let mut session = json!({
            "model": live.and_then(|live| live.get("model")).and_then(Value::as_str).unwrap_or(DEFAULT_LIVE_MODEL),
            "instructions": live.and_then(|live| live.get("instructions")).and_then(Value::as_str).unwrap_or("You are Hermes, a calm and friendly voice assistant."),
            "audio": {"output": {"voice": live.and_then(|live| live.get("voice")).and_then(Value::as_str).unwrap_or(DEFAULT_LIVE_VOICE)}},
            "delegation": {"type": "client"},
        });
        if let Some(history) = history.filter(|value| !value.is_null()) {
            session["input"] = history.clone();
        }
        let body = json!({
            "session": session,
            "transport": {"type": "webrtc", "sdp": sdp},
        });
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|error| LiveError::Upstream(error.to_string()))?;
        let response = client
            .post(format!("{base_url}/live/sessions"))
            .bearer_auth(&api_key)
            .json(&body)
            .send()
            .await
            .map_err(|error| LiveError::Upstream(error.to_string()))?;
        let status = response.status().as_u16();
        let text = response.text().await.unwrap_or_default();
        if status >= 400 {
            return Err(LiveError::Upstream(format!(
                "GPT-Live session creation failed ({status}): {}",
                redact_text(&text.chars().take(600).collect::<String>())
            )));
        }
        serde_json::from_str::<Value>(&text)
            .map_err(|_| LiveError::Upstream("GPT-Live returned an invalid response".to_owned()))
    }

    async fn warm_tts(&self, profile: &Path, _lease: &str) -> Result<Value, String> {
        let config = media_config(profile).tts;
        Ok(json!({
            "action": "noop",
            "warmed": false,
            "provider": config.provider,
        }))
    }

    async fn warm_stt(&self, profile: &Path, _lease: &str) -> Result<Value, String> {
        let config = media_config(profile).stt;
        Ok(json!({
            "action": "noop",
            "warmed": false,
            "provider": config.provider,
        }))
    }
}

#[cfg(test)]
impl super::DashboardState {
    pub(in crate::api_server::dashboard) fn set_audio_runtime(
        &self,
        runtime: Arc<dyn AudioRuntime>,
    ) {
        *self
            .audio_runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = runtime;
    }
}

fn audio_runtime(state: &GatewayState) -> Arc<dyn AudioRuntime> {
    state
        .dashboard
        .audio_runtime
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

fn profile_env_map(profile: &Path) -> BTreeMap<String, String> {
    env_file::read_profile_env(profile).unwrap_or_default()
}

fn env_value(map: &BTreeMap<String, String>, key: &str) -> String {
    map.get(key)
        .map(|value| value.trim().to_owned())
        .unwrap_or_default()
}

fn read_config_value(profile: &Path) -> Value {
    let raw = hermes_config::profile_config::read_config(profile).unwrap_or_default();
    hermes_config::document::parse_document(&raw).unwrap_or_else(|_| json!({}))
}

fn client_direct_enabled(profile: &Path) -> bool {
    let config = read_config_value(profile);
    match config
        .get("voice")
        .and_then(|voice| voice.get("client_direct"))
    {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "0" | "false" | "no" | "off"
        ),
        _ => true,
    }
}

fn relay(reason: &str) -> Value {
    json!({"mode": "relay", "reason": reason})
}

fn direct(
    wire: &str,
    provider: &str,
    base_url: &str,
    api_key: &str,
    model: &str,
    extra: Value,
) -> Value {
    let mut value = json!({
        "mode": "direct",
        "wire": wire,
        "provider": provider,
        "base_url": base_url,
        "api_key": api_key,
        "model": model,
    });
    if let (Some(target), Some(extra)) = (value.as_object_mut(), extra.as_object()) {
        for (key, item) in extra {
            target.insert(key.clone(), item.clone());
        }
    }
    value
}

const HALLUCINATION_REPEAT_REGEX: &str = "^(?:thank you|thanks|bye|you|ok|okay|the end|[.,!\\s])+$";

fn stt_client_config(
    _profile: &Path,
    media: &MediaConfig,
    env: &BTreeMap<String, String>,
) -> Value {
    let stt = &media.stt;
    if !stt.enabled {
        return relay("stt disabled");
    }
    let provider = stt.provider.trim().to_ascii_lowercase();
    if provider == "local" || provider == "local_command" {
        return relay("local provider");
    }
    if !matches!(
        provider.as_str(),
        "groq" | "mistral" | "openai" | "xai" | "elevenlabs" | "deepinfra"
    ) {
        return relay("command/plugin provider");
    }
    let language = stt
        .language(&provider, env.get("STT_LANGUAGE").map(String::as_str))
        .unwrap_or_default();
    let timeout_s = stt.openai.timeout_secs as f64;
    let extra = json!({
        "language": language,
        "timeout_s": timeout_s,
        "hallucination_filter": {
            "phrases": [],
            "repeat_regex": HALLUCINATION_REPEAT_REGEX,
        },
    });
    let resolved = match provider.as_str() {
        "groq" => {
            let key = env_value(env, "GROQ_API_KEY");
            if key.is_empty() {
                relay("no credentials")
            } else {
                let base = if stt.groq.base_url.trim().is_empty() {
                    env_value(env, "GROQ_BASE_URL")
                } else {
                    stt.groq.base_url.trim().to_owned()
                };
                let base = if base.is_empty() {
                    "https://api.groq.com/openai/v1".to_owned()
                } else {
                    base
                };
                direct(
                    "openai-multipart",
                    "groq",
                    &base,
                    &key,
                    &stt.groq.model,
                    extra,
                )
            }
        }
        "mistral" => {
            let key = env_value(env, "MISTRAL_API_KEY");
            if key.is_empty() {
                relay("no credentials")
            } else {
                let base = if stt.mistral.base_url.trim().is_empty() {
                    "https://api.mistral.ai/v1".to_owned()
                } else {
                    stt.mistral.base_url.trim().to_owned()
                };
                direct(
                    "openai-multipart",
                    "mistral",
                    &base,
                    &key,
                    &stt.mistral.model,
                    extra,
                )
            }
        }
        "openai" => {
            let key_env = stt.openai.key_env.trim();
            let key = if !stt.openai.api_key.trim().is_empty() {
                stt.openai.api_key.trim().to_owned()
            } else if !key_env.is_empty() && !env_value(env, key_env).is_empty() {
                env_value(env, key_env)
            } else if !env_value(env, "OPENAI_API_KEY").is_empty() {
                env_value(env, "OPENAI_API_KEY")
            } else {
                env_value(env, "VOICE_TOOLS_OPENAI_KEY")
            };
            if key.is_empty() {
                relay("no credentials")
            } else {
                let base = if stt.openai.base_url.trim().is_empty() {
                    "https://api.openai.com/v1".to_owned()
                } else {
                    stt.openai.base_url.trim().to_owned()
                };
                direct(
                    "openai-multipart",
                    "openai",
                    &base,
                    &key,
                    &stt.openai.model,
                    extra,
                )
            }
        }
        "xai" => {
            let key = env_value(env, "XAI_API_KEY");
            if key.is_empty() {
                relay("xai oauth (server-managed) or no credentials")
            } else {
                let base = if stt.xai.base_url.trim().is_empty() {
                    let env_base = env_value(env, "XAI_STT_BASE_URL");
                    if env_base.is_empty() {
                        "https://api.x.ai/v1".to_owned()
                    } else {
                        env_base
                    }
                } else {
                    stt.xai.base_url.trim().to_owned()
                };
                let model = if stt.xai.model.trim().is_empty() {
                    "whisper-1".to_owned()
                } else {
                    stt.xai.model.clone()
                };
                direct("xai-stt", "xai", &base, &key, &model, extra)
            }
        }
        "elevenlabs" => {
            let key = env_value(env, "ELEVENLABS_API_KEY");
            if key.is_empty() {
                relay("no credentials")
            } else {
                let base = if stt.elevenlabs.base_url.trim().is_empty() {
                    let env_base = env_value(env, "ELEVENLABS_STT_BASE_URL");
                    if env_base.is_empty() {
                        "https://api.elevenlabs.io/v1".to_owned()
                    } else {
                        env_base
                    }
                } else {
                    stt.elevenlabs.base_url.trim().to_owned()
                };
                direct(
                    "elevenlabs-stt",
                    "elevenlabs",
                    &base,
                    &key,
                    &stt.elevenlabs.model,
                    extra,
                )
            }
        }
        "deepinfra" => {
            let key = env_value(env, "DEEPINFRA_API_KEY");
            if key.is_empty() {
                relay("no credentials")
            } else if stt.deepinfra.model.trim().is_empty() {
                relay("no deepinfra stt model")
            } else {
                let base = if stt.deepinfra.base_url.trim().is_empty() {
                    "https://api.deepinfra.com/v1/openai".to_owned()
                } else {
                    stt.deepinfra.base_url.trim().to_owned()
                };
                direct(
                    "openai-multipart",
                    "deepinfra",
                    &base,
                    &key,
                    &stt.deepinfra.model,
                    extra,
                )
            }
        }
        _ => relay("provider has no client wire"),
    };
    resolved
}

fn tts_client_config(profile: &Path, media: &MediaConfig, env: &BTreeMap<String, String>) -> Value {
    let tts = &media.tts;
    let provider = tts.provider.trim().to_ascii_lowercase();
    if !matches!(
        provider.as_str(),
        "openai"
            | "elevenlabs"
            | "deepinfra"
            | "edge"
            | "minimax"
            | "xai"
            | "mistral"
            | "gemini"
            | "neutts"
            | "kittentts"
            | "piper"
    ) {
        return relay("command/plugin provider");
    }
    let min_len = read_config_value(profile)
        .get("tts")
        .and_then(|tts| tts.get("streaming"))
        .and_then(|streaming| streaming.get("min_len"))
        .and_then(Value::as_u64)
        .unwrap_or(120);
    match provider.as_str() {
        "openai" => {
            let key_env = tts.openai.key_env.trim();
            let key = if !tts.openai.api_key.trim().is_empty() {
                tts.openai.api_key.trim().to_owned()
            } else if !key_env.is_empty() && !env_value(env, key_env).is_empty() {
                env_value(env, key_env)
            } else if !env_value(env, "OPENAI_API_KEY").is_empty() {
                env_value(env, "OPENAI_API_KEY")
            } else {
                env_value(env, "VOICE_TOOLS_OPENAI_KEY")
            };
            if key.is_empty() {
                return relay("openai resolution failed: no credentials");
            }
            let base = if tts.openai.base_url.trim().is_empty() {
                "https://api.openai.com/v1".to_owned()
            } else {
                tts.openai.base_url.trim().to_owned()
            };
            direct(
                "openai-speech",
                "openai",
                &base,
                &key,
                &tts.openai.model,
                json!({
                    "voice": tts.openai.voice,
                    "speed": tts.speed,
                    "min_len": min_len,
                }),
            )
        }
        "elevenlabs" => {
            let key = env_value(env, "ELEVENLABS_API_KEY");
            if key.is_empty() {
                return relay("no credentials");
            }
            let base = if tts.elevenlabs.base_url.trim().is_empty() {
                "https://api.elevenlabs.io/v1".to_owned()
            } else {
                tts.elevenlabs
                    .base_url
                    .trim()
                    .trim_end_matches('/')
                    .to_owned()
            };
            direct(
                "elevenlabs-tts",
                "elevenlabs",
                &base,
                &key,
                &tts.elevenlabs.model_id,
                json!({
                    "voice": tts.elevenlabs.voice_id,
                    "speed": Value::Null,
                    "min_len": min_len,
                }),
            )
        }
        "deepinfra" => {
            let key = env_value(env, "DEEPINFRA_API_KEY");
            if key.is_empty() {
                return relay("no credentials");
            }
            if tts.deepinfra.model.trim().is_empty() {
                return relay("no deepinfra tts model");
            }
            let base = if tts.deepinfra.base_url.trim().is_empty() {
                "https://api.deepinfra.com/v1/openai".to_owned()
            } else {
                tts.deepinfra.base_url.trim().to_owned()
            };
            direct(
                "openai-speech",
                "deepinfra",
                &base,
                &key,
                &tts.deepinfra.model,
                json!({
                    "voice": if tts.deepinfra.voice_id.trim().is_empty() { "af_bella" } else { tts.deepinfra.voice_id.as_str() },
                    "speed": Value::Null,
                    "min_len": min_len,
                }),
            )
        }
        other => relay(&format!("provider '{other}' has no client wire")),
    }
}

fn resolve_profile_query(
    state: &GatewayState,
    query: &std::collections::HashMap<String, String>,
) -> Result<scope::ProfileScope, Response> {
    scope::resolve_query(state, query, true)
}

/// `GET /api/audio/voice-config`.
pub(super) async fn get_voice_config(
    State(state): State<GatewayState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let resolved = match resolve_profile_query(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let result = tokio::task::spawn_blocking(move || {
        let env = profile_env_map(&root);
        let raw = hermes_config::profile_config::read_config(&root).unwrap_or_default();
        let media = MediaConfig::parse(&raw).unwrap_or_default();
        if !client_direct_enabled(&root) {
            let reason = "voice.client_direct disabled";
            let mut stt = relay_value(reason);
            stt["streaming"] = json!(false);
            return json!({
                "ok": true,
                "stt": stt,
                "tts": relay_value(reason),
            });
        }
        let stt = stt_client_config(&root, &media, &env);
        let mut stt = stt;
        if let Some(object) = stt.as_object_mut() {
            object.insert("streaming".to_owned(), json!(false));
        }
        let tts = tts_client_config(&root, &media, &env);
        json!({"ok": true, "stt": stt, "tts": tts})
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Client voice-config resolution failed",
        ),
    }
}

fn relay_value(reason: &str) -> Value {
    json!({"mode": "relay", "reason": reason})
}

/// `GET /api/audio/voice-live/status`.
pub(super) async fn get_voice_live_status(
    State(state): State<GatewayState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let resolved = match resolve_profile_query(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let root = resolved.root.clone();
    let result = tokio::task::spawn_blocking(move || {
        let config = read_config_value(&root);
        let voice = config.get("voice").and_then(Value::as_object);
        let mode_raw = voice
            .and_then(|voice| voice.get("voice_chat_mode"))
            .and_then(Value::as_str)
            .unwrap_or("chained")
            .trim()
            .to_ascii_lowercase()
            .replace('_', "-");
        let mode = if matches!(mode_raw.as_str(), "gpt-live" | "gptlive" | "live") {
            "gpt-live"
        } else {
            "chained"
        };
        let live = voice
            .and_then(|voice| voice.get("gpt_live"))
            .and_then(Value::as_object);
        let env = profile_env_map(&root);
        let configured_key = live
            .and_then(|live| live.get("api_key"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let has_key = !configured_key.is_empty()
            || !env_value(&env, "OPENAI_API_KEY").is_empty()
            || !env_value(&env, "VOICE_TOOLS_OPENAI_KEY").is_empty();
        json!({
            "ok": true,
            "mode": mode,
            "available": has_key,
            "reason": if has_key { Value::Null } else { json!("no OpenAI API key (set OPENAI_API_KEY or voice.gpt_live.api_key)") },
            "model": live.and_then(|live| live.get("model")).and_then(Value::as_str).unwrap_or(DEFAULT_LIVE_MODEL),
            "voice": live.and_then(|live| live.get("voice")).and_then(Value::as_str).unwrap_or(DEFAULT_LIVE_VOICE),
        })
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "GPT-Live status resolution failed",
        ),
    }
}

fn parse_object(body: &[u8]) -> Option<Map<String, Value>> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Some(object),
        _ => None,
    }
}

/// `POST /api/audio/voice-live/session`.
pub(super) async fn create_voice_live_session(
    State(state): State<GatewayState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let sdp = object
        .get("sdp")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if sdp.trim().is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "An SDP offer is required");
    }
    let resolved = match resolve_profile_query(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let history = object.get("history").cloned();
    let runtime = audio_runtime(&state);
    let root = resolved.root.clone();
    match runtime
        .voice_live_session(&root, &sdp, history.as_ref())
        .await
    {
        Ok(mut value) => {
            if let Some(map) = value.as_object_mut() {
                map.insert("ok".to_owned(), json!(true));
            }
            Json(value).into_response()
        }
        Err(LiveError::NoKey(message)) => {
            json_error(StatusCode::SERVICE_UNAVAILABLE, redact_text(&message))
        }
        Err(LiveError::Upstream(message)) => {
            json_error(StatusCode::BAD_GATEWAY, redact_text(&message))
        }
    }
}

/// `GET /api/audio/elevenlabs/voices`.
pub(super) async fn get_elevenlabs_voices(
    State(state): State<GatewayState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let resolved = match resolve_profile_query(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let env = profile_env_map(&resolved.root);
    let api_key = env_value(&env, "ELEVENLABS_API_KEY");
    if api_key.is_empty() {
        return Json(json!({"available": false, "voices": []})).into_response();
    }
    let runtime = audio_runtime(&state);
    match runtime.elevenlabs_voices(&resolved.root, &api_key).await {
        Ok(mut value) => {
            if !value.is_object() {
                value = json!({"available": true, "voices": []});
            }
            Json(value).into_response()
        }
        Err(VoicesError::Unauthorized) => {
            Json(json!({"available": false, "voices": [], "error": "unauthorized"})).into_response()
        }
        Err(VoicesError::Upstream(message)) => {
            let _ = message;
            json_error(StatusCode::BAD_GATEWAY, "Could not load ElevenLabs voices")
        }
    }
}

/// `POST /api/audio/transcribe`.
pub(super) async fn transcribe_audio_upload(
    State(state): State<GatewayState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let data_url = object
        .get("data_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let Some((header, encoded)) = data_url.split_once(',') else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid audio payload");
    };
    if !data_url.starts_with("data:") {
        return json_error(StatusCode::BAD_REQUEST, "Invalid audio payload");
    }
    if !header.contains(";base64") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Audio payload must be base64 encoded",
        );
    }
    let header_mime = header
        .strip_prefix("data:")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("");
    let mime_type = object
        .get("mime_type")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(if header_mime.is_empty() {
            "audio/webm"
        } else {
            header_mime
        })
        .to_owned();
    let normalized = mime_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !(normalized.starts_with("audio/") || normalized == "video/webm") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Payload must be an audio recording",
        );
    }
    let audio = match base64::engine::general_purpose::STANDARD.decode(encoded) {
        Ok(bytes) => bytes,
        Err(_) => {
            return json_error(StatusCode::BAD_REQUEST, "Audio payload is not valid base64");
        }
    };
    if audio.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "Audio recording is empty");
    }
    if audio.len() > MAX_TRANSCRIPTION_UPLOAD_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Audio recording is too large",
        );
    }
    let resolved = match resolve_profile_query(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let runtime = audio_runtime(&state);
    match runtime.transcribe(&resolved.root, &audio, &mime_type).await {
        Ok(output) => Json(json!({
            "ok": true,
            "transcript": output.transcript.trim(),
            "provider": output.provider,
        }))
        .into_response(),
        Err(TranscribeError::BadRequest(message)) => {
            json_error(StatusCode::BAD_REQUEST, redact_text(&message))
        }
        Err(TranscribeError::Internal(message)) => {
            json_error(StatusCode::INTERNAL_SERVER_ERROR, redact_text(&message))
        }
    }
}

/// `POST /api/audio/speak`.
pub(super) async fn speak_text(
    State(state): State<GatewayState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let text = object
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if text.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "Text is required");
    }
    let resolved = match resolve_profile_query(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let runtime = audio_runtime(&state);
    match runtime.speak(&resolved.root, &text).await {
        Ok(output) => {
            let encoded = base64::engine::general_purpose::STANDARD.encode(&output.bytes);
            Json(json!({
                "ok": true,
                "data_url": format!("data:{};base64,{encoded}", output.mime_type),
                "mime_type": output.mime_type,
                "provider": output.provider,
            }))
            .into_response()
        }
        Err(SpeakError::BadRequest(message)) => {
            json_error(StatusCode::BAD_REQUEST, redact_text(&message))
        }
        Err(SpeakError::Internal(message)) => {
            json_error(StatusCode::INTERNAL_SERVER_ERROR, redact_text(&message))
        }
    }
}

fn redact_result_error(value: &mut Value) {
    if let Some(error) = value.get_mut("error") {
        if let Some(text) = error.as_str() {
            let redacted = redact_text(text);
            *error = json!(redacted);
        }
    }
}

fn merge_result(base: &mut Value, extra: Value) {
    if let (Some(target), Some(source)) = (base.as_object_mut(), extra.as_object()) {
        for (key, value) in source {
            target.insert(key.clone(), value.clone());
        }
    }
}

/// `POST /api/audio/tts-lease`.
pub(super) async fn tts_lease(
    State(state): State<GatewayState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let lease = object
        .get("lease")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if lease.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "lease is required");
    }
    let active = object
        .get("active")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let resolved = match resolve_profile_query(&state, &query) {
        Ok(resolved) => Some(resolved),
        Err(response) => {
            if active {
                return response;
            }
            None
        }
    };
    let runtime = audio_runtime(&state);
    let mut payload = if active {
        let Some(resolved) = resolved.as_ref() else {
            return json_error(StatusCode::NOT_FOUND, "Profile not found.");
        };
        match runtime.warm_tts(&resolved.root, &lease).await {
            Ok(mut value) => {
                redact_result_error(&mut value);
                value
            }
            Err(error) => json!({"action": "error", "error": redact_text(&error)}),
        }
    } else {
        json!({})
    };
    let (leases, released) = {
        let mut registry = state
            .dashboard
            .audio_leases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if active {
            registry.tts.insert(lease.clone());
            (registry.tts.len(), 0usize)
        } else {
            let removed = registry.tts.remove(&lease);
            let remaining = registry.tts.len();
            (remaining, usize::from(removed && remaining == 0))
        }
    };
    if let Some(map) = payload.as_object_mut() {
        map.insert("ok".to_owned(), json!(true));
        map.insert("lease".to_owned(), json!(lease));
        map.insert("active".to_owned(), json!(active));
        map.insert("leases".to_owned(), json!(leases));
        if !active {
            map.insert("released".to_owned(), json!(released));
        }
    }
    Json(payload).into_response()
}

/// `POST /api/audio/stt-lease`.
pub(super) async fn stt_lease(
    State(state): State<GatewayState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let Some(object) = parse_object(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let lease = object
        .get("lease")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if lease.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "lease is required");
    }
    let active = object
        .get("active")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let resolved = match resolve_profile_query(&state, &query) {
        Ok(resolved) => resolved,
        Err(response) => return response,
    };
    let payload = if active {
        let runtime = audio_runtime(&state);
        match runtime.warm_stt(&resolved.root, &lease).await {
            Ok(mut value) => {
                redact_result_error(&mut value);
                value
            }
            Err(error) => json!({"action": "error", "error": redact_text(&error)}),
        }
    } else {
        json!({})
    };
    let mut response = json!({
        "ok": true,
        "lease": lease,
        "active": active,
    });
    merge_result(&mut response, payload);
    Json(response).into_response()
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/audio/transcribe", post(transcribe_audio_upload))
        .route("/api/audio/voice-config", get(get_voice_config))
        .route("/api/audio/voice-live/status", get(get_voice_live_status))
        .route(
            "/api/audio/voice-live/session",
            post(create_voice_live_session),
        )
        .route("/api/audio/elevenlabs/voices", get(get_elevenlabs_voices))
        .route("/api/audio/speak", post(speak_text))
        .route("/api/audio/tts-lease", post(tts_lease))
        .route("/api/audio/stt-lease", post(stt_lease))
}
