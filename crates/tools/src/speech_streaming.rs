//! Live streaming speech-to-text seam: pure PCM resampling, provider wire state machines
//! (OpenAI Realtime transcription, xAI live STT, ElevenLabs realtime) and an injectable
//! connection/connector seam with a bundled `tokio-tungstenite` connector.
//!
//! Mirrors `speech/transcription/streaming.py` at the pinned upstream commit: hosts (or
//! deterministic tests) can supply a [`StreamingConnector`] that opens a [`StreamingConnection`]
//! for the resolved URL/headers/model spec, or use [`TungsteniteStreamingConnector`] for the
//! bundled WebSocket transport; this module owns the provider event protocol, partial transcript
//! updates, backlog flushing and final transcription envelopes.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_config::media::SttConfig;
use serde_json::{Map, Value, json};

use crate::media;
use crate::media_providers;
use crate::speech::resolve_stt_provider;
use crate::streaming_ws::{
    BlockingWebSocket, BlockingWebSocketConfig, WebSocketFrame, WebSocketRecv,
};

pub const INPUT_RATE: u32 = 16_000;
pub const OPENAI_REALTIME_RATE: u32 = 24_000;
pub const DEFAULT_OPENAI_STREAMING_MODEL: &str = "gpt-live-transcribe";
pub const ELEVENLABS_REALTIME_MODEL: &str = "scribe_v2_realtime";
pub const STREAMING_PROVIDERS: [&str; 3] = ["openai", "xai", "elevenlabs"];

/// Partial-transcript callback invoked with each newly recognized non-empty partial.
pub type PartialCallback = Box<dyn Fn(&str) + Send + Sync>;
const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_XAI_STT_BASE_URL: &str = "https://api.x.ai/v1";
const DEFAULT_ELEVENLABS_STT_BASE_URL: &str = "https://api.elevenlabs.io/v1";
const MAX_DRAIN_ITERATIONS: usize = 4096;
const FINALIZE_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// Upstream `_FINALIZE_TIMEOUT_S`: how long `finalize` waits for a terminal provider event.
pub const FINALIZE_TIMEOUT: Duration = Duration::from_secs(20);

/// Stateful s16le mono PCM rate converter (linear interpolation; box-average for integer
/// downsampling), matching upstream `Resampler`.
#[derive(Clone, Debug)]
pub struct Resampler {
    src: u32,
    dst: u32,
    pos: f64,
    carry: Vec<i16>,
}

impl Resampler {
    pub fn new(src: u32, dst: u32) -> Self {
        Self {
            src: src.max(1),
            dst: dst.max(1),
            pos: 0.0,
            carry: Vec::new(),
        }
    }

    fn samples_from(pcm: &[u8]) -> Vec<i16> {
        pcm.as_chunks::<2>()
            .0
            .iter()
            .map(|pair| i16::from_le_bytes(*pair))
            .collect()
    }

    fn bytes_from(samples: &[i16]) -> Vec<u8> {
        let mut out = Vec::with_capacity(samples.len() * 2);
        for sample in samples {
            out.extend_from_slice(&sample.to_le_bytes());
        }
        out
    }

    pub fn process(&mut self, pcm: &[u8]) -> Vec<u8> {
        if self.src == self.dst || pcm.is_empty() {
            return pcm.to_vec();
        }
        let samples = Self::samples_from(pcm);
        if samples.is_empty() {
            return Vec::new();
        }
        if self.src.is_multiple_of(self.dst) {
            let mut data = std::mem::take(&mut self.carry);
            data.extend(samples);
            let step = (self.src / self.dst) as usize;
            let usable = data.len() - data.len() % step;
            let mut out = Vec::with_capacity(usable / step);
            for chunk in data[..usable].chunks_exact(step) {
                let sum: i32 = chunk.iter().map(|sample| i32::from(*sample)).sum();
                let average = sum.div_euclid(step as i32);
                out.push(average.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16);
            }
            self.carry = data[usable..].to_vec();
            return Self::bytes_from(&out);
        }
        let mut data = std::mem::take(&mut self.carry);
        data.extend(samples);
        let ratio = f64::from(self.src) / f64::from(self.dst);
        let last = data.len().saturating_sub(1);
        let mut out = Vec::new();
        let mut pos = self.pos;
        while pos < last as f64 {
            let index = pos as usize;
            let frac = pos - index as f64;
            let left = f64::from(data[index]);
            let right = f64::from(data[index + 1]);
            let sample = (left + (right - left) * frac) as i32;
            out.push(sample.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16);
            pos += ratio;
        }
        let keep = pos as usize;
        self.carry = data[keep.min(data.len())..].to_vec();
        self.pos = pos - keep as f64;
        Self::bytes_from(&out)
    }
}

/// Resolved connection parameters for one live STT session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamingConnectionSpec {
    pub provider: String,
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub model: String,
    pub language: Option<String>,
    pub prompt: Option<String>,
}

/// One websocket-like frame received from a live STT connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamingFrame {
    Text(String),
    Binary(Vec<u8>),
}

/// Non-blocking receive outcome for a streaming connection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamingRecv {
    Frame(StreamingFrame),
    Empty,
    Closed,
    Error(String),
}

/// Injectable send/receive seam for one live transcription connection.
pub trait StreamingConnection: Send {
    fn send_text(&mut self, message: &str) -> Result<(), String>;
    fn send_binary(&mut self, bytes: &[u8]) -> Result<(), String>;
    fn recv(&mut self) -> StreamingRecv;
}

/// Injectable connector seam that opens a [`StreamingConnection`] for a resolved spec.
pub trait StreamingConnector: Send + Sync {
    fn connect(
        &self,
        spec: &StreamingConnectionSpec,
    ) -> Result<Box<dyn StreamingConnection>, String>;
}

/// Bundled `tokio-tungstenite` connector for live streaming transcription.
#[derive(Clone, Copy, Debug, Default)]
pub struct TungsteniteStreamingConnector {
    config: BlockingWebSocketConfig,
}

impl TungsteniteStreamingConnector {
    pub fn new(config: BlockingWebSocketConfig) -> Self {
        Self { config }
    }
}

struct TungsteniteStreamingConnection {
    socket: BlockingWebSocket,
}

impl StreamingConnection for TungsteniteStreamingConnection {
    fn send_text(&mut self, message: &str) -> Result<(), String> {
        self.socket.send_text(message)
    }

    fn send_binary(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.socket.send_binary(bytes)
    }

    fn recv(&mut self) -> StreamingRecv {
        match self.socket.poll() {
            WebSocketRecv::Frame(WebSocketFrame::Text(text)) => {
                StreamingRecv::Frame(StreamingFrame::Text(text))
            }
            WebSocketRecv::Frame(WebSocketFrame::Binary(bytes)) => {
                StreamingRecv::Frame(StreamingFrame::Binary(bytes))
            }
            WebSocketRecv::Empty => StreamingRecv::Empty,
            WebSocketRecv::Closed => StreamingRecv::Closed,
            WebSocketRecv::Error(error) => StreamingRecv::Error(error),
        }
    }
}

impl StreamingConnector for TungsteniteStreamingConnector {
    fn connect(
        &self,
        spec: &StreamingConnectionSpec,
    ) -> Result<Box<dyn StreamingConnection>, String> {
        let socket = BlockingWebSocket::connect(&spec.url, &spec.headers, self.config)?;
        Ok(Box::new(TungsteniteStreamingConnection { socket }))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum StreamingOutbound {
    Text(String),
    Binary(Vec<u8>),
}

fn success_envelope(provider: &str, transcript: impl Into<String>) -> Value {
    json!({
        "success": true,
        "transcript": transcript.into().trim().to_owned(),
        "provider": provider,
    })
}

fn error_envelope(provider: &str, error: impl Into<String>) -> Value {
    json!({
        "success": false,
        "transcript": "",
        "provider": provider,
        "error": error.into(),
    })
}

fn ws_url(base: &str, path_suffix: &str, query: &[(&str, String)]) -> Option<String> {
    let mut url = reqwest::Url::parse(base.trim()).ok()?;
    let current = url.scheme().to_owned();
    let scheme = match current.as_str() {
        "https" => "wss",
        "http" => "ws",
        "ws" => "ws",
        "wss" => "wss",
        _ => return None,
    };
    url.set_scheme(scheme).ok()?;
    let base_path = url.path().trim_end_matches('/').to_owned();
    url.set_path(&format!("{base_path}{path_suffix}"));
    if query.is_empty() {
        url.set_query(None);
    } else {
        let mut pairs = url.query_pairs_mut();
        for (name, value) in query {
            pairs.append_pair(name, value);
        }
    }
    Some(url.to_string())
}

pub fn openai_streaming_url(base_url: &str) -> Option<String> {
    ws_url(
        base_url,
        "/realtime",
        &[("intent", "transcription".to_owned())],
    )
}

pub fn xai_streaming_url(base_url: &str, model: &str, language: Option<&str>) -> Option<String> {
    let mut query = vec![
        ("sample_rate", INPUT_RATE.to_string()),
        ("encoding", "pcm".to_owned()),
        ("interim_results", "true".to_owned()),
        ("model", model.to_owned()),
    ];
    if let Some(language) = language.map(str::trim).filter(|value| !value.is_empty()) {
        query.push(("language", language.to_owned()));
    }
    ws_url(base_url, "/stt", &query)
}

pub fn elevenlabs_streaming_url(base_url: &str, language: Option<&str>) -> Option<String> {
    let mut query = vec![
        ("model_id", ELEVENLABS_REALTIME_MODEL.to_owned()),
        ("audio_format", format!("pcm_{INPUT_RATE}")),
        ("commit_strategy", "vad".to_owned()),
    ];
    if let Some(language) = language.map(str::trim).filter(|value| !value.is_empty()) {
        query.push(("language_code", language.to_owned()));
    }
    ws_url(base_url, "/speech-to-text/realtime", &query)
}

fn is_loopback(url: &str) -> bool {
    reqwest::Url::parse(url).ok().is_some_and(|parsed| {
        parsed.host_str().is_some_and(|host| {
            matches!(host, "localhost" | "127.0.0.1" | "::1" | "[::1]") || host.starts_with("127.")
        })
    })
}

fn resolved_language(config: &SttConfig, provider: &str, profile: &Path) -> Option<String> {
    let env = if provider == "xai" {
        media::profile_env(profile, "HERMES_LOCAL_STT_LANGUAGE")
    } else {
        None
    };
    config
        .language(provider, env.as_deref())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn resolved_prompt(config: &SttConfig) -> Option<String> {
    let prompt = config.prompt.trim();
    (!prompt.is_empty()).then(|| prompt.to_owned())
}

/// Resolve provider credentials + endpoint + model into a connection spec, or `None` when
/// streaming is unavailable for the active provider/credentials. The managed Nous gateway
/// proxies REST audio only, so an explicit `nous` selection has no Realtime socket.
pub fn streaming_spec(profile: &Path, config: &SttConfig) -> Option<StreamingConnectionSpec> {
    if !config.streaming || !config.enabled {
        return None;
    }
    let provider = resolve_stt_provider(config, profile);
    if !STREAMING_PROVIDERS.contains(&provider.as_str()) {
        return None;
    }
    let selection = media_providers::selection_name(&config.provider, config.use_gateway);
    let managed = selection.as_deref() == Some(media_providers::NOUS_MANAGED_PROVIDER);
    let language = resolved_language(config, &provider, profile);
    let mut headers = BTreeMap::new();
    match provider.as_str() {
        "openai" => {
            if managed {
                return None;
            }
            let base_url = media::endpoint_override(
                profile,
                &config.openai.base_url,
                &["STT_OPENAI_BASE_URL", "OPENAI_BASE_URL"],
                DEFAULT_OPENAI_BASE_URL,
            );
            let api_key = media::resolve_secret(
                profile,
                &config.openai.api_key,
                &config.openai.key_env,
                &["VOICE_TOOLS_OPENAI_KEY", "OPENAI_API_KEY"],
            )
            .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))?;
            let model = {
                let configured = config.openai.streaming_model.trim();
                if configured.is_empty() {
                    DEFAULT_OPENAI_STREAMING_MODEL.to_owned()
                } else {
                    configured.to_owned()
                }
            };
            headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
            Some(StreamingConnectionSpec {
                provider,
                url: openai_streaming_url(&base_url)?,
                headers,
                model,
                language,
                prompt: resolved_prompt(config),
            })
        }
        "xai" => {
            let base_url = media::endpoint_override(
                profile,
                &config.xai.base_url,
                &["XAI_STT_BASE_URL", "XAI_BASE_URL"],
                DEFAULT_XAI_STT_BASE_URL,
            );
            let api_key = media::profile_env(profile, "XAI_API_KEY")
                .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))?;
            let raw_model = config.xai.model.trim();
            let model = if raw_model.is_empty() || raw_model == "grok-stt" {
                media::profile_env(profile, "STT_XAI_MODEL")
                    .unwrap_or_else(|| "grok-voice-transcribe-2.0".to_owned())
            } else {
                raw_model.to_owned()
            };
            headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
            Some(StreamingConnectionSpec {
                provider,
                url: xai_streaming_url(&base_url, &model, language.as_deref())?,
                headers,
                model,
                language,
                prompt: None,
            })
        }
        "elevenlabs" => {
            let base_url = media::endpoint_override(
                profile,
                &config.elevenlabs.base_url,
                &["ELEVENLABS_STT_BASE_URL", "ELEVENLABS_BASE_URL"],
                DEFAULT_ELEVENLABS_STT_BASE_URL,
            );
            let api_key = media::resolve_secret(profile, "", "", &["ELEVENLABS_API_KEY"])
                .or_else(|| is_loopback(&base_url).then(|| "not-needed".to_owned()))?;
            headers.insert("xi-api-key".to_owned(), api_key);
            Some(StreamingConnectionSpec {
                provider,
                url: elevenlabs_streaming_url(&base_url, language.as_deref())?,
                headers,
                model: ELEVENLABS_REALTIME_MODEL.to_owned(),
                language,
                prompt: None,
            })
        }
        _ => None,
    }
}

/// Cheap capability probe (no connection): would `open_streaming_session` try a wire?
pub fn streaming_available(profile: &Path) -> bool {
    let config = media::media_config(profile).stt;
    streaming_spec(profile, &config).is_some()
}

#[derive(Default)]
struct WireEvent {
    outbound: Vec<StreamingOutbound>,
    partial: Option<String>,
    result: Option<Value>,
}

struct OpenAiState {
    model: String,
    language: Option<String>,
    prompt: Option<String>,
    resample: Resampler,
    text: String,
    sent_audio: bool,
}

impl OpenAiState {
    fn open_message(&self) -> String {
        let mut transcription = Map::new();
        transcription.insert("model".to_owned(), json!(self.model));
        if let Some(language) = &self.language {
            if self.model == DEFAULT_OPENAI_STREAMING_MODEL {
                transcription.insert("languages".to_owned(), json!([language]));
            } else {
                transcription.insert("language".to_owned(), json!(language));
            }
        }
        if let Some(prompt) = &self.prompt {
            transcription.insert("prompt".to_owned(), json!(prompt));
        }
        json!({
            "type": "session.update",
            "session": {
                "type": "transcription",
                "audio": {
                    "input": {
                        "format": {"type": "audio/pcm", "rate": OPENAI_REALTIME_RATE},
                        "transcription": Value::Object(transcription),
                        "turn_detection": null
                    }
                }
            }
        })
        .to_string()
    }

    fn audio_message(&mut self, pcm: &[u8]) -> Option<String> {
        let resampled = self.resample.process(pcm);
        if resampled.is_empty() {
            return None;
        }
        self.sent_audio = true;
        Some(
            json!({
                "type": "input_audio_buffer.append",
                "audio": BASE64.encode(resampled),
            })
            .to_string(),
        )
    }

    fn end(&mut self) -> (Vec<StreamingOutbound>, Option<Value>) {
        if !self.sent_audio {
            return (Vec::new(), Some(success_envelope("openai", "")));
        }
        (
            vec![StreamingOutbound::Text(
                json!({"type": "input_audio_buffer.commit"}).to_string(),
            )],
            None,
        )
    }

    fn event(&mut self, event: &Value) -> WireEvent {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if kind.ends_with("input_audio_transcription.delta") {
            self.text
                .push_str(event.get("delta").and_then(Value::as_str).unwrap_or(""));
            return WireEvent {
                partial: Some(self.text.trim().to_owned()),
                ..WireEvent::default()
            };
        }
        if kind.ends_with("input_audio_transcription.completed") {
            let transcript = event
                .get("transcript")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| self.text.clone());
            return WireEvent {
                result: Some(success_envelope("openai", transcript)),
                ..WireEvent::default()
            };
        }
        if kind == "error" {
            let message = event
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or("provider error");
            let result = if message.to_ascii_lowercase().contains("buffer too small") {
                success_envelope("openai", "")
            } else {
                error_envelope("openai", message)
            };
            return WireEvent {
                result: Some(result),
                ..WireEvent::default()
            };
        }
        WireEvent::default()
    }
}

struct XaiState {
    created: bool,
    utterances: Vec<String>,
    chunks: Vec<String>,
    interim: String,
    backlog: Vec<Vec<u8>>,
}

impl XaiState {
    fn text(&self) -> String {
        self.utterances
            .iter()
            .chain(self.chunks.iter())
            .chain(std::iter::once(&self.interim))
            .map(|part| part.trim())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn audio_message(&mut self, pcm: &[u8]) -> Vec<StreamingOutbound> {
        if pcm.is_empty() {
            return Vec::new();
        }
        if self.created {
            vec![StreamingOutbound::Binary(pcm.to_vec())]
        } else {
            self.backlog.push(pcm.to_vec());
            Vec::new()
        }
    }

    fn end_messages(&mut self) -> Vec<StreamingOutbound> {
        if !self.created {
            self.backlog.clear();
        }
        vec![StreamingOutbound::Text(
            json!({"type": "audio.done"}).to_string(),
        )]
    }

    fn event(&mut self, event: &Value) -> WireEvent {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        match kind {
            "transcript.created" => {
                self.created = true;
                let outbound = std::mem::take(&mut self.backlog)
                    .into_iter()
                    .map(StreamingOutbound::Binary)
                    .collect();
                WireEvent {
                    outbound,
                    ..WireEvent::default()
                }
            }
            "transcript.partial" => {
                let text = event
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if event.get("speech_final").and_then(Value::as_bool) == Some(true) {
                    self.utterances.push(text);
                    self.chunks.clear();
                    self.interim.clear();
                } else if event.get("is_final").and_then(Value::as_bool) == Some(true) {
                    self.chunks.push(text);
                    self.interim.clear();
                } else {
                    self.interim = text;
                }
                WireEvent {
                    partial: Some(self.text()),
                    ..WireEvent::default()
                }
            }
            "transcript.done" => WireEvent {
                result: Some(success_envelope("xai", self.text())),
                ..WireEvent::default()
            },
            "error" => {
                let message = event
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("provider error");
                WireEvent {
                    result: Some(error_envelope("xai", message)),
                    ..WireEvent::default()
                }
            }
            _ => WireEvent::default(),
        }
    }
}

struct ElevenLabsState {
    committed: Vec<String>,
    interim: String,
    ending: bool,
}

impl ElevenLabsState {
    fn text(&self) -> String {
        self.committed
            .iter()
            .chain(std::iter::once(&self.interim))
            .map(|part| part.trim())
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn chunk_message(pcm: &[u8], commit: bool) -> String {
        json!({
            "message_type": "input_audio_chunk",
            "audio_base_64": BASE64.encode(pcm),
            "commit": commit,
            "sample_rate": INPUT_RATE,
        })
        .to_string()
    }

    fn audio_message(&mut self, pcm: &[u8]) -> Vec<StreamingOutbound> {
        if pcm.is_empty() {
            return Vec::new();
        }
        vec![StreamingOutbound::Text(Self::chunk_message(pcm, false))]
    }

    fn end_messages(&mut self) -> Vec<StreamingOutbound> {
        self.ending = true;
        vec![StreamingOutbound::Text(Self::chunk_message(&[], true))]
    }

    fn event(&mut self, event: &Value) -> WireEvent {
        let kind = event
            .get("message_type")
            .and_then(Value::as_str)
            .unwrap_or("");
        match kind {
            "partial_transcript" => {
                self.interim = event
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                WireEvent {
                    partial: Some(self.text()),
                    ..WireEvent::default()
                }
            }
            "committed_transcript" => {
                let text = event
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if !text.is_empty() {
                    self.committed.push(text);
                }
                self.interim.clear();
                let partial = self.text();
                let result = if self.ending {
                    Some(success_envelope("elevenlabs", partial.clone()))
                } else {
                    None
                };
                WireEvent {
                    partial: Some(partial),
                    result,
                    ..WireEvent::default()
                }
            }
            "insufficient_audio_activity" | "commit_throttled" if self.ending => WireEvent {
                result: Some(success_envelope("elevenlabs", self.text())),
                ..WireEvent::default()
            },
            _ if matches!(
                kind,
                "session_started" | "committed_transcript_with_timestamps" | "warning" | ""
            ) =>
            {
                WireEvent::default()
            }
            kind => {
                if let Some(error) = event.get("error") {
                    WireEvent {
                        result: Some(error_envelope("elevenlabs", format!("{kind}: {error}"))),
                        ..WireEvent::default()
                    }
                } else {
                    WireEvent::default()
                }
            }
        }
    }
}

enum StreamingWire {
    OpenAi(OpenAiState),
    Xai(XaiState),
    ElevenLabs(ElevenLabsState),
}

impl StreamingWire {
    fn open_messages(&self) -> Vec<StreamingOutbound> {
        match self {
            Self::OpenAi(state) => {
                vec![StreamingOutbound::Text(state.open_message())]
            }
            Self::Xai(_) | Self::ElevenLabs(_) => Vec::new(),
        }
    }

    fn audio_messages(&mut self, pcm: &[u8]) -> Vec<StreamingOutbound> {
        match self {
            Self::OpenAi(state) => state
                .audio_message(pcm)
                .map(StreamingOutbound::Text)
                .into_iter()
                .collect(),
            Self::Xai(state) => state.audio_message(pcm),
            Self::ElevenLabs(state) => state.audio_message(pcm),
        }
    }

    fn end(&mut self) -> (Vec<StreamingOutbound>, Option<Value>) {
        match self {
            Self::OpenAi(state) => state.end(),
            Self::Xai(state) => (state.end_messages(), None),
            Self::ElevenLabs(state) => (state.end_messages(), None),
        }
    }

    fn event(&mut self, event: &Value) -> WireEvent {
        match self {
            Self::OpenAi(state) => state.event(event),
            Self::Xai(state) => state.event(event),
            Self::ElevenLabs(state) => state.event(event),
        }
    }
}

/// One live transcription session: caller pushes 16 kHz s16le PCM chunks, receives partial
/// transcript callbacks, and finalizes into the standard transcription envelope.
pub struct StreamingSession {
    provider: String,
    wire: StreamingWire,
    connection: Box<dyn StreamingConnection>,
    partial: String,
    result: Option<Value>,
    on_partial: Option<PartialCallback>,
}

impl StreamingSession {
    pub fn provider(&self) -> &str {
        &self.provider
    }

    pub fn partial_transcript(&self) -> &str {
        &self.partial
    }

    fn send_outbound(&mut self, outbound: Vec<StreamingOutbound>) -> Result<(), String> {
        for message in outbound {
            match message {
                StreamingOutbound::Text(text) => self.connection.send_text(&text)?,
                StreamingOutbound::Binary(bytes) => self.connection.send_binary(&bytes)?,
            }
        }
        Ok(())
    }

    fn set_partial(&mut self, partial: String) {
        let text = partial.trim().to_owned();
        if text.is_empty() || text == self.partial {
            return;
        }
        self.partial = text.clone();
        if let Some(callback) = &self.on_partial {
            callback(&text);
        }
    }

    fn process_event(&mut self, event: &Value) -> Result<(), String> {
        let update = self.wire.event(event);
        self.send_outbound(update.outbound)?;
        if let Some(partial) = update.partial {
            self.set_partial(partial);
        }
        if let Some(result) = update.result
            && self.result.is_none()
        {
            self.result = Some(result);
        }
        Ok(())
    }

    fn handle_frame(&mut self, frame: StreamingFrame) -> Result<(), String> {
        match frame {
            StreamingFrame::Binary(_) => Ok(()),
            StreamingFrame::Text(text) => {
                let event: Value = serde_json::from_str(&text).map_err(|error| {
                    format!("live transcription failed: invalid provider event: {error}")
                })?;
                self.process_event(&event)
            }
        }
    }

    /// Drain provider events. When `ending` is set, wait up to `deadline` (polling `Empty`
    /// outcomes at the upstream 20ms cadence) for a terminal result instead of timing out on the
    /// first quiet poll. Returns `true` when a terminal result was received.
    fn drain_until(&mut self, ending: bool, deadline: Option<Instant>) -> Result<bool, String> {
        for _ in 0..MAX_DRAIN_ITERATIONS {
            if self.result.is_some() {
                return Ok(true);
            }
            match self.connection.recv() {
                StreamingRecv::Frame(frame) => {
                    self.handle_frame(frame)?;
                }
                StreamingRecv::Empty => {
                    if !ending {
                        return Ok(false);
                    }
                    let Some(deadline) = deadline else {
                        self.result = Some(error_envelope(
                            &self.provider,
                            "live transcription timed out",
                        ));
                        return Ok(true);
                    };
                    let now = Instant::now();
                    if now >= deadline {
                        self.result = Some(error_envelope(
                            &self.provider,
                            "live transcription timed out",
                        ));
                        return Ok(true);
                    }
                    std::thread::sleep((deadline - now).min(FINALIZE_POLL_INTERVAL));
                }
                StreamingRecv::Closed => {
                    if self.result.is_none() {
                        self.result = Some(error_envelope(
                            &self.provider,
                            "live transcription failed: connection closed",
                        ));
                    }
                    return Ok(true);
                }
                StreamingRecv::Error(error) => {
                    self.result = Some(error_envelope(
                        &self.provider,
                        format!("live transcription failed: {error}"),
                    ));
                    return Ok(true);
                }
            }
        }
        if self.result.is_none() {
            self.result = Some(error_envelope(
                &self.provider,
                "live transcription timed out",
            ));
        }
        Ok(true)
    }

    /// Push a 16 kHz mono s16le PCM chunk and drain any provider events already available.
    pub fn push_audio(&mut self, pcm16k: &[u8]) -> Result<(), String> {
        if self.result.is_some() {
            return Ok(());
        }
        let outbound = self.wire.audio_messages(pcm16k);
        self.send_outbound(outbound)?;
        self.drain_until(false, None)?;
        Ok(())
    }

    /// Signal end of speech, flush the provider and return the final envelope.
    pub fn finalize(&mut self) -> Value {
        self.finalize_with_timeout(FINALIZE_TIMEOUT)
    }

    /// `finalize` with an injectable wait budget for deterministic timeout tests.
    pub fn finalize_with_timeout(&mut self, timeout: Duration) -> Value {
        if let Some(result) = &self.result {
            return result.clone();
        }
        let (outbound, immediate) = self.wire.end();
        if let Some(result) = immediate {
            self.result = Some(result);
            return self.result.clone().unwrap_or(Value::Null);
        }
        if let Err(error) = self.send_outbound(outbound) {
            self.result = Some(error_envelope(
                &self.provider,
                format!("live transcription failed: {error}"),
            ));
            return self.result.clone().unwrap_or(Value::Null);
        }
        match self.drain_until(true, Some(Instant::now() + timeout)) {
            Ok(_) => {}
            Err(error) => {
                self.result = Some(error_envelope(&self.provider, error));
            }
        }
        self.result
            .clone()
            .unwrap_or_else(|| error_envelope(&self.provider, "live transcription timed out"))
    }

    /// Cancel the open session and return the upstream cancelled envelope.
    pub fn cancel(&mut self) -> Value {
        if self.result.is_none() {
            self.result = Some(error_envelope(&self.provider, "cancelled"));
        }
        self.result.clone().unwrap_or(Value::Null)
    }
}

/// Open a live STT session for the active profile when `stt.streaming` is on and the resolved
/// provider has a built-in wire + credentials. Returns `None` to fall back to the file path.
pub fn open_streaming_session(
    profile: &Path,
    connector: &dyn StreamingConnector,
    on_partial: Option<PartialCallback>,
) -> Option<StreamingSession> {
    let config = media::media_config(profile).stt;
    let spec = streaming_spec(profile, &config)?;
    let connection = connector.connect(&spec).ok()?;
    let wire = match spec.provider.as_str() {
        "openai" => StreamingWire::OpenAi(OpenAiState {
            model: spec.model.clone(),
            language: spec.language.clone(),
            prompt: spec.prompt.clone(),
            resample: Resampler::new(INPUT_RATE, OPENAI_REALTIME_RATE),
            text: String::new(),
            sent_audio: false,
        }),
        "xai" => StreamingWire::Xai(XaiState {
            created: false,
            utterances: Vec::new(),
            chunks: Vec::new(),
            interim: String::new(),
            backlog: Vec::new(),
        }),
        "elevenlabs" => StreamingWire::ElevenLabs(ElevenLabsState {
            committed: Vec::new(),
            interim: String::new(),
            ending: false,
        }),
        _ => return None,
    };
    let mut session = StreamingSession {
        provider: spec.provider.clone(),
        wire,
        connection,
        partial: String::new(),
        result: None,
        on_partial,
    };
    let open = session.wire.open_messages();
    session.send_outbound(open).ok()?;
    Some(session)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    fn pcm(samples: &[i16]) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(samples.len() * 2);
        for sample in samples {
            bytes.extend_from_slice(&sample.to_le_bytes());
        }
        bytes
    }

    fn samples(bytes: &[u8]) -> Vec<i16> {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| i16::from_le_bytes(*pair))
            .collect()
    }

    #[test]
    fn resampler_matches_integer_box_average_and_linear_interpolation() {
        // 48k -> 16k: each output is the floor average of three input samples, with carry.
        let mut down = Resampler::new(48_000, 16_000);
        let input = pcm(&[3, 6, 9, -3, 0, 3]);
        assert_eq!(samples(&down.process(&input)), vec![6, 0]);
        // Streaming continuity: odd chunk boundaries carry the same result as one shot.
        let mut split = Resampler::new(48_000, 16_000);
        let first = samples(&split.process(&pcm(&[3, 6])));
        let second = samples(&split.process(&pcm(&[9, -3, 0, 3])));
        assert!(first.is_empty());
        assert_eq!([first.as_slice(), second.as_slice()].concat(), vec![6, 0]);

        // 16k -> 24k linear interpolation (src/dst = 2/3), keeping the carried tail sample.
        let mut up = Resampler::new(16_000, 24_000);
        let out = samples(&up.process(&pcm(&[0, 120, 240, 360])));
        assert_eq!(out, vec![0, 80, 160, 240, 320]);
        let carried = samples(&up.process(&pcm(&[480, 600])));
        assert_eq!(carried, vec![399, 479, 560]);
        // Identity passes bytes through unchanged.
        let mut same = Resampler::new(16_000, 16_000);
        assert_eq!(same.process(&pcm(&[7, -7])), pcm(&[7, -7]));
    }

    #[test]
    fn streaming_urls_convert_schemes_and_keep_provider_queries() {
        assert_eq!(
            openai_streaming_url("https://api.openai.com/v1").unwrap(),
            "wss://api.openai.com/v1/realtime?intent=transcription"
        );
        assert_eq!(
            openai_streaming_url("http://127.0.0.1:9/v1").unwrap(),
            "ws://127.0.0.1:9/v1/realtime?intent=transcription"
        );
        let xai = xai_streaming_url(
            "https://api.x.ai/v1",
            "grok-voice-transcribe-2.0",
            Some("en"),
        )
        .unwrap();
        assert!(xai.starts_with("wss://api.x.ai/v1/stt?"), "{xai}");
        assert!(xai.contains("sample_rate=16000"), "{xai}");
        assert!(xai.contains("encoding=pcm"), "{xai}");
        assert!(xai.contains("interim_results=true"), "{xai}");
        assert!(xai.contains("model=grok-voice-transcribe-2.0"), "{xai}");
        assert!(xai.contains("language=en"), "{xai}");
        let eleven = elevenlabs_streaming_url("https://api.elevenlabs.io/v1", None).unwrap();
        assert!(
            eleven.starts_with("wss://api.elevenlabs.io/v1/speech-to-text/realtime?"),
            "{eleven}"
        );
        assert!(eleven.contains("model_id=scribe_v2_realtime"), "{eleven}");
        assert!(eleven.contains("audio_format=pcm_16000"), "{eleven}");
        assert!(eleven.contains("commit_strategy=vad"), "{eleven}");
    }

    #[derive(Clone)]
    struct FakeConnection {
        sent: Arc<Mutex<Vec<String>>>,
        sent_binary: Arc<Mutex<Vec<Vec<u8>>>>,
        incoming: Arc<Mutex<std::collections::VecDeque<StreamingRecv>>>,
        after_commit: Arc<Mutex<Vec<StreamingRecv>>>,
    }

    type SentLog = Arc<Mutex<Vec<String>>>;
    type BinaryLog = Arc<Mutex<Vec<Vec<u8>>>>;

    impl FakeConnection {
        fn new(incoming: Vec<StreamingRecv>) -> (Self, SentLog, BinaryLog) {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sent_binary = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    sent: Arc::clone(&sent),
                    sent_binary: Arc::clone(&sent_binary),
                    incoming: Arc::new(Mutex::new(incoming.into())),
                    after_commit: Arc::new(Mutex::new(Vec::new())),
                },
                sent,
                sent_binary,
            )
        }

        fn with_after_commit(mut self, frames: Vec<StreamingRecv>) -> Self {
            self.after_commit = Arc::new(Mutex::new(frames));
            self
        }
    }

    impl StreamingConnection for FakeConnection {
        fn send_text(&mut self, message: &str) -> Result<(), String> {
            self.sent.lock().unwrap().push(message.to_owned());
            if message.contains("\"commit\":true") || message.contains("\"audio.done\"") {
                let mut incoming = self.incoming.lock().unwrap();
                for frame in self.after_commit.lock().unwrap().iter() {
                    incoming.push_back(frame.clone());
                }
            }
            Ok(())
        }
        fn send_binary(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.sent_binary.lock().unwrap().push(bytes.to_vec());
            Ok(())
        }
        fn recv(&mut self) -> StreamingRecv {
            self.incoming
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(StreamingRecv::Empty)
        }
    }

    struct FakeConnector {
        specs: Arc<Mutex<Vec<StreamingConnectionSpec>>>,
        connection: FakeConnection,
        fail: bool,
    }

    impl StreamingConnector for FakeConnector {
        fn connect(
            &self,
            spec: &StreamingConnectionSpec,
        ) -> Result<Box<dyn StreamingConnection>, String> {
            self.specs.lock().unwrap().push(spec.clone());
            if self.fail {
                return Err("connect failed".to_owned());
            }
            Ok(Box::new(self.connection.clone()))
        }
    }

    fn fixture(config: &str, env: &str) -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("config.yaml"), config).unwrap();
        std::fs::write(temp.path().join(".env"), env).unwrap();
        temp
    }

    #[test]
    fn streaming_spec_requires_opt_in_and_respects_managed_selection() {
        let temp = fixture(
            "stt:\n  provider: openai\n  streaming: false\n  openai:\n    base_url: http://127.0.0.1:9/v1\n",
            "",
        );
        assert!(!streaming_available(temp.path()));
        std::fs::write(
            temp.path().join("config.yaml"),
            "stt:\n  provider: openai\n  streaming: true\n  openai:\n    base_url: http://127.0.0.1:9/v1\n    streaming_model: gpt-live-transcribe\n",
        )
        .unwrap();
        assert!(streaming_available(temp.path()));
        let config = media::media_config(temp.path()).stt;
        let spec = streaming_spec(temp.path(), &config).unwrap();
        assert_eq!(spec.provider, "openai");
        assert_eq!(
            spec.url,
            "ws://127.0.0.1:9/v1/realtime?intent=transcription"
        );
        assert_eq!(spec.model, "gpt-live-transcribe");
        assert_eq!(
            spec.headers.get("Authorization").map(String::as_str),
            Some("Bearer not-needed")
        );

        // Managed `nous` selects the REST gateway proxy, never a Realtime socket.
        std::fs::write(
            temp.path().join("config.yaml"),
            "stt:\n  provider: nous\n  streaming: true\n  openai:\n    base_url: http://127.0.0.1:9/v1\n",
        )
        .unwrap();
        let config = media::media_config(temp.path()).stt;
        assert!(streaming_spec(temp.path(), &config).is_none());
    }

    #[test]
    fn openai_realtime_session_streams_resampled_audio_and_emits_partials() {
        let temp = fixture(
            "stt:\n  provider: openai\n  streaming: true\n  openai:\n    base_url: http://127.0.0.1:9/v1\n    streaming_model: gpt-live-transcribe\n  language: en\n  prompt: Hermes\n",
            "",
        );
        let (connection, sent, _sent_binary) = FakeConnection::new(vec![
            StreamingRecv::Frame(StreamingFrame::Text(
                json!({"type": "input_audio_buffer.speech_started"}).to_string(),
            )),
            StreamingRecv::Frame(StreamingFrame::Text(
                json!({"type": "response.input_audio_transcription.delta", "delta": "hello "})
                    .to_string(),
            )),
            StreamingRecv::Frame(StreamingFrame::Text(
                json!({"type": "response.input_audio_transcription.delta", "delta": "world"})
                    .to_string(),
            )),
            StreamingRecv::Frame(StreamingFrame::Text(
                json!({"type": "response.input_audio_transcription.completed", "transcript": "hello world"})
                    .to_string(),
            )),
        ]);
        let connector = FakeConnector {
            specs: Arc::new(Mutex::new(Vec::new())),
            connection,
            fail: false,
        };
        let partials = Arc::new(Mutex::new(Vec::new()));
        let partials_for_cb = Arc::clone(&partials);
        let mut session = open_streaming_session(
            temp.path(),
            &connector,
            Some(Box::new(move |text| {
                partials_for_cb.lock().unwrap().push(text.to_owned());
            })),
        )
        .expect("session opens");
        assert_eq!(session.provider(), "openai");
        let spec = connector.specs.lock().unwrap()[0].clone();
        assert_eq!(spec.model, "gpt-live-transcribe");
        assert_eq!(spec.language.as_deref(), Some("en"));
        assert_eq!(spec.prompt.as_deref(), Some("Hermes"));

        let open = sent.lock().unwrap()[0].clone();
        let open: Value = serde_json::from_str(&open).unwrap();
        assert_eq!(open["type"], "session.update");
        assert_eq!(open["session"]["type"], "transcription");
        assert_eq!(
            open["session"]["audio"]["input"]["transcription"]["languages"],
            json!(["en"])
        );
        assert_eq!(
            open["session"]["audio"]["input"]["transcription"]["prompt"],
            "Hermes"
        );
        assert_eq!(open["session"]["audio"]["input"]["format"]["rate"], 24000);

        // 4 samples at 16 kHz -> 5 samples at 24 kHz in the appended base64 PCM.
        session.push_audio(&pcm(&[0, 120, 240, 360])).unwrap();
        let sent_now = sent.lock().unwrap().clone();
        assert_eq!(sent_now.len(), 2, "{sent_now:?}");
        let append: Value = serde_json::from_str(&sent_now[1]).unwrap();
        assert_eq!(append["type"], "input_audio_buffer.append");
        assert_eq!(
            samples(&BASE64.decode(append["audio"].as_str().unwrap()).unwrap()),
            vec![0, 80, 160, 240, 320]
        );
        assert_eq!(
            *partials.lock().unwrap(),
            vec!["hello".to_owned(), "hello world".to_owned()]
        );
        assert_eq!(session.partial_transcript(), "hello world");
        let result = session.finalize();
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["transcript"], "hello world");
        assert_eq!(result["provider"], "openai");
    }

    #[test]
    fn openai_realtime_empty_audio_finalizes_with_empty_transcript() {
        let temp = fixture(
            "stt:\n  provider: openai\n  streaming: true\n  openai:\n    base_url: http://127.0.0.1:9/v1\n",
            "",
        );
        let (connection, _, _) = FakeConnection::new(Vec::new());
        let connector = FakeConnector {
            specs: Arc::new(Mutex::new(Vec::new())),
            connection,
            fail: false,
        };
        let mut session = open_streaming_session(temp.path(), &connector, None).unwrap();
        let result = session.finalize();
        assert_eq!(result["success"], true);
        assert_eq!(result["transcript"], "");
    }

    #[test]
    fn xai_streaming_session_backlogs_until_created_and_stitches_utterances() {
        let temp = fixture(
            "stt:\n  provider: xai\n  streaming: true\n  xai:\n    base_url: http://127.0.0.1:9/v1\n    model: grok-voice-transcribe-2.0\n",
            "XAI_API_KEY=xai-key\n",
        );
        let (connection, sent, sent_binary) = FakeConnection::new(vec![
            StreamingRecv::Frame(StreamingFrame::Text(
                json!({"type": "transcript.created"}).to_string(),
            )),
            StreamingRecv::Frame(StreamingFrame::Text(
                json!({"type": "transcript.partial", "text": "hel", "speech_final": false})
                    .to_string(),
            )),
            StreamingRecv::Frame(StreamingFrame::Text(
                json!({"type": "transcript.partial", "text": "hello", "is_final": true})
                    .to_string(),
            )),
            StreamingRecv::Frame(StreamingFrame::Text(
                json!({"type": "transcript.partial", "text": "first part", "speech_final": true})
                    .to_string(),
            )),
            StreamingRecv::Frame(StreamingFrame::Text(
                json!({"type": "transcript.partial", "text": "second", "speech_final": true})
                    .to_string(),
            )),
        ]);
        let connection = connection.with_after_commit(vec![StreamingRecv::Frame(
            StreamingFrame::Text(json!({"type": "transcript.done"}).to_string()),
        )]);
        let connector = FakeConnector {
            specs: Arc::new(Mutex::new(Vec::new())),
            connection,
            fail: false,
        };
        let mut session = open_streaming_session(temp.path(), &connector, None).unwrap();
        let spec = connector.specs.lock().unwrap()[0].clone();
        assert!(
            spec.url.starts_with("ws://127.0.0.1:9/v1/stt?"),
            "{}",
            spec.url
        );
        assert_eq!(
            spec.headers.get("Authorization").map(String::as_str),
            Some("Bearer xai-key")
        );
        assert_eq!(spec.model, "grok-voice-transcribe-2.0");

        // Audio pushed before transcript.created is backlogged, then flushed as binary.
        session.push_audio(&pcm(&[1, 2, 3])).unwrap();
        assert_eq!(*sent_binary.lock().unwrap(), vec![pcm(&[1, 2, 3])]);
        assert_eq!(session.partial_transcript(), "first part second");
        let result = session.finalize();
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["transcript"], "first part second");
        assert_eq!(result["provider"], "xai");
        assert!(
            sent.lock()
                .unwrap()
                .iter()
                .any(|message| message.contains("audio.done"))
        );
    }

    #[test]
    fn elevenlabs_realtime_session_commits_and_handles_ending_events() {
        let temp = fixture(
            "stt:\n  provider: elevenlabs\n  streaming: true\n  elevenlabs:\n    base_url: http://127.0.0.1:9/v1\n",
            "ELEVENLABS_API_KEY=eleven-key\n",
        );
        let (connection, sent, _) = FakeConnection::new(vec![
            StreamingRecv::Frame(StreamingFrame::Text(
                json!({"message_type": "session_started"}).to_string(),
            )),
            StreamingRecv::Frame(StreamingFrame::Text(
                json!({"message_type": "partial_transcript", "text": "hel"}).to_string(),
            )),
            StreamingRecv::Frame(StreamingFrame::Text(
                json!({"message_type": "committed_transcript", "text": "hello"}).to_string(),
            )),
        ]);
        let connection =
            connection.with_after_commit(vec![StreamingRecv::Frame(StreamingFrame::Text(
                json!({"message_type": "committed_transcript", "text": "world"}).to_string(),
            ))]);
        let connector = FakeConnector {
            specs: Arc::new(Mutex::new(Vec::new())),
            connection,
            fail: false,
        };
        let mut session = open_streaming_session(temp.path(), &connector, None).unwrap();
        let spec = connector.specs.lock().unwrap()[0].clone();
        assert_eq!(
            spec.headers.get("xi-api-key").map(String::as_str),
            Some("eleven-key")
        );
        assert_eq!(spec.model, ELEVENLABS_REALTIME_MODEL);
        assert!(
            spec.url
                .contains("/v1/speech-to-text/realtime?model_id=scribe_v2_realtime"),
            "{}",
            spec.url
        );

        session.push_audio(&pcm(&[9, 9])).unwrap();
        assert_eq!(session.partial_transcript(), "hello");
        let result = session.finalize();
        assert_eq!(result["success"], true, "{result}");
        assert_eq!(result["transcript"], "hello world");
        assert_eq!(result["provider"], "elevenlabs");
        let messages = sent.lock().unwrap().clone();
        assert!(messages[0].contains("\"commit\":false"), "{messages:?}");
        assert!(
            messages.last().unwrap().contains("\"commit\":true"),
            "{messages:?}"
        );
    }

    #[test]
    fn streaming_connect_failure_returns_none_and_cancel_errors() {
        let temp = fixture(
            "stt:\n  provider: openai\n  streaming: true\n  openai:\n    base_url: http://127.0.0.1:9/v1\n",
            "",
        );
        let (connection, _, _) = FakeConnection::new(Vec::new());
        let connector = FakeConnector {
            specs: Arc::new(Mutex::new(Vec::new())),
            connection,
            fail: true,
        };
        assert!(open_streaming_session(temp.path(), &connector, None).is_none());
        let (connection, _, _) =
            FakeConnection::new(vec![StreamingRecv::Error("socket closed".to_owned())]);
        let connector = FakeConnector {
            specs: Arc::new(Mutex::new(Vec::new())),
            connection,
            fail: false,
        };
        let mut session = open_streaming_session(temp.path(), &connector, None).unwrap();
        session.push_audio(&pcm(&[0, 0])).unwrap();
        let result = session.finalize();
        assert_eq!(result["success"], false);
        assert!(result["error"].as_str().unwrap().contains("socket closed"));

        // Cancelling an open session reports the cancelled envelope.
        let (connection, _, _) = FakeConnection::new(Vec::new());
        let connector = FakeConnector {
            specs: Arc::new(Mutex::new(Vec::new())),
            connection,
            fail: false,
        };
        let mut session = open_streaming_session(temp.path(), &connector, None).unwrap();
        assert_eq!(session.cancel()["error"], "cancelled");

        // Finalize waiting polls Empty up to its deadline (zero timeout times out deterministically).
        let (connection, _, _) = FakeConnection::new(Vec::new());
        let connector = FakeConnector {
            specs: Arc::new(Mutex::new(Vec::new())),
            connection,
            fail: false,
        };
        let mut session = open_streaming_session(temp.path(), &connector, None).unwrap();
        session.push_audio(&pcm(&[0, 0])).unwrap();
        let result = session.finalize_with_timeout(Duration::ZERO);
        assert_eq!(result["success"], false);
        assert!(result["error"].as_str().unwrap().contains("timed out"));
    }
}
