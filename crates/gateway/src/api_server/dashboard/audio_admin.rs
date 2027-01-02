//! Dashboard audio/voice routes (`/api/audio/*`).
//!
//! Bounded port of `hermes_cli/web_routers/audio.py` + `speech/voice/client_config.py` +
//! `speech/voice/live.py`: client-direct voice config resolution, GPT-Live mode/status, ElevenLabs
//! voice listing, base64 TTS speak, base64 audio transcription upload, TTS/STT lease warm-up
//! toggles and the GPT-Live WebRTC SDP session exchange through an injectable `AudioRuntime` seam
//! (default drives the shared Rust speech tools + bounded HTTP calls; tests inject fakes). Live
//! streaming WebSockets `/api/audio/speak-stream` (text deltas -> int16 mono PCM) and
//! `/api/audio/transcribe-stream` (PCM frames -> partial/final text) use scoped socket tickets,
//! origin checks, bounded frames and injectable streaming seams.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::super::GatewayState;
use super::{audit, json_error, redact::redact_text, scope, ws};
use hermes_config::env_file;
use hermes_config::media::MediaConfig;
use hermes_tools::media::media_config;
use hermes_tools::media_providers::{EnvManagedGateway, ManagedGateway, MediaProviderRegistry};
use hermes_tools::speech_streaming::{
    INPUT_RATE, Resampler, StreamingConnector, TungsteniteStreamingConnector,
};
use hermes_tools::speech_tts_streaming::{
    ReqwestStreamingTtsHttp, StreamingTtsHttp, StreamingTtsWebSocketConnector,
    TungsteniteStreamingTtsWebSocketConnector, stream_sentence_with_registry,
};

const MAX_TRANSCRIPTION_UPLOAD_BYTES: usize = 25 * 1024 * 1024;
const MAX_VOICES_RESPONSE_BYTES: usize = 1024 * 1024;
const MAX_AUDIO_STREAM_FRAME_BYTES: usize = 256 * 1024;
const MAX_SPEAK_STREAM_TEXT_BYTES: usize = 64 * 1024;
const MAX_SPEAK_SYNTHESIS_CHARS: usize = 4000;
const MAX_SPEAK_BUFFER_CHARS: usize = 16 * 1024;
const MAX_SPEAK_PCM_CHUNK_BYTES: usize = 32 * 1024;
const MAX_SPEAK_PCM_BYTES: usize = 64 * 1024 * 1024;
const SPEAK_DECODE_TIMEOUT_SECS: u64 = 60;
const DEFAULT_SPEAK_SAMPLE_RATE: u32 = 24_000;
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
pub(super) struct SpeakPcm {
    pub(super) bytes: Vec<u8>,
    pub(super) sample_rate: u32,
    pub(super) channels: u16,
}

#[derive(Debug)]
pub(super) struct TranscribeOutput {
    pub(super) transcript: String,
    pub(super) provider: Option<String>,
}

/// One open streaming STT session; partial text is sent through the runtime's channel.
#[async_trait]
pub(super) trait TranscribeStreamSession: Send {
    fn set_input_rate(&mut self, sample_rate: u32) -> Result<(), String>;
    async fn push_audio(&mut self, bytes: Vec<u8>) -> Result<(), String>;
    async fn finalize(self: Box<Self>) -> Result<TranscribeOutput, String>;
    fn cancel(self: Box<Self>);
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

    /// Open a live streaming STT session; `Ok(None)` means the configured provider has no live
    /// STT so the client falls back to `POST /api/audio/transcribe`.
    async fn open_transcribe_stream(
        &self,
        _profile: &Path,
        _partials: mpsc::Sender<String>,
    ) -> Result<Option<Box<dyn TranscribeStreamSession>>, String> {
        Ok(None)
    }

    /// Synthesize one sentence into signed 16-bit mono PCM for `/api/audio/speak-stream`.
    async fn synthesize_sentence(
        &self,
        profile: &Path,
        text: &str,
    ) -> Result<SpeakPcm, SpeakError> {
        synthesize_sentence_sync(profile, text, &DefaultSpeakAudioDecoder::default()).await
    }
}

/// Injectable process seam for decoding non-WAV TTS audio into 16-bit mono PCM.
#[async_trait]
pub(super) trait SpeakAudioDecodeRunner: Send + Sync {
    async fn decode_s16le_mono(&self, input: Vec<u8>, sample_rate: u32) -> Result<Vec<u8>, String>;
}

/// Production ffmpeg decoder (`-f s16le -ac 1 -ar 24000 pipe:1`), bounded by a 60s timeout and
/// the 64 MiB speak-stream audio cap. Missing binaries surface the upstream guidance message.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FfmpegSpeakDecodeRunner;

#[async_trait]
impl SpeakAudioDecodeRunner for FfmpegSpeakDecodeRunner {
    async fn decode_s16le_mono(&self, input: Vec<u8>, sample_rate: u32) -> Result<Vec<u8>, String> {
        use tokio::io::AsyncWriteExt;
        let mut command = tokio::process::Command::new("ffmpeg");
        command
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-i",
                "pipe:0",
                "-f",
                "s16le",
                "-ac",
                "1",
                "-ar",
                &sample_rate.to_string(),
                "pipe:1",
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = command.spawn().map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                "ffmpeg is required to decode TTS audio for speak-stream".to_owned()
            } else {
                format!("ffmpeg decode failed to start: {error}")
            }
        })?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| "ffmpeg decode stdin unavailable".to_owned())?;
        let writer = async move {
            let _ = stdin.write_all(&input).await;
            let _ = stdin.shutdown().await;
        };
        let decode = async move {
            let (_, output) = tokio::join!(writer, child.wait_with_output());
            output
        };
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(SPEAK_DECODE_TIMEOUT_SECS),
            decode,
        )
        .await
        .map_err(|_| "TTS audio decode timed out".to_owned())?
        .map_err(|error| format!("TTS audio decode failed: {error}"))?;
        if !output.status.success() {
            let stderr: String = String::from_utf8_lossy(&output.stderr)
                .chars()
                .take(200)
                .collect();
            return Err(format!("TTS audio decode failed: {stderr}"));
        }
        if output.stdout.is_empty() {
            return Err("TTS audio decode failed: no audio produced".to_owned());
        }
        if output.stdout.len() > MAX_SPEAK_PCM_BYTES {
            return Err("TTS audio decode output too large".to_owned());
        }
        Ok(output.stdout)
    }
}

/// Injectable audio decoder seam used by the default `speak-stream` runtime.
#[async_trait]
pub(super) trait SpeakAudioDecoder: Send + Sync {
    async fn decode(&self, bytes: &[u8]) -> Result<SpeakPcm, String>;
}

/// WAV fast path (16-bit mono PCM) with the ffmpeg runner fallback for every other container.
pub(super) struct DefaultSpeakAudioDecoder {
    runner: Arc<dyn SpeakAudioDecodeRunner>,
}

impl Default for DefaultSpeakAudioDecoder {
    fn default() -> Self {
        Self {
            runner: Arc::new(FfmpegSpeakDecodeRunner),
        }
    }
}

impl DefaultSpeakAudioDecoder {
    #[cfg(test)]
    pub(super) fn with_runner(runner: Arc<dyn SpeakAudioDecodeRunner>) -> Self {
        Self { runner }
    }
}

#[async_trait]
impl SpeakAudioDecoder for DefaultSpeakAudioDecoder {
    async fn decode(&self, bytes: &[u8]) -> Result<SpeakPcm, String> {
        if bytes.len() >= 12
            && &bytes[..4] == b"RIFF"
            && &bytes[8..12] == b"WAVE"
            && let Ok(pcm) = decode_wav_pcm(bytes)
            && !pcm.bytes.is_empty()
        {
            return Ok(pcm);
        }
        let pcm = self
            .runner
            .decode_s16le_mono(bytes.to_vec(), DEFAULT_SPEAK_SAMPLE_RATE)
            .await?;
        if pcm.is_empty() {
            return Err("TTS audio decoded to silence".to_owned());
        }
        Ok(SpeakPcm {
            bytes: pcm,
            sample_rate: DEFAULT_SPEAK_SAMPLE_RATE,
            channels: 1,
        })
    }
}

pub(super) struct DefaultAudioRuntime {
    tts_http: Arc<dyn StreamingTtsHttp>,
    tts_websocket: Arc<dyn StreamingTtsWebSocketConnector>,
    managed_gateway: Arc<dyn ManagedGateway>,
    decoder: Arc<dyn SpeakAudioDecoder>,
    streaming_connector: Arc<dyn StreamingConnector>,
    providers: Arc<MediaProviderRegistry>,
}

impl Default for DefaultAudioRuntime {
    fn default() -> Self {
        Self {
            tts_http: Arc::new(ReqwestStreamingTtsHttp),
            tts_websocket: Arc::new(TungsteniteStreamingTtsWebSocketConnector::default()),
            managed_gateway: Arc::new(EnvManagedGateway),
            decoder: Arc::new(DefaultSpeakAudioDecoder::default()),
            streaming_connector: Arc::new(TungsteniteStreamingConnector::default()),
            providers: Arc::new(MediaProviderRegistry::new()),
        }
    }
}

impl DefaultAudioRuntime {
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn with_seams(
        tts_http: Arc<dyn StreamingTtsHttp>,
        tts_websocket: Arc<dyn StreamingTtsWebSocketConnector>,
        managed_gateway: Arc<dyn ManagedGateway>,
        decoder: Arc<dyn SpeakAudioDecoder>,
        streaming_connector: Arc<dyn StreamingConnector>,
    ) -> Self {
        Self {
            tts_http,
            tts_websocket,
            managed_gateway,
            decoder,
            streaming_connector,
            providers: Arc::new(MediaProviderRegistry::new()),
        }
    }

    /// Inject media plugin providers (plugin PCM streaming adaptation) for tests/hosts.
    #[cfg(test)]
    pub(super) fn with_providers(mut self, providers: Arc<MediaProviderRegistry>) -> Self {
        self.providers = providers;
        self
    }
}

struct DefaultTranscribeStreamSession {
    session: hermes_tools::speech_streaming::StreamingSession,
    resampler: Option<Resampler>,
}

#[async_trait]
impl TranscribeStreamSession for DefaultTranscribeStreamSession {
    fn set_input_rate(&mut self, sample_rate: u32) -> Result<(), String> {
        if sample_rate == 0 {
            return Err("unsupported sample_rate 0".to_owned());
        }
        self.resampler =
            (sample_rate != INPUT_RATE).then(|| Resampler::new(sample_rate, INPUT_RATE));
        Ok(())
    }

    async fn push_audio(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        let pcm = match &mut self.resampler {
            Some(resampler) => resampler.process(&bytes),
            None => bytes,
        };
        self.session.push_audio(&pcm)
    }

    async fn finalize(self: Box<Self>) -> Result<TranscribeOutput, String> {
        let DefaultTranscribeStreamSession { mut session, .. } = *self;
        let result = tokio::task::spawn_blocking(move || session.finalize())
            .await
            .map_err(|error| format!("live STT finalize task failed: {error}"))?;
        if result.get("success").and_then(Value::as_bool) == Some(true) {
            Ok(TranscribeOutput {
                transcript: result
                    .get("transcript")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                provider: result
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            })
        } else {
            Err(redact_text(
                result
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("transcription failed"),
            ))
        }
    }

    fn cancel(self: Box<Self>) {
        let DefaultTranscribeStreamSession { mut session, .. } = *self;
        let _ = session.cancel();
    }
}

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

    async fn open_transcribe_stream(
        &self,
        profile: &Path,
        partials: mpsc::Sender<String>,
    ) -> Result<Option<Box<dyn TranscribeStreamSession>>, String> {
        let connector = Arc::clone(&self.streaming_connector);
        let profile = profile.to_path_buf();
        let session = tokio::task::spawn_blocking(move || {
            let callback = Box::new(move |text: &str| {
                let _ = partials.try_send(text.to_owned());
            });
            hermes_tools::speech_streaming::open_streaming_session(
                &profile,
                connector.as_ref(),
                Some(callback),
            )
        })
        .await
        .map_err(|error| format!("live STT session task failed: {error}"))?;
        Ok(session.map(|session| {
            Box::new(DefaultTranscribeStreamSession {
                session,
                resampler: None,
            }) as Box<dyn TranscribeStreamSession>
        }))
    }

    async fn synthesize_sentence(
        &self,
        profile: &Path,
        text: &str,
    ) -> Result<SpeakPcm, SpeakError> {
        let config = media_config(profile).tts;
        if let Ok(Some(audio)) = stream_sentence_with_registry(
            profile,
            &config,
            None,
            text,
            self.tts_http.as_ref(),
            self.tts_websocket.as_ref(),
            self.managed_gateway.as_ref(),
            self.providers.as_ref(),
        )
        .await
        {
            let bytes = audio.bytes();
            if bytes.is_empty() {
                return Err(SpeakError::Internal(
                    "TTS audio decoded to silence".to_owned(),
                ));
            }
            return Ok(SpeakPcm {
                bytes,
                sample_rate: audio.sample_rate,
                channels: audio.channels,
            });
        }
        synthesize_sentence_sync(profile, text, self.decoder.as_ref()).await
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
/// Upstream `speech.voice_mode_transcript.WHISPER_HALLUCINATIONS` (sorted snapshot).
const WHISPER_HALLUCINATION_PHRASES: [&str; 17] = [
    "amara.org",
    "bye",
    "like and subscribe",
    "please subscribe",
    "sottotitoli creati dalla comunità amara.org",
    "sous-titres",
    "sous-titres réalisés par la communauté d'amara.org",
    "subscribe to my channel",
    "thank you",
    "thank you for watching",
    "thanks for watching",
    "the end",
    "untertitel von stephanie geiges",
    "www.mooji.org",
    "you",
    "продолжение следует",
    "ご視聴ありがとうございました",
];

fn managed_audio_selection(provider: &str, use_gateway: bool) -> bool {
    hermes_tools::media_providers::selection_name(provider, use_gateway).as_deref()
        == Some(hermes_tools::media_providers::NOUS_MANAGED_PROVIDER)
}

fn managed_openai_audio_route(profile: &Path, section: &str) -> Result<(String, String), String> {
    let route = hermes_tools::media_providers::resolve_openai_audio_gateway(
        profile,
        section,
        Some(hermes_tools::media_providers::NOUS_MANAGED_PROVIDER),
        &EnvManagedGateway,
    )?
    .ok_or_else(|| {
        hermes_tools::media_providers::selection_error(
            section,
            hermes_tools::media_providers::NOUS_MANAGED_PROVIDER,
            "the Nous Tool Gateway is not available (not entitled or unreachable)",
        )
    })?;
    Ok((route.v1_origin(), route.user_token))
}

fn deepinfra_base_url(configured: &str, env: &BTreeMap<String, String>) -> String {
    if !configured.trim().is_empty() {
        return configured.trim().trim_end_matches('/').to_owned();
    }
    let env_base = env_value(env, "DEEPINFRA_BASE_URL");
    if env_base.is_empty() {
        hermes_tools::deepinfra_catalog::DEFAULT_BASE_URL.to_owned()
    } else {
        env_base.trim_end_matches('/').to_owned()
    }
}

fn deepinfra_picker_models(configured: &str, live_models: &[String]) -> Vec<String> {
    let mut models: Vec<String> = Vec::new();
    for candidate in std::iter::once(configured).chain(live_models.iter().map(String::as_str)) {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && !models.iter().any(|model| model == trimmed) {
            models.push(trimmed.to_owned());
        }
    }
    models
}

/// Live DeepInfra `stt`/`tts` catalog rows for the active provider; empty for other providers,
/// missing credentials, or an unreachable catalog (negative-cached by the shared helper).
async fn deepinfra_audio_models(
    media: &MediaConfig,
    env: &BTreeMap<String, String>,
    tag: &str,
) -> Vec<String> {
    let (provider, use_gateway, enabled, base_configured) = if tag == "stt" {
        (
            media.stt.provider.as_str(),
            media.stt.use_gateway,
            media.stt.enabled,
            media.stt.deepinfra.base_url.as_str(),
        )
    } else {
        (
            media.tts.provider.as_str(),
            media.tts.use_gateway,
            true,
            media.tts.deepinfra.base_url.as_str(),
        )
    };
    if !enabled {
        return Vec::new();
    }
    let selection = hermes_tools::media_providers::selection_name(provider, use_gateway);
    if selection.as_deref() != Some("deepinfra") {
        return Vec::new();
    }
    let key = env_value(env, "DEEPINFRA_API_KEY");
    if key.is_empty() {
        return Vec::new();
    }
    let base = deepinfra_base_url(base_configured, env);
    hermes_tools::deepinfra_catalog::model_ids(&base, Some(&key), tag, Duration::from_secs(5)).await
}

#[cfg(test)]
fn stt_client_config(profile: &Path, media: &MediaConfig, env: &BTreeMap<String, String>) -> Value {
    stt_client_config_with_models(profile, media, env, &[])
}

fn stt_client_config_with_models(
    profile: &Path,
    media: &MediaConfig,
    env: &BTreeMap<String, String>,
    live_models: &[String],
) -> Value {
    let stt = &media.stt;
    if !stt.enabled {
        return relay("stt disabled");
    }
    let managed = managed_audio_selection(&stt.provider, stt.use_gateway);
    let provider = if managed {
        "openai".to_owned()
    } else {
        stt.provider.trim().to_ascii_lowercase()
    };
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
            "phrases": WHISPER_HALLUCINATION_PHRASES,
            "repeat_regex": HALLUCINATION_REPEAT_REGEX,
        },
    });
    match provider.as_str() {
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
            if managed {
                return match managed_openai_audio_route(profile, "stt") {
                    Ok((base, token)) => {
                        let model = if stt.openai.model.trim().is_empty() {
                            "whisper-1".to_owned()
                        } else {
                            stt.openai.model.clone()
                        };
                        direct("openai-multipart", "openai", &base, &token, &model, extra)
                    }
                    Err(error) => relay(&format!("openai resolution failed: {error}")),
                };
            }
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
            } else {
                let base = deepinfra_base_url(&stt.deepinfra.base_url, env);
                let configured = stt.deepinfra.model.trim();
                let models = deepinfra_picker_models(configured, live_models);
                let model = if !configured.is_empty() {
                    configured.to_owned()
                } else {
                    models.first().cloned().unwrap_or_default()
                };
                if model.is_empty() {
                    relay("no deepinfra stt model")
                } else {
                    let mut extra = extra;
                    if let Some(object) = extra.as_object_mut() {
                        object.insert("models".to_owned(), json!(models));
                    }
                    direct("openai-multipart", "deepinfra", &base, &key, &model, extra)
                }
            }
        }
        _ => relay("provider has no client wire"),
    }
}

#[cfg(test)]
fn tts_client_config(profile: &Path, media: &MediaConfig, env: &BTreeMap<String, String>) -> Value {
    tts_client_config_with_models(profile, media, env, &[])
}

fn tts_client_config_with_models(
    profile: &Path,
    media: &MediaConfig,
    env: &BTreeMap<String, String>,
    live_models: &[String],
) -> Value {
    let tts = &media.tts;
    let managed = managed_audio_selection(&tts.provider, tts.use_gateway);
    let provider = if managed {
        "openai".to_owned()
    } else {
        tts.provider.trim().to_ascii_lowercase()
    };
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
    let min_len = media.tts.streaming.min_len;
    match provider.as_str() {
        "openai" => {
            let mut extra_body = Map::new();
            if !tts.openai.language.trim().is_empty() {
                extra_body.insert("lang_code".to_owned(), json!(tts.openai.language.trim()));
            }
            if !tts.openai.consent_attestation.trim().is_empty() {
                extra_body.insert(
                    "consent_attestation".to_owned(),
                    json!(tts.openai.consent_attestation.trim()),
                );
            }
            let mut extra = json!({
                "voice": if tts.openai.voice.trim().is_empty() { "alloy" } else { tts.openai.voice.as_str() },
                "speed": tts.speed,
                "min_len": min_len,
            });
            if !extra_body.is_empty() {
                extra["extra_body"] = Value::Object(extra_body);
            }
            if managed {
                return match managed_openai_audio_route(profile, "tts") {
                    Ok((base, token)) => {
                        let configured = tts.openai.model.trim();
                        let model = if tts.openai.base_url.trim().is_empty()
                            && !matches!(configured, "gpt-4o-mini-tts" | "tts-1" | "tts-1-hd")
                        {
                            "gpt-4o-mini-tts".to_owned()
                        } else {
                            tts.openai.model.clone()
                        };
                        direct("openai-speech", "openai", &base, &token, &model, extra)
                    }
                    Err(error) => relay(&format!("openai resolution failed: {error}")),
                };
            }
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
                extra,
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
            let base = deepinfra_base_url(&tts.deepinfra.base_url, env);
            let configured = tts.deepinfra.model.trim();
            let models = deepinfra_picker_models(configured, live_models);
            let model = if !configured.is_empty() {
                configured.to_owned()
            } else {
                models.first().cloned().unwrap_or_default()
            };
            if model.is_empty() {
                return relay("no deepinfra tts model");
            }
            direct(
                "openai-speech",
                "deepinfra",
                &base,
                &key,
                &model,
                json!({
                    "voice": if tts.deepinfra.voice_id.trim().is_empty() { "af_bella" } else { tts.deepinfra.voice_id.as_str() },
                    "speed": Value::Null,
                    "min_len": min_len,
                    "models": models,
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

async fn resolve_voice_config(root: &Path) -> Result<Value, String> {
    let blocking_root = root.to_path_buf();
    let (env, media, streaming, client_direct) = tokio::task::spawn_blocking(move || {
        let env = profile_env_map(&blocking_root);
        let raw = hermes_config::profile_config::read_config(&blocking_root).unwrap_or_default();
        let media = MediaConfig::parse(&raw).unwrap_or_default();
        let streaming = hermes_tools::speech_streaming::streaming_available(&blocking_root);
        let client_direct = client_direct_enabled(&blocking_root);
        (env, media, streaming, client_direct)
    })
    .await
    .map_err(|_| "Client voice-config resolution failed".to_owned())?;
    if !client_direct {
        let reason = "voice.client_direct disabled";
        let mut stt = relay_value(reason);
        stt["streaming"] = json!(streaming);
        return Ok(json!({
            "ok": true,
            "stt": stt,
            "tts": relay_value(reason),
        }));
    }
    let (stt_live, tts_live) = tokio::join!(
        deepinfra_audio_models(&media, &env, "stt"),
        deepinfra_audio_models(&media, &env, "tts")
    );
    let mut stt = stt_client_config_with_models(root, &media, &env, &stt_live);
    if let Some(object) = stt.as_object_mut() {
        object.insert("streaming".to_owned(), json!(streaming));
    }
    let tts = tts_client_config_with_models(root, &media, &env, &tts_live);
    Ok(json!({"ok": true, "stt": stt, "tts": tts}))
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
    match resolve_voice_config(&resolved.root).await {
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
    if let Some(error) = value.get_mut("error")
        && let Some(text) = error.as_str()
    {
        let redacted = redact_text(text);
        *error = json!(redacted);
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

// ---------------------------------------------------------------------------
// Streaming TTS / STT WebSockets
// ---------------------------------------------------------------------------

fn decode_wav_pcm(bytes: &[u8]) -> Result<SpeakPcm, SpeakError> {
    if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(SpeakError::Internal(
            "streaming TTS requires a WAV-capable provider (non-WAV decode is unavailable)"
                .to_owned(),
        ));
    }
    let mut offset = 12usize;
    let mut format: Option<(u16, u16, u32, u16)> = None;
    let mut data: Option<&[u8]> = None;
    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]) as usize;
        let start = offset + 8;
        let Some(end) = start.checked_add(size) else {
            break;
        };
        if end > bytes.len() {
            break;
        }
        if id == b"fmt " && size >= 16 {
            let audio_format = u16::from_le_bytes([bytes[start], bytes[start + 1]]);
            let channels = u16::from_le_bytes([bytes[start + 2], bytes[start + 3]]);
            let sample_rate = u32::from_le_bytes([
                bytes[start + 4],
                bytes[start + 5],
                bytes[start + 6],
                bytes[start + 7],
            ]);
            let bits = u16::from_le_bytes([bytes[start + 14], bytes[start + 15]]);
            format = Some((audio_format, channels, sample_rate, bits));
        } else if id == b"data" {
            data = Some(&bytes[start..end]);
        }
        offset = end + (size & 1);
    }
    let Some((audio_format, channels, sample_rate, bits)) = format else {
        return Err(SpeakError::Internal(
            "WAV audio has no fmt chunk".to_owned(),
        ));
    };
    if audio_format != 1 || bits != 16 || channels != 1 || sample_rate == 0 {
        return Err(SpeakError::Internal(
            "streaming TTS requires 16-bit mono PCM WAV audio".to_owned(),
        ));
    }
    let Some(data) = data else {
        return Err(SpeakError::Internal(
            "WAV audio has no data chunk".to_owned(),
        ));
    };
    let even = data.len() - (data.len() % 2);
    Ok(SpeakPcm {
        bytes: data[..even].to_vec(),
        sample_rate,
        channels,
    })
}

async fn synthesize_sentence_sync(
    profile: &Path,
    text: &str,
    decoder: &dyn SpeakAudioDecoder,
) -> Result<SpeakPcm, SpeakError> {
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
    if !metadata.file_type().is_file() || metadata.len() > MAX_SPEAK_PCM_BYTES as u64 {
        return Err(SpeakError::Internal("Audio file missing".to_owned()));
    }
    let bytes = std::fs::read(file_path)
        .map_err(|error| SpeakError::Internal(format!("Could not read audio: {error}")));
    let _ = std::fs::remove_file(file_path);
    decoder.decode(&bytes?).await.map_err(SpeakError::Internal)
}

fn strip_markdown_for_speak(text: &str) -> String {
    hermes_tools::speech_text::strip_markdown_for_tts(text)
}

fn split_speak_pieces(text: &str, cap: usize) -> Vec<String> {
    let cap = if cap == 0 {
        MAX_SPEAK_SYNTHESIS_CHARS
    } else {
        cap
    };
    let mut pieces = Vec::new();
    let mut current = String::new();
    for word in text.split_whitespace() {
        let word_chars = word.chars().count();
        if word_chars > cap {
            if !current.is_empty() {
                pieces.push(std::mem::take(&mut current));
            }
            let chars: Vec<char> = word.chars().collect();
            for slice in chars.chunks(cap) {
                pieces.push(slice.iter().collect());
            }
            continue;
        }
        let candidate = current.chars().count() + usize::from(!current.is_empty()) + word_chars;
        if !current.is_empty() && candidate > cap {
            pieces.push(std::mem::take(&mut current));
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(word);
    }
    if !current.is_empty() {
        pieces.push(current);
    }
    pieces
}

enum SpeakInput {
    Delta(String),
    Done,
}

enum SpeakStreamEvent {
    Pcm(SpeakPcm),
    Failed,
    Done,
}

async fn synthesize_speak_pieces(
    runtime: &Arc<dyn AudioRuntime>,
    root: &Path,
    sentence: &str,
    event_tx: &mpsc::Sender<SpeakStreamEvent>,
) -> bool {
    let cleaned = strip_markdown_for_speak(sentence);
    if cleaned.is_empty() {
        return true;
    }
    for piece in split_speak_pieces(&cleaned, MAX_SPEAK_SYNTHESIS_CHARS) {
        match runtime.synthesize_sentence(root, &piece).await {
            Ok(pcm) if !pcm.bytes.is_empty() => {
                if event_tx.send(SpeakStreamEvent::Pcm(pcm)).await.is_err() {
                    return false;
                }
            }
            Ok(_) => {}
            Err(_) => {
                let _ = event_tx.send(SpeakStreamEvent::Failed).await;
                return false;
            }
        }
    }
    true
}

async fn serve_speak_stream(
    socket: WebSocket,
    runtime: Arc<dyn AudioRuntime>,
    root: std::path::PathBuf,
    cancel: tokio_util::sync::CancellationToken,
) {
    let (mut sink, mut incoming) = socket.split();
    let (text_tx, mut text_rx) = mpsc::channel::<SpeakInput>(64);
    let (event_tx, mut event_rx) = mpsc::channel::<SpeakStreamEvent>(32);
    let stopped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let worker_stopped = Arc::clone(&stopped);
    let worker_runtime = Arc::clone(&runtime);
    let worker_root = root.clone();
    let min_len = hermes_tools::media::media_config(&root)
        .tts
        .streaming
        .min_len;
    let worker = tokio::spawn(async move {
        let mut chunker = hermes_tools::speech_tts_streaming::SentenceChunker::new(min_len);
        let mut idle_polls = 0usize;
        let mut idle = tokio::time::interval_at(
            tokio::time::Instant::now() + std::time::Duration::from_millis(500),
            std::time::Duration::from_millis(500),
        );
        idle.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                input = text_rx.recv() => {
                    let Some(input) = input else { return; };
                    if worker_stopped.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    idle_polls = 0;
                    match input {
                        SpeakInput::Delta(delta) => {
                            let mut sentences = chunker.feed(&delta);
                            if chunker.buf.chars().count() > MAX_SPEAK_BUFFER_CHARS {
                                sentences.extend(chunker.flush());
                            }
                            for sentence in sentences {
                                if !synthesize_speak_pieces(
                                    &worker_runtime,
                                    &worker_root,
                                    &sentence,
                                    &event_tx,
                                )
                                .await
                                {
                                    return;
                                }
                            }
                        }
                        SpeakInput::Done => {
                            for sentence in chunker.flush() {
                                if !synthesize_speak_pieces(
                                    &worker_runtime,
                                    &worker_root,
                                    &sentence,
                                    &event_tx,
                                )
                                .await
                                {
                                    return;
                                }
                            }
                            if event_tx.send(SpeakStreamEvent::Done).await.is_err() {
                                return;
                            }
                            return;
                        }
                    }
                }
                _ = idle.tick() => {
                    if chunker.buf.trim().is_empty()
                        || hermes_tools::speech_text::has_open_think_tag(&chunker.buf)
                    {
                        continue;
                    }
                    idle_polls += 1;
                    let ends_punctuation = chunker
                        .buf
                        .trim_end()
                        .chars()
                        .last()
                        .is_some_and(|ch| matches!(ch, '.' | '!' | '?' | '…' | ':'));
                    if ends_punctuation || idle_polls >= 4 {
                        idle_polls = 0;
                        for sentence in chunker.flush() {
                            if !synthesize_speak_pieces(
                                &worker_runtime,
                                &worker_root,
                                &sentence,
                                &event_tx,
                            )
                            .await
                            {
                                return;
                            }
                        }
                    }
                }
            }
        }
    });
    let mut start_sent = false;
    let mut produced_audio = false;
    let mut synthesis_failed = false;
    let mut stopped_by_client = false;
    let mut text_done = false;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ws::send_close(&mut sink, 4401, "Signed out").await;
                stopped_by_client = true;
                break;
            }
            event = event_rx.recv() => {
                match event {
                    Some(SpeakStreamEvent::Pcm(pcm)) => {
                        produced_audio = true;
                        if !start_sent {
                            start_sent = true;
                            let start = json!({
                                "type": "start",
                                "sample_rate": pcm.sample_rate,
                                "channels": pcm.channels,
                            });
                            if sink
                                .send(Message::Text(start.to_string().into()))
                                .await
                                .is_err()
                            {
                                stopped_by_client = true;
                                break;
                            }
                        }
                        let mut failed = false;
                        for chunk in pcm.bytes.chunks(MAX_SPEAK_PCM_CHUNK_BYTES) {
                            if sink
                                .send(Message::Binary(chunk.to_vec().into()))
                                .await
                                .is_err()
                            {
                                failed = true;
                                break;
                            }
                        }
                        if failed {
                            stopped_by_client = true;
                            break;
                        }
                    }
                    Some(SpeakStreamEvent::Failed) => {
                        synthesis_failed = true;
                    }
                    Some(SpeakStreamEvent::Done) | None => break,
                }
            }
            message = incoming.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if text.as_str().len() > MAX_SPEAK_STREAM_TEXT_BYTES {
                            ws::send_close(&mut sink, 1009, "Message too big").await;
                            stopped_by_client = true;
                            break;
                        }
                        let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else {
                            stopped_by_client = true;
                            break;
                        };
                        if let Some(delta) = frame
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                            && !text_done
                            && text_tx
                                .send(SpeakInput::Delta(delta.to_owned()))
                                .await
                                .is_err()
                        {
                            stopped_by_client = true;
                            break;
                        }
                        if frame.get("stop").and_then(Value::as_bool) == Some(true) {
                            stopped_by_client = true;
                            break;
                        }
                        if frame.get("done").and_then(Value::as_bool) == Some(true) && !text_done {
                            text_done = true;
                            if text_tx.send(SpeakInput::Done).await.is_err() {
                                stopped_by_client = true;
                                break;
                            }
                        }
                    }
                    Some(Ok(Message::Binary(_)))
                    | Some(Ok(Message::Close(_)))
                    | Some(Err(_))
                    | None => {
                        stopped_by_client = true;
                        break;
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                }
            }
        }
    }
    stopped.store(true, std::sync::atomic::Ordering::Relaxed);
    drop(text_tx);
    worker.abort();
    if !stopped_by_client {
        if synthesis_failed && !produced_audio {
            let _ = sink
                .send(Message::Text(
                    json!({"type": "fallback"}).to_string().into(),
                ))
                .await;
        } else {
            if !start_sent {
                let start = json!({
                    "type": "start",
                    "sample_rate": DEFAULT_SPEAK_SAMPLE_RATE,
                    "channels": 1,
                });
                let _ = sink.send(Message::Text(start.to_string().into())).await;
            }
            let _ = sink
                .send(Message::Text(json!({"type": "end"}).to_string().into()))
                .await;
        }
    }
    let _ = sink.close().await;
}

/// `WEBSOCKET /api/audio/speak-stream`: incremental text -> raw int16 mono PCM.
pub(super) async fn speak_stream_ws(
    State(state): State<GatewayState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let auth = match ws::ws_authenticate(&state, &headers, &query, "speak-stream", false) {
        Ok(auth) => auth,
        Err(reason) => return ws::reject_auth(reason),
    };
    if !ws::websocket_origin_allowed(&headers) {
        return json_error(StatusCode::FORBIDDEN, "Origin mismatch");
    }
    let profile = match ws::ws_profile_scope(&state, &query, true) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let Ok(permit) = state.dashboard.ws_slots.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many open dashboard WebSocket connections",
        );
    };
    let (guard, cancel) = ws::register_connection(&state, &auth.principal);
    let runtime = audio_runtime(&state);
    audit::log(
        &state.profile_root,
        "audio_stream_open",
        &[
            ("socket", json!("speak-stream")),
            ("provider", json!(auth.principal.provider)),
            ("user_id", json!(auth.principal.identity.user_id)),
            ("profile", json!(profile.name)),
        ],
    );
    let root = profile.root;
    let upgrade = ws::with_selected_protocol(upgrade, &auth);
    upgrade
        .max_message_size(MAX_AUDIO_STREAM_FRAME_BYTES)
        .max_frame_size(MAX_AUDIO_STREAM_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _guard = guard;
            serve_speak_stream(socket, runtime, root, cancel).await;
        })
}

async fn serve_transcribe_stream(
    socket: WebSocket,
    runtime: Arc<dyn AudioRuntime>,
    root: std::path::PathBuf,
    cancel: tokio_util::sync::CancellationToken,
) {
    let (mut sink, mut incoming) = socket.split();
    let (partial_tx, mut partial_rx) = mpsc::channel::<String>(64);
    let opened = runtime.open_transcribe_stream(&root, partial_tx).await;
    let Some(mut session) = opened.ok().flatten() else {
        let _ = sink
            .send(Message::Text(
                json!({"type": "error", "message": "no live STT for the configured provider"})
                    .to_string()
                    .into(),
            ))
            .await;
        let _ = sink.close().await;
        return;
    };
    let rate = loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ws::send_close(&mut sink, 4401, "Signed out").await;
                session.cancel();
                return;
            }
            message = incoming.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if text.as_str().len() > MAX_AUDIO_STREAM_FRAME_BYTES {
                            ws::send_close(&mut sink, 1009, "Message too big").await;
                            session.cancel();
                            return;
                        }
                        let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else {
                            session.cancel();
                            let _ = sink.close().await;
                            return;
                        };
                        let parsed_rate = frame
                            .get("sample_rate")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        if !(8000..=48000).contains(&parsed_rate) {
                            session.cancel();
                            let _ = sink.close().await;
                            return;
                        }
                        break parsed_rate as u32;
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                    Some(Ok(Message::Binary(_)))
                    | Some(Ok(Message::Close(_)))
                    | Some(Err(_))
                    | None => {
                        session.cancel();
                        return;
                    }
                }
            }
        }
    };
    if session.set_input_rate(rate).is_err() {
        session.cancel();
        let _ = sink.close().await;
        return;
    }
    let mut ended = false;
    let mut partials_open = true;
    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                ws::send_close(&mut sink, 4401, "Signed out").await;
                session.cancel();
                return;
            }
            partial = partial_rx.recv(), if partials_open => {
                match partial {
                    Some(text) => {
                        let payload = json!({"type": "partial", "text": text});
                        if sink
                            .send(Message::Text(payload.to_string().into()))
                            .await
                            .is_err()
                        {
                            session.cancel();
                            return;
                        }
                    }
                    None => partials_open = false,
                }
            }
            message = incoming.next() => {
                match message {
                    Some(Ok(Message::Text(text))) => {
                        if text.as_str().len() > MAX_AUDIO_STREAM_FRAME_BYTES {
                            ws::send_close(&mut sink, 1009, "Message too big").await;
                            break;
                        }
                        let Ok(frame) = serde_json::from_str::<Value>(text.as_str()) else {
                            break;
                        };
                        if frame.get("eos").and_then(Value::as_bool) == Some(true) {
                            ended = true;
                            break;
                        }
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        if bytes.len() > MAX_AUDIO_STREAM_FRAME_BYTES {
                            ws::send_close(&mut sink, 1009, "Message too big").await;
                            break;
                        }
                        if session.push_audio(bytes.to_vec()).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                }
            }
        }
    }
    if !ended {
        session.cancel();
        let _ = sink.close().await;
        return;
    }
    let result = session.finalize().await;
    while let Ok(text) = partial_rx.try_recv() {
        let payload = json!({"type": "partial", "text": text});
        if sink
            .send(Message::Text(payload.to_string().into()))
            .await
            .is_err()
        {
            break;
        }
    }
    let payload = match result {
        Ok(output) => json!({
            "type": "final",
            "transcript": output.transcript,
            "provider": output.provider.unwrap_or_default(),
        }),
        Err(error) => json!({"type": "error", "message": redact_text(&error)}),
    };
    let _ = sink.send(Message::Text(payload.to_string().into())).await;
    let _ = sink.close().await;
}

/// `WEBSOCKET /api/audio/transcribe-stream`: PCM frames -> partial/final transcription text.
pub(super) async fn transcribe_stream_ws(
    State(state): State<GatewayState>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let auth = match ws::ws_authenticate(&state, &headers, &query, "transcribe-stream", false) {
        Ok(auth) => auth,
        Err(reason) => return ws::reject_auth(reason),
    };
    if !ws::websocket_origin_allowed(&headers) {
        return json_error(StatusCode::FORBIDDEN, "Origin mismatch");
    }
    let profile = match ws::ws_profile_scope(&state, &query, true) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let Ok(permit) = state.dashboard.ws_slots.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many open dashboard WebSocket connections",
        );
    };
    let (guard, cancel) = ws::register_connection(&state, &auth.principal);
    let runtime = audio_runtime(&state);
    audit::log(
        &state.profile_root,
        "audio_stream_open",
        &[
            ("socket", json!("transcribe-stream")),
            ("provider", json!(auth.principal.provider)),
            ("user_id", json!(auth.principal.identity.user_id)),
            ("profile", json!(profile.name)),
        ],
    );
    let root = profile.root;
    let upgrade = ws::with_selected_protocol(upgrade, &auth);
    upgrade
        .max_message_size(MAX_AUDIO_STREAM_FRAME_BYTES)
        .max_frame_size(MAX_AUDIO_STREAM_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _guard = guard;
            serve_transcribe_stream(socket, runtime, root, cancel).await;
        })
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/audio/transcribe", post(transcribe_audio_upload))
        .route("/api/audio/transcribe-stream", get(transcribe_stream_ws))
        .route("/api/audio/voice-config", get(get_voice_config))
        .route("/api/audio/voice-live/status", get(get_voice_live_status))
        .route(
            "/api/audio/voice-live/session",
            post(create_voice_live_session),
        )
        .route("/api/audio/elevenlabs/voices", get(get_elevenlabs_voices))
        .route("/api/audio/speak", post(speak_text))
        .route("/api/audio/speak-stream", get(speak_stream_ws))
        .route("/api/audio/tts-lease", post(tts_lease))
        .route("/api/audio/stt-lease", post(stt_lease))
}

#[cfg(test)]
#[path = "audio_runtime_tests.rs"]
mod audio_runtime_tests;
