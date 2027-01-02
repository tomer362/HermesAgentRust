//! Provider-agnostic streaming TTS: sentence chunking, interruption latch, per-sentence byte
//! cap, provider resolution and OpenAI/Gemini/ElevenLabs/xAI wire protocols behind injectable
//! HTTP/WebSocket seams.
//!
//! Mirrors `speech/synthesis/streaming.py` at the pinned upstream commit without pulling in a
//! concrete WebSocket runtime: the production HTTP transport is bounded `reqwest`, while the
//! xAI WebSocket wire is driven by a host-provided [`StreamingTtsWebSocketConnector`] (the same
//! seam philosophy as live STT). Every external call stays bounded and deterministic tests
//! inject fake transports/sockets.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hermes_config::media::TtsConfig;
use regex::Regex;
use serde_json::{Value, json};

use crate::media;
use crate::media_providers::{self, MediaProviderRegistry, TtsProvider, TtsRequest};
use crate::speech_streaming::{StreamingFrame, StreamingRecv};
use crate::speech_text;
use crate::streaming_ws::{
    BlockingWebSocket, BlockingWebSocketConfig, WebSocketFrame, WebSocketRecv,
};

/// Per-sentence PCM byte cap, mirroring the sync providers' 16 MiB bounded-body invariant.
pub const STREAM_SENTENCE_BYTE_CAP: usize = 16 * 1024 * 1024;
pub const DEFAULT_STREAMING_SAMPLE_RATE: u32 = 24_000;
pub const DEFAULT_XAI_SAMPLE_RATE: u32 = 24_000;
pub const DEFAULT_OPENAI_TTS_MODEL: &str = "gpt-4o-mini-tts";
pub const DEFAULT_OPENAI_TTS_VOICE: &str = "alloy";
pub const DEFAULT_ELEVENLABS_VOICE_ID: &str = "pNInz6obpgDQGcFmaJgB";
pub const DEFAULT_ELEVENLABS_MODEL_ID: &str = "eleven_multilingual_v2";
pub const DEFAULT_ELEVENLABS_STREAMING_MODEL_ID: &str = "eleven_flash_v2_5";
pub const DEFAULT_ELEVENLABS_BASE_URL: &str = "https://api.elevenlabs.io";
pub const DEFAULT_GEMINI_TTS_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";
pub const DEFAULT_GEMINI_TTS_MODEL: &str = "gemini-2.5-flash-preview-tts";
pub const DEFAULT_GEMINI_TTS_VOICE: &str = "Kore";
pub const DEFAULT_OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
pub const DEFAULT_XAI_TTS_VOICE: &str = "eve";
pub const DEFAULT_XAI_TTS_LANGUAGE: &str = "en";
pub const DEFAULT_XAI_STREAMING_URL: &str = "wss://api.x.ai/v1/tts";
pub const STREAMING_TTS_PROVIDERS: [&str; 4] = ["elevenlabs", "gemini", "openai", "xai"];
/// Fallback priority for `tts.streaming.provider: auto` (edge is absent: no chunked PCM API).
pub const STREAMING_PROVIDER_PRIORITY: [&str; 4] = ["elevenlabs", "gemini", "openai", "xai"];
pub const SPEECH_INTERRUPTED_NOTE: &str =
    "[Note: the user interrupted your previous spoken reply before it finished.]";
pub const INTERRUPT_TTL_SECONDS: u64 = 120;
const MAX_STREAM_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const STREAM_RESPONSE_CHUNK_BYTES: usize = 64 * 1024;
const MAX_EMPTY_XAI_RECV_POLLS: usize = 1024;
/// Poll slice used by the bundled xAI WebSocket adapter so `MAX_EMPTY_XAI_RECV_POLLS` spans ~60s.
const TTS_WS_POLL_TIMEOUT: Duration = Duration::from_millis(60);
const MANAGED_OPENAI_TTS_MODELS: [&str; 3] = ["gpt-4o-mini-tts", "tts-1", "tts-1-hd"];

static RATE_PARAM_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:^|[;\s])rate\s*=\s*(\d+)").expect("rate param regex"));

/// Incremental sentence cutter for LLM text deltas, shared by CLI/dashboard streaming surfaces.
/// Strips complete reasoning blocks (even split across deltas) and merges fragments shorter
/// than `min_len` into the following sentence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SentenceChunker {
    pub min_len: usize,
    pub buf: String,
}

impl Default for SentenceChunker {
    fn default() -> Self {
        Self::new(20)
    }
}

impl SentenceChunker {
    pub fn new(min_len: usize) -> Self {
        Self {
            min_len,
            buf: String::new(),
        }
    }

    /// Chunker honouring `tts.streaming.min_len` (floor 1).
    pub fn from_config(config: &TtsConfig) -> Self {
        Self::new(config.streaming.min_len.max(1))
    }

    pub fn feed(&mut self, delta: &str) -> Vec<String> {
        let combined = format!("{}{}", self.buf, delta);
        self.buf = speech_text::strip_complete_think_blocks(&combined);
        if speech_text::has_open_think_tag(&self.buf) {
            return Vec::new();
        }
        let mut out = Vec::new();
        let mut start = 0usize;
        while let Some((_, match_end)) = find_sentence_boundary(&self.buf, start) {
            let head = self.buf[..match_end].to_owned();
            if head.trim().chars().count() < self.min_len {
                start = match_end;
                continue;
            }
            out.push(head);
            self.buf = self.buf[match_end..].to_owned();
            start = 0;
        }
        out
    }

    pub fn flush(&mut self) -> Vec<String> {
        let mut tail = speech_text::strip_complete_think_blocks(&self.buf);
        if let Some(start) = speech_text::open_think_tag_start(&tail) {
            tail.truncate(start);
        }
        self.buf.clear();
        let tail = tail.trim();
        if tail.is_empty() {
            Vec::new()
        } else {
            vec![tail.to_owned()]
        }
    }
}

fn find_sentence_boundary(text: &str, from: usize) -> Option<(usize, usize)> {
    if from > text.len() {
        return None;
    }
    let mut previous = text[..from].chars().next_back();
    for (offset, ch) in text[from..].char_indices() {
        let index = from + offset;
        if previous.is_some_and(|prev| matches!(prev, '.' | '!' | '?')) && ch.is_whitespace() {
            return Some((index, index + ch.len_utf8()));
        }
        if ch == '\n' && text[index..].starts_with("\n\n") {
            return Some((index, index + 2));
        }
        previous = Some(ch);
    }
    None
}

/// Process-global interruption latch: a barge-in marks the reply; the next turn's submit path
/// takes it once (within the TTL) and prepends [`SPEECH_INTERRUPTED_NOTE`].
#[derive(Debug)]
pub struct SpeechInterruptionLatch {
    interrupted_at: Mutex<Option<Instant>>,
    ttl: Duration,
}

impl Default for SpeechInterruptionLatch {
    fn default() -> Self {
        Self::new(Duration::from_secs(INTERRUPT_TTL_SECONDS))
    }
}

impl SpeechInterruptionLatch {
    pub fn new(ttl: Duration) -> Self {
        Self {
            interrupted_at: Mutex::new(None),
            ttl,
        }
    }

    pub fn mark(&self) {
        self.mark_at(Instant::now());
    }

    pub fn mark_at(&self, at: Instant) {
        *self
            .interrupted_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(at);
    }

    /// Pop the latch; true when a barge happened within the TTL.
    pub fn take(&self) -> bool {
        self.take_at(Instant::now())
    }

    pub fn take_at(&self, now: Instant) -> bool {
        let at = self
            .interrupted_at
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        at.is_some_and(|at| now.saturating_duration_since(at) < self.ttl)
    }
}

static SPEECH_INTERRUPTION: LazyLock<SpeechInterruptionLatch> =
    LazyLock::new(SpeechInterruptionLatch::default);

pub fn mark_speech_interrupted() {
    SPEECH_INTERRUPTION.mark();
}

pub fn mark_speech_interrupted_at(at: Instant) {
    SPEECH_INTERRUPTION.mark_at(at);
}

pub fn take_speech_interrupted() -> bool {
    SPEECH_INTERRUPTION.take()
}

pub fn take_speech_interrupted_at(now: Instant) -> bool {
    SPEECH_INTERRUPTION.take_at(now)
}

/// Pass chunks through, stopping before a chunk that would cross the per-sentence byte cap.
pub fn cap_stream_chunks<I>(chunks: I, cap: usize) -> Vec<Vec<u8>>
where
    I: IntoIterator<Item = Vec<u8>>,
{
    let mut total = 0usize;
    let mut out = Vec::new();
    for chunk in chunks {
        total = total.saturating_add(chunk.len());
        if total > cap {
            break;
        }
        out.push(chunk);
    }
    out
}

pub fn parse_pcm_sample_rate(raw: &str) -> Option<u32> {
    raw.trim().parse::<u32>().ok().filter(|rate| *rate > 0)
}

/// Rate an OpenAI-compatible TTS endpoint advertises: `X-Audio-Sample-Rate` or `rate=` in
/// `Content-Type` (`audio/L16; rate=16000`). An explicit invalid header does not fall back.
pub fn sample_rate_from_headers(
    x_audio_sample_rate: Option<&str>,
    content_type: Option<&str>,
) -> Option<u32> {
    if let Some(raw) = x_audio_sample_rate {
        return parse_pcm_sample_rate(raw);
    }
    let captures = RATE_PARAM_RE.captures(content_type?)?;
    parse_pcm_sample_rate(captures.get(1)?.as_str())
}

fn header_value<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

pub fn sample_rate_from_header_map(headers: &BTreeMap<String, String>) -> Option<u32> {
    sample_rate_from_headers(
        header_value(headers, "x-audio-sample-rate"),
        header_value(headers, "content-type"),
    )
}

/// Injectable HTTP transport for streaming TTS requests (OpenAI/Gemini/ElevenLabs).
#[async_trait]
pub trait StreamingTtsHttp: Send + Sync {
    async fn post(&self, request: &HttpStreamingRequest) -> Result<HttpStreamingResponse, String>;
}

#[derive(Clone, Debug, PartialEq)]
pub struct HttpStreamingRequest {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpStreamingResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub chunks: Vec<Vec<u8>>,
}

/// Production bounded HTTP transport (60s timeout, 16 MiB body cap, 64 KiB chunk slicing).
#[derive(Clone, Copy, Debug, Default)]
pub struct ReqwestStreamingTtsHttp;

#[async_trait]
impl StreamingTtsHttp for ReqwestStreamingTtsHttp {
    async fn post(&self, request: &HttpStreamingRequest) -> Result<HttpStreamingResponse, String> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| error.to_string())?;
        let mut builder = client.post(&request.url);
        for (name, value) in &request.headers {
            builder = builder.header(name, value);
        }
        let response = builder.json(&request.body).send().await.map_err(|error| {
            if error.is_timeout() {
                "request timed out".to_owned()
            } else {
                format!("{}", error.without_url())
            }
        })?;
        let status = response.status().as_u16();
        let mut headers = BTreeMap::new();
        for (name, value) in response.headers() {
            if let Ok(text) = value.to_str() {
                headers.insert(name.as_str().to_ascii_lowercase(), text.to_owned());
            }
        }
        let bytes = media::read_body_bounded(response, MAX_STREAM_RESPONSE_BYTES).await?;
        let chunks = bytes
            .chunks(STREAM_RESPONSE_CHUNK_BYTES)
            .map(<[u8]>::to_vec)
            .collect();
        Ok(HttpStreamingResponse {
            status,
            headers,
            chunks,
        })
    }
}

/// Injectable send/receive seam for one xAI streaming TTS WebSocket.
pub trait StreamingTtsWebSocket: Send {
    fn send_text(&mut self, message: &str) -> Result<(), String>;
    fn recv(&mut self) -> StreamingRecv;
}

/// Injectable connector seam opening a streaming TTS WebSocket for a resolved URL/headers.
pub trait StreamingTtsWebSocketConnector: Send + Sync {
    fn connect(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<Box<dyn StreamingTtsWebSocket>, String>;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoStreamingTtsWebSocketConnector;

impl StreamingTtsWebSocketConnector for NoStreamingTtsWebSocketConnector {
    fn connect(
        &self,
        _url: &str,
        _headers: &BTreeMap<String, String>,
    ) -> Result<Box<dyn StreamingTtsWebSocket>, String> {
        Err(
            "no streaming TTS WebSocket client is bundled; inject a StreamingTtsWebSocketConnector"
                .to_owned(),
        )
    }
}

/// Bundled `tokio-tungstenite` WebSocket connector for xAI streaming TTS.
#[derive(Clone, Copy, Debug)]
pub struct TungsteniteStreamingTtsWebSocketConnector {
    config: BlockingWebSocketConfig,
    poll_timeout: Duration,
}

impl Default for TungsteniteStreamingTtsWebSocketConnector {
    fn default() -> Self {
        Self {
            config: BlockingWebSocketConfig::default(),
            poll_timeout: TTS_WS_POLL_TIMEOUT,
        }
    }
}

impl TungsteniteStreamingTtsWebSocketConnector {
    pub fn new(config: BlockingWebSocketConfig) -> Self {
        Self {
            config,
            poll_timeout: TTS_WS_POLL_TIMEOUT,
        }
    }

    pub fn with_poll_timeout(mut self, poll_timeout: Duration) -> Self {
        self.poll_timeout = poll_timeout;
        self
    }
}

struct TungsteniteTtsSocket {
    socket: BlockingWebSocket,
    poll_timeout: Duration,
}

impl StreamingTtsWebSocket for TungsteniteTtsSocket {
    fn send_text(&mut self, message: &str) -> Result<(), String> {
        self.socket.send_text(message)
    }

    fn recv(&mut self) -> StreamingRecv {
        match self.socket.recv_timeout(self.poll_timeout) {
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

impl StreamingTtsWebSocketConnector for TungsteniteStreamingTtsWebSocketConnector {
    fn connect(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<Box<dyn StreamingTtsWebSocket>, String> {
        let socket = BlockingWebSocket::connect(url, headers, self.config)?;
        Ok(Box::new(TungsteniteTtsSocket {
            socket,
            poll_timeout: self.poll_timeout,
        }))
    }
}

/// Resolved streaming provider (availability already checked).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StreamingTtsProvider {
    ElevenLabs { sample_rate: u32 },
    Gemini { sample_rate: u32 },
    OpenAi { sample_rate: u32 },
    Xai { sample_rate: u32 },
}

impl StreamingTtsProvider {
    pub fn name(&self) -> &'static str {
        match self {
            Self::ElevenLabs { .. } => "elevenlabs",
            Self::Gemini { .. } => "gemini",
            Self::OpenAi { .. } => "openai",
            Self::Xai { .. } => "xai",
        }
    }

    pub fn sample_rate(&self) -> u32 {
        match self {
            Self::ElevenLabs { sample_rate }
            | Self::Gemini { sample_rate }
            | Self::OpenAi { sample_rate }
            | Self::Xai { sample_rate } => *sample_rate,
        }
    }

    pub fn channels(&self) -> u16 {
        1
    }
}

fn configured_provider(config: &TtsConfig) -> String {
    let provider = config.provider.trim().to_ascii_lowercase();
    let provider = if provider.is_empty() {
        "edge".to_owned()
    } else {
        provider
    };
    if provider == media_providers::NOUS_MANAGED_PROVIDER {
        "openai".to_owned()
    } else {
        provider
    }
}

fn managed_selection(config: &TtsConfig) -> bool {
    media_providers::selection_name(&config.provider, config.use_gateway).as_deref()
        == Some(media_providers::NOUS_MANAGED_PROVIDER)
}

fn openai_available(
    profile: &Path,
    config: &TtsConfig,
    gateway: &dyn media_providers::ManagedGateway,
) -> bool {
    if managed_selection(config) {
        return media_providers::resolve_openai_audio_gateway(
            profile,
            "tts",
            Some(media_providers::NOUS_MANAGED_PROVIDER),
            gateway,
        )
        .ok()
        .flatten()
        .is_some();
    }
    media::resolve_secret(
        profile,
        &config.openai.api_key,
        &config.openai.key_env,
        &["VOICE_TOOLS_OPENAI_KEY", "OPENAI_API_KEY"],
    )
    .is_some()
}

fn elevenlabs_available(profile: &Path) -> bool {
    media::resolve_secret(profile, "", "", &["ELEVENLABS_API_KEY"]).is_some()
}

fn gemini_available(profile: &Path) -> bool {
    media::resolve_secret(profile, "", "", &["GEMINI_API_KEY", "GOOGLE_API_KEY"]).is_some()
}

fn xai_available(profile: &Path) -> bool {
    media::profile_env(profile, "XAI_API_KEY").is_some()
}

fn openai_initial_sample_rate(config: &TtsConfig) -> u32 {
    if config.openai.pcm_sample_rate > 0 {
        config.openai.pcm_sample_rate
    } else {
        DEFAULT_STREAMING_SAMPLE_RATE
    }
}

fn instantiate_provider(
    profile: &Path,
    config: &TtsConfig,
    name: &str,
    gateway: &dyn media_providers::ManagedGateway,
) -> Option<StreamingTtsProvider> {
    match name {
        "elevenlabs" if elevenlabs_available(profile) => Some(StreamingTtsProvider::ElevenLabs {
            sample_rate: DEFAULT_STREAMING_SAMPLE_RATE,
        }),
        "gemini" if gemini_available(profile) => Some(StreamingTtsProvider::Gemini {
            sample_rate: DEFAULT_STREAMING_SAMPLE_RATE,
        }),
        "openai" if openai_available(profile, config, gateway) => {
            Some(StreamingTtsProvider::OpenAi {
                sample_rate: openai_initial_sample_rate(config),
            })
        }
        "xai" if xai_available(profile) => Some(StreamingTtsProvider::Xai {
            sample_rate: DEFAULT_XAI_SAMPLE_RATE,
        }),
        _ => None,
    }
}

/// Resolve a ready streaming provider for the configured provider (or `preferred`) using the
/// environment-backed managed gateway for `tts.provider: nous`.
pub fn resolve_streaming_provider(
    profile: &Path,
    config: &TtsConfig,
    preferred: Option<&str>,
) -> Option<StreamingTtsProvider> {
    resolve_streaming_provider_with_gateway(
        profile,
        config,
        preferred,
        &media_providers::EnvManagedGateway,
    )
}

/// Resolve a ready streaming provider with an injectable managed gateway. `tts.streaming.provider: auto`
/// picks the first available in [`STREAMING_PROVIDER_PRIORITY`]; a pinned name never substitutes
/// another provider; an explicit managed `nous` selection routes through the `openai-audio`
/// gateway stream; an absent pinned/configured streamer returns `None` so callers use the sync
/// per-sentence path without changing the user's voice.
pub fn resolve_streaming_provider_with_gateway(
    profile: &Path,
    config: &TtsConfig,
    preferred: Option<&str>,
    gateway: &dyn media_providers::ManagedGateway,
) -> Option<StreamingTtsProvider> {
    let pinned = config.streaming.provider.trim().to_ascii_lowercase();
    if pinned == "auto" {
        for name in STREAMING_PROVIDER_PRIORITY {
            if let Some(provider) = instantiate_provider(profile, config, name, gateway) {
                return Some(provider);
            }
        }
        return None;
    }
    let name = if !pinned.is_empty() {
        pinned
    } else if let Some(preferred) = preferred.map(str::trim).filter(|value| !value.is_empty()) {
        preferred.to_ascii_lowercase()
    } else {
        configured_provider(config)
    };
    let name = if name == media_providers::NOUS_MANAGED_PROVIDER {
        "openai".to_owned()
    } else {
        name
    };
    instantiate_provider(profile, config, &name, gateway)
}

pub fn streaming_available(profile: &Path, config: &TtsConfig) -> bool {
    streaming_available_with_gateway(profile, config, &media_providers::EnvManagedGateway)
}

pub fn streaming_available_with_gateway(
    profile: &Path,
    config: &TtsConfig,
    gateway: &dyn media_providers::ManagedGateway,
) -> bool {
    resolve_streaming_provider_with_gateway(profile, config, None, gateway).is_some()
}

pub fn openai_streaming_url(base_url: &str) -> String {
    format!("{}/audio/speech", base_url.trim_end_matches('/'))
}

pub fn gemini_streaming_url(base_url: &str, model: &str) -> String {
    format!(
        "{}/models/{model}:streamGenerateContent?alt=sse",
        crate::vision_analyze::gemini_base_url(base_url)
    )
}

pub fn elevenlabs_streaming_url(base_url: &str, voice_id: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    let base = if trimmed.ends_with("/v1") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/v1")
    };
    format!("{base}/text-to-speech/{voice_id}?output_format=pcm_24000")
}

pub fn xai_streaming_url(
    base: &str,
    voice: &str,
    language: &str,
    sample_rate: u32,
) -> Option<String> {
    let mut url = reqwest::Url::parse(base.trim()).ok()?;
    let scheme = match url.scheme() {
        "ws" => "ws",
        "wss" => "wss",
        "http" => "ws",
        "https" => "wss",
        _ => return None,
    };
    if url.scheme() != scheme {
        url.set_scheme(scheme).ok()?;
    }
    url.query_pairs_mut()
        .append_pair("voice", voice)
        .append_pair("language", language)
        .append_pair("codec", "pcm")
        .append_pair("sample_rate", &sample_rate.to_string());
    Some(url.to_string())
}

fn json_headers(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
    entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

pub fn openai_streaming_request(
    profile: &Path,
    config: &TtsConfig,
    text: &str,
) -> Option<HttpStreamingRequest> {
    openai_streaming_request_with_gateway(
        profile,
        config,
        text,
        &media_providers::EnvManagedGateway,
    )
    .ok()
}

/// Build the streaming OpenAI speech request with an injectable managed gateway. Explicit
/// managed `nous` selections ignore direct keys and route through `{gateway_origin}/v1` with
/// the gateway user token, coercing unsupported models to `gpt-4o-mini-tts` unless the user
/// pointed `tts.openai.base_url` at their own endpoint (matching the sync TTS path).
pub fn openai_streaming_request_with_gateway(
    profile: &Path,
    config: &TtsConfig,
    text: &str,
    gateway: &dyn media_providers::ManagedGateway,
) -> Result<HttpStreamingRequest, String> {
    let (base_url, api_key, managed) = if managed_selection(config) {
        let route = media_providers::resolve_openai_audio_gateway(
            profile,
            "tts",
            Some(media_providers::NOUS_MANAGED_PROVIDER),
            gateway,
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
        let api_key = media::resolve_secret(
            profile,
            &config.openai.api_key,
            &config.openai.key_env,
            &["VOICE_TOOLS_OPENAI_KEY", "OPENAI_API_KEY"],
        )
        .ok_or_else(|| {
            "Neither tts.openai.api_key in config nor VOICE_TOOLS_OPENAI_KEY/OPENAI_API_KEY is set"
                .to_owned()
        })?;
        let base_url = media::endpoint_override(
            profile,
            &config.openai.base_url,
            &["TTS_OPENAI_BASE_URL", "OPENAI_BASE_URL"],
            DEFAULT_OPENAI_BASE_URL,
        );
        (base_url, api_key, false)
    };
    let model = config.openai.model.trim();
    let mut model = if model.is_empty() {
        DEFAULT_OPENAI_TTS_MODEL.to_owned()
    } else {
        model.to_owned()
    };
    if managed
        && config.openai.base_url.trim().is_empty()
        && !MANAGED_OPENAI_TTS_MODELS.contains(&model.as_str())
    {
        model = DEFAULT_OPENAI_TTS_MODEL.to_owned();
    }
    let voice = config.openai.voice.trim();
    let voice = if voice.is_empty() {
        DEFAULT_OPENAI_TTS_VOICE
    } else {
        voice
    };
    let mut body = serde_json::Map::new();
    body.insert("model".to_owned(), json!(model));
    body.insert("voice".to_owned(), json!(voice));
    body.insert("input".to_owned(), json!(text));
    body.insert("response_format".to_owned(), json!("pcm"));
    if !config.openai.language.trim().is_empty() {
        body.insert("lang_code".to_owned(), json!(config.openai.language.trim()));
    }
    if !config.openai.consent_attestation.trim().is_empty() {
        body.insert(
            "consent_attestation".to_owned(),
            json!(config.openai.consent_attestation.trim()),
        );
    }
    let mut headers = json_headers(&[("Content-Type", "application/json")]);
    headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
    Ok(HttpStreamingRequest {
        url: openai_streaming_url(&base_url),
        headers,
        body: Value::Object(body),
    })
}

pub fn gemini_streaming_request(
    profile: &Path,
    config: &TtsConfig,
    text: &str,
) -> Option<HttpStreamingRequest> {
    let api_key = media::resolve_secret(profile, "", "", &["GEMINI_API_KEY", "GOOGLE_API_KEY"])?;
    let base_url = media::endpoint_override(
        profile,
        &config.gemini.base_url,
        &["GEMINI_BASE_URL"],
        DEFAULT_GEMINI_TTS_BASE_URL,
    );
    let model = config.gemini.model.trim();
    let model = if model.is_empty() {
        DEFAULT_GEMINI_TTS_MODEL
    } else {
        model
    };
    let voice = config.gemini.voice_id.trim();
    let voice = if voice.is_empty() {
        DEFAULT_GEMINI_TTS_VOICE
    } else {
        voice
    };
    let body = json!({
        "contents": [{"parts": [{"text": text}]}],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {
                "voiceConfig": {"prebuiltVoiceConfig": {"voiceName": voice}}
            }
        }
    });
    let mut headers = json_headers(&[("Content-Type", "application/json")]);
    headers.insert("x-goog-api-key".to_owned(), api_key);
    Some(HttpStreamingRequest {
        url: gemini_streaming_url(&base_url, model),
        headers,
        body,
    })
}

pub fn elevenlabs_streaming_request(
    profile: &Path,
    config: &TtsConfig,
    text: &str,
) -> Option<HttpStreamingRequest> {
    let api_key = media::resolve_secret(profile, "", "", &["ELEVENLABS_API_KEY"])?;
    let base_url = media::endpoint_override(
        profile,
        &config.elevenlabs.base_url,
        &["ELEVENLABS_BASE_URL"],
        DEFAULT_ELEVENLABS_BASE_URL,
    );
    let voice = config.elevenlabs.voice_id.trim();
    let voice = if voice.is_empty() {
        DEFAULT_ELEVENLABS_VOICE_ID
    } else {
        voice
    };
    let model = if !config.elevenlabs.streaming_model_id.trim().is_empty() {
        config.elevenlabs.streaming_model_id.trim()
    } else if !config.elevenlabs.model_id.trim().is_empty() {
        config.elevenlabs.model_id.trim()
    } else {
        DEFAULT_ELEVENLABS_STREAMING_MODEL_ID
    };
    let mut headers = json_headers(&[("Content-Type", "application/json")]);
    headers.insert("xi-api-key".to_owned(), api_key);
    Some(HttpStreamingRequest {
        url: elevenlabs_streaming_url(&base_url, voice),
        headers,
        body: json!({"text": text, "model_id": model}),
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct XaiStreamingSpec {
    pub url: String,
    pub headers: BTreeMap<String, String>,
    pub sample_rate: u32,
}

pub fn xai_streaming_spec(profile: &Path, config: &TtsConfig) -> Option<XaiStreamingSpec> {
    let api_key = media::profile_env(profile, "XAI_API_KEY")?;
    let voice = config.xai.voice_id.trim();
    let voice = if voice.is_empty() {
        DEFAULT_XAI_TTS_VOICE
    } else {
        voice
    };
    let language = config.xai.language.trim();
    let language = if language.is_empty() {
        DEFAULT_XAI_TTS_LANGUAGE
    } else {
        language
    };
    let base = if config.xai.streaming_url.trim().is_empty() {
        DEFAULT_XAI_STREAMING_URL
    } else {
        config.xai.streaming_url.trim()
    };
    let url = xai_streaming_url(base, voice, language, DEFAULT_XAI_SAMPLE_RATE)?;
    let mut headers = BTreeMap::new();
    headers.insert("Authorization".to_owned(), format!("Bearer {api_key}"));
    Some(XaiStreamingSpec {
        url,
        headers,
        sample_rate: DEFAULT_XAI_SAMPLE_RATE,
    })
}

/// Decode base64 PCM chunks from Gemini `streamGenerateContent?alt=sse` response lines.
pub fn parse_gemini_sse_chunks(body: &[u8]) -> Vec<Vec<u8>> {
    let text = String::from_utf8_lossy(body);
    let mut chunks = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        let Some(payload) = line.strip_prefix("data: ") else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        let Some(parts) = value
            .pointer("/candidates/0/content/parts")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for part in parts {
            let inline = part.get("inlineData").or_else(|| part.get("inline_data"));
            let Some(b64) = inline
                .and_then(|data| data.get("data"))
                .and_then(Value::as_str)
                .filter(|data| !data.is_empty())
            else {
                continue;
            };
            let Ok(bytes) = BASE64.decode(b64) else {
                continue;
            };
            chunks.push(bytes);
        }
    }
    chunks
}

/// One sentence's streamed PCM chunks plus the final sample rate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamedAudio {
    pub provider: String,
    pub sample_rate: u32,
    pub channels: u16,
    pub chunks: Vec<Vec<u8>>,
}

impl StreamedAudio {
    pub fn bytes(&self) -> Vec<u8> {
        let total: usize = self.chunks.iter().map(Vec::len).sum();
        let mut out = Vec::with_capacity(total);
        for chunk in &self.chunks {
            out.extend_from_slice(chunk);
        }
        out
    }
}

fn http_error(label: &str, response: &HttpStreamingResponse) -> String {
    let bytes: Vec<u8> = response
        .chunks
        .iter()
        .flat_map(|chunk| chunk.iter().copied())
        .collect();
    format!(
        "{label} failed (HTTP {}): {}",
        response.status,
        media::error_detail(&bytes)
    )
}

pub async fn stream_openai_sentence(
    profile: &Path,
    config: &TtsConfig,
    text: &str,
    http: &dyn StreamingTtsHttp,
) -> Result<StreamedAudio, String> {
    stream_openai_sentence_with_gateway(
        profile,
        config,
        text,
        http,
        &media_providers::EnvManagedGateway,
    )
    .await
}

pub async fn stream_openai_sentence_with_gateway(
    profile: &Path,
    config: &TtsConfig,
    text: &str,
    http: &dyn StreamingTtsHttp,
    gateway: &dyn media_providers::ManagedGateway,
) -> Result<StreamedAudio, String> {
    let request = openai_streaming_request_with_gateway(profile, config, text, gateway)?;
    let response = http.post(&request).await?;
    if !(200..300).contains(&response.status) {
        return Err(http_error("OpenAI streaming TTS", &response));
    }
    let mut sample_rate = openai_initial_sample_rate(config);
    if let Some(reported) = sample_rate_from_header_map(&response.headers) {
        sample_rate = reported;
    }
    Ok(StreamedAudio {
        provider: "openai".to_owned(),
        sample_rate,
        channels: 1,
        chunks: cap_stream_chunks(response.chunks, STREAM_SENTENCE_BYTE_CAP),
    })
}

pub async fn stream_gemini_sentence(
    profile: &Path,
    config: &TtsConfig,
    text: &str,
    http: &dyn StreamingTtsHttp,
) -> Result<StreamedAudio, String> {
    let request = gemini_streaming_request(profile, config, text)
        .ok_or_else(|| "GEMINI_API_KEY not set".to_owned())?;
    let response = http.post(&request).await?;
    if !(200..300).contains(&response.status) {
        return Err(http_error("Gemini streaming TTS", &response));
    }
    let body: Vec<u8> = response
        .chunks
        .iter()
        .flat_map(|chunk| chunk.iter().copied())
        .collect();
    let chunks = parse_gemini_sse_chunks(&body);
    Ok(StreamedAudio {
        provider: "gemini".to_owned(),
        sample_rate: DEFAULT_STREAMING_SAMPLE_RATE,
        channels: 1,
        chunks: cap_stream_chunks(chunks, STREAM_SENTENCE_BYTE_CAP),
    })
}

pub async fn stream_elevenlabs_sentence(
    profile: &Path,
    config: &TtsConfig,
    text: &str,
    http: &dyn StreamingTtsHttp,
) -> Result<StreamedAudio, String> {
    let request = elevenlabs_streaming_request(profile, config, text)
        .ok_or_else(|| "ELEVENLABS_API_KEY not set".to_owned())?;
    let response = http.post(&request).await?;
    if !(200..300).contains(&response.status) {
        return Err(http_error("ElevenLabs streaming TTS", &response));
    }
    Ok(StreamedAudio {
        provider: "elevenlabs".to_owned(),
        sample_rate: DEFAULT_STREAMING_SAMPLE_RATE,
        channels: 1,
        chunks: cap_stream_chunks(response.chunks, STREAM_SENTENCE_BYTE_CAP),
    })
}

fn xai_error_detail(envelope: &Value) -> String {
    for key in ["message", "error"] {
        if let Some(value) = envelope.get(key) {
            if let Some(text) = value.as_str() {
                if !text.trim().is_empty() {
                    return text.to_owned();
                }
            } else if !value.is_null() {
                return value.to_string();
            }
        }
    }
    envelope.to_string()
}

async fn stream_xai_with_cap(
    profile: &Path,
    config: &TtsConfig,
    text: &str,
    connector: &dyn StreamingTtsWebSocketConnector,
    cap: usize,
) -> Result<StreamedAudio, String> {
    let spec = xai_streaming_spec(profile, config)
        .ok_or_else(|| "No xAI credentials for streaming TTS".to_owned())?;
    let mut socket = connector.connect(&spec.url, &spec.headers)?;
    socket.send_text(&json!({"type": "text.delta", "delta": text}).to_string())?;
    socket.send_text(&json!({"type": "text.done"}).to_string())?;
    let mut chunks: Vec<Vec<u8>> = Vec::new();
    let mut total = 0usize;
    let mut empty_polls = 0usize;
    loop {
        match socket.recv() {
            StreamingRecv::Frame(StreamingFrame::Text(message)) => {
                let Ok(envelope) = serde_json::from_str::<Value>(&message) else {
                    continue;
                };
                match envelope.get("type").and_then(Value::as_str).unwrap_or("") {
                    "audio.delta" => {
                        let Some(b64) = envelope
                            .get("delta")
                            .and_then(Value::as_str)
                            .filter(|value| !value.is_empty())
                        else {
                            continue;
                        };
                        let pcm = BASE64
                            .decode(b64)
                            .map_err(|error| format!("xAI streaming TTS error: {error}"))?;
                        total = total.saturating_add(pcm.len());
                        if total > cap {
                            return Ok(StreamedAudio {
                                provider: "xai".to_owned(),
                                sample_rate: spec.sample_rate,
                                channels: 1,
                                chunks,
                            });
                        }
                        chunks.push(pcm);
                    }
                    "audio.done" => break,
                    "error" => {
                        return Err(format!(
                            "xAI streaming TTS error: {}",
                            xai_error_detail(&envelope)
                        ));
                    }
                    _ => {}
                }
            }
            StreamingRecv::Frame(StreamingFrame::Binary(_)) => {}
            StreamingRecv::Closed => break,
            StreamingRecv::Error(message) => {
                return Err(format!("xAI WS closed mid-stream: {message}"));
            }
            StreamingRecv::Empty => {
                empty_polls += 1;
                if empty_polls > MAX_EMPTY_XAI_RECV_POLLS {
                    return Err("xAI streaming TTS: no audio for 60s".to_owned());
                }
            }
        }
    }
    Ok(StreamedAudio {
        provider: "xai".to_owned(),
        sample_rate: spec.sample_rate,
        channels: 1,
        chunks,
    })
}

pub async fn stream_xai_sentence(
    profile: &Path,
    config: &TtsConfig,
    text: &str,
    connector: &dyn StreamingTtsWebSocketConnector,
) -> Result<StreamedAudio, String> {
    stream_xai_with_cap(profile, config, text, connector, STREAM_SENTENCE_BYTE_CAP).await
}

/// A plugin `TtsProvider` that opted into raw PCM streaming (`streams_pcm` +
/// `stream_sample_rate`, upstream `speech/synthesis/plugins.py::_plugin_pcm_streaming_provider`).
#[derive(Clone)]
pub struct PluginPcmStreamer {
    pub provider: Arc<dyn TtsProvider>,
    pub sample_rate: u32,
}

fn streaming_requested_name(config: &TtsConfig, preferred: Option<&str>) -> String {
    let pinned = config.streaming.provider.trim().to_ascii_lowercase();
    if pinned == "auto" {
        configured_provider(config)
    } else if !pinned.is_empty() {
        pinned
    } else if let Some(preferred) = preferred.map(str::trim).filter(|value| !value.is_empty()) {
        preferred.to_ascii_lowercase()
    } else {
        configured_provider(config)
    }
}

/// Normalized provider name when a plugin may service it, else `None`: built-in names never
/// reach the registry and a same-named `type: command` provider wins (config is more local).
fn plugin_route_key(provider: &str, config: &TtsConfig) -> Option<String> {
    let key = provider.trim().to_ascii_lowercase();
    if key.is_empty()
        || media_providers::BUILTIN_TTS_PROVIDERS.contains(&key.as_str())
        || key == media_providers::NOUS_MANAGED_PROVIDER
    {
        return None;
    }
    if config
        .providers
        .get(&key)
        .is_some_and(|entry| entry.is_command())
    {
        return None;
    }
    Some(key)
}

/// Resolve a plugin PCM streaming provider for the configured/pinned/preferred provider name.
/// Returns `None` when the name is a built-in/command provider, the plugin is unavailable, it did
/// not opt into `streams_pcm`, or its sample rate is missing/invalid (< 1 Hz) so callers fall back
/// to per-sentence `synthesize` with the user's chosen voice.
pub fn resolve_plugin_streaming_provider(
    config: &TtsConfig,
    preferred: Option<&str>,
    registry: &MediaProviderRegistry,
) -> Option<PluginPcmStreamer> {
    let name = streaming_requested_name(config, preferred);
    let key = plugin_route_key(&name, config)?;
    let provider = registry.tts(&key)?;
    if !provider.is_available() || !provider.streams_pcm() {
        return None;
    }
    let sample_rate = provider.stream_sample_rate().filter(|rate| *rate >= 1)?;
    Some(PluginPcmStreamer {
        provider,
        sample_rate,
    })
}

/// Stream one sentence from a plugin PCM provider, applying the shared per-sentence byte cap.
pub async fn stream_plugin_sentence(
    config: &TtsConfig,
    streamer: &PluginPcmStreamer,
    text: &str,
) -> Result<StreamedAudio, String> {
    let chunks = streamer
        .provider
        .stream_pcm(TtsRequest {
            text: text.to_owned(),
            output_path: std::path::PathBuf::new(),
            voice: None,
            model: None,
            speed: Some(config.speed),
            format: "pcm".to_owned(),
            instructions: None,
        })
        .await?;
    Ok(StreamedAudio {
        provider: streamer.provider.name().trim().to_ascii_lowercase(),
        sample_rate: streamer.sample_rate,
        channels: 1,
        chunks: cap_stream_chunks(chunks, STREAM_SENTENCE_BYTE_CAP),
    })
}

/// Resolve a plugin PCM streamer for `config` using the registry (no-op when no matching plugin).
#[allow(clippy::too_many_arguments)]
pub async fn stream_sentence_with_registry(
    profile: &Path,
    config: &TtsConfig,
    preferred: Option<&str>,
    text: &str,
    http: &dyn StreamingTtsHttp,
    websocket: &dyn StreamingTtsWebSocketConnector,
    gateway: &dyn media_providers::ManagedGateway,
    registry: &MediaProviderRegistry,
) -> Result<Option<StreamedAudio>, String> {
    if let Some(audio) =
        stream_sentence_with_gateway(profile, config, preferred, text, http, websocket, gateway)
            .await?
    {
        return Ok(Some(audio));
    }
    let Some(streamer) = resolve_plugin_streaming_provider(config, preferred, registry) else {
        return Ok(None);
    };
    Ok(Some(stream_plugin_sentence(config, &streamer, text).await?))
}

/// Resolve the active streaming provider and synthesize one sentence through its wire.
/// Returns `Ok(None)` when no streamer matches (caller keeps the sync per-sentence path).
pub async fn stream_sentence(
    profile: &Path,
    config: &TtsConfig,
    preferred: Option<&str>,
    text: &str,
    http: &dyn StreamingTtsHttp,
    websocket: &dyn StreamingTtsWebSocketConnector,
) -> Result<Option<StreamedAudio>, String> {
    stream_sentence_with_gateway(
        profile,
        config,
        preferred,
        text,
        http,
        websocket,
        &media_providers::EnvManagedGateway,
    )
    .await
}

/// Resolve the active streaming provider and synthesize one sentence through its wire using an
/// injectable managed gateway. Returns `Ok(None)` when no streamer matches (caller keeps the
/// sync per-sentence path).
pub async fn stream_sentence_with_gateway(
    profile: &Path,
    config: &TtsConfig,
    preferred: Option<&str>,
    text: &str,
    http: &dyn StreamingTtsHttp,
    websocket: &dyn StreamingTtsWebSocketConnector,
    gateway: &dyn media_providers::ManagedGateway,
) -> Result<Option<StreamedAudio>, String> {
    let Some(provider) =
        resolve_streaming_provider_with_gateway(profile, config, preferred, gateway)
    else {
        return Ok(None);
    };
    let audio = match provider {
        StreamingTtsProvider::OpenAi { .. } => {
            stream_openai_sentence_with_gateway(profile, config, text, http, gateway).await?
        }
        StreamingTtsProvider::Gemini { .. } => {
            stream_gemini_sentence(profile, config, text, http).await?
        }
        StreamingTtsProvider::ElevenLabs { .. } => {
            stream_elevenlabs_sentence(profile, config, text, http).await?
        }
        StreamingTtsProvider::Xai { .. } => {
            stream_xai_sentence(profile, config, text, websocket).await?
        }
    };
    Ok(Some(audio))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use tempfile::TempDir;

    struct FakeHttp {
        requests: Mutex<Vec<HttpStreamingRequest>>,
        response: Mutex<Result<HttpStreamingResponse, String>>,
    }

    impl FakeHttp {
        fn responding(response: HttpStreamingResponse) -> Self {
            Self {
                requests: Mutex::new(Vec::new()),
                response: Mutex::new(Ok(response)),
            }
        }
    }

    #[async_trait]
    impl StreamingTtsHttp for FakeHttp {
        async fn post(
            &self,
            request: &HttpStreamingRequest,
        ) -> Result<HttpStreamingResponse, String> {
            self.requests.lock().unwrap().push(request.clone());
            self.response.lock().unwrap().clone()
        }
    }

    struct FakeSocket {
        sent: Arc<Mutex<Vec<String>>>,
        inbox: Arc<Mutex<VecDeque<StreamingRecv>>>,
    }

    impl StreamingTtsWebSocket for FakeSocket {
        fn send_text(&mut self, message: &str) -> Result<(), String> {
            self.sent.lock().unwrap().push(message.to_owned());
            Ok(())
        }

        fn recv(&mut self) -> StreamingRecv {
            self.inbox
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(StreamingRecv::Closed)
        }
    }

    type ConnectorSeen = Arc<Mutex<Vec<(String, BTreeMap<String, String>)>>>;

    struct FakeConnector {
        seen: ConnectorSeen,
        inbox: Arc<Mutex<VecDeque<StreamingRecv>>>,
        sent: Arc<Mutex<Vec<String>>>,
    }

    impl FakeConnector {
        fn new(frames: Vec<StreamingRecv>) -> Self {
            Self {
                seen: Arc::new(Mutex::new(Vec::new())),
                inbox: Arc::new(Mutex::new(frames.into())),
                sent: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    impl StreamingTtsWebSocketConnector for FakeConnector {
        fn connect(
            &self,
            url: &str,
            headers: &BTreeMap<String, String>,
        ) -> Result<Box<dyn StreamingTtsWebSocket>, String> {
            self.seen
                .lock()
                .unwrap()
                .push((url.to_owned(), headers.clone()));
            Ok(Box::new(FakeSocket {
                sent: Arc::clone(&self.sent),
                inbox: Arc::clone(&self.inbox),
            }))
        }
    }

    fn profile_with_env(env: &str) -> TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), env).unwrap();
        dir
    }

    fn text_frame(value: Value) -> StreamingRecv {
        StreamingRecv::Frame(StreamingFrame::Text(value.to_string()))
    }

    #[test]
    fn sentence_chunker_cuts_boundaries_strips_think_and_honours_min_len() {
        let mut chunker = SentenceChunker::default();
        assert!(chunker.feed("This is the first full").is_empty());
        assert_eq!(
            chunker.feed(" sentence of it all. And"),
            vec!["This is the first full sentence of it all. "]
        );
        assert_eq!(chunker.flush(), vec!["And"]);

        let mut chunker = SentenceChunker::default();
        assert!(chunker.feed("<think>secret reason").is_empty());
        assert_eq!(
            chunker.feed("ing</think>The actual spoken answer. "),
            vec!["The actual spoken answer. "]
        );

        let mut chunker = SentenceChunker::default();
        assert_eq!(
            chunker.feed("A paragraph without punctuation\n\nnext one"),
            vec!["A paragraph without punctuation\n\n"]
        );

        let mut chunker = SentenceChunker::new(6);
        assert_eq!(
            chunker.feed("记得，叫团团. 然后我们再说第二句话，这一句要长一些才行."),
            vec!["记得，叫团团. "]
        );
        let mut config = TtsConfig::default();
        config.streaming.min_len = 6;
        assert_eq!(SentenceChunker::from_config(&config).min_len, 6);
        config.streaming.min_len = 0;
        assert_eq!(SentenceChunker::from_config(&config).min_len, 1);
    }

    #[test]
    fn sentence_chunker_flush_drops_unterminated_think_tail() {
        for tag in ["<think>", "<thinking>", "<THINK>", "<reasoning>"] {
            let mut chunker = SentenceChunker::default();
            assert!(
                chunker
                    .feed(&format!("The spoken part. {tag}half-formed reas"))
                    .is_empty()
            );
            assert_eq!(chunker.flush(), vec!["The spoken part."]);
        }
    }

    #[test]
    fn interruption_latch_is_one_shot_and_expires() {
        let latch = SpeechInterruptionLatch::default();
        let at = Instant::now();
        latch.mark_at(at);
        assert!(latch.take_at(at));
        assert!(!latch.take_at(at));
        latch.mark_at(at);
        assert!(!latch.take_at(at + Duration::from_secs(INTERRUPT_TTL_SECONDS + 1)));
        assert!(!latch.take_at(at + Duration::from_secs(INTERRUPT_TTL_SECONDS + 1)));
    }

    #[test]
    fn stream_cap_truncates_runaway_upstream() {
        let chunks = vec![vec![0u8; 64], vec![0u8; 64], vec![0u8; 64]];
        let capped = cap_stream_chunks(chunks, 100);
        assert_eq!(capped, vec![vec![0u8; 64]]);
        assert!(capped.iter().map(Vec::len).sum::<usize>() <= 100);
    }

    #[test]
    fn sample_rate_parsing_matches_upstream_matrix() {
        assert_eq!(sample_rate_from_headers(None, Some("audio/pcm")), None);
        assert_eq!(
            sample_rate_from_headers(None, Some("audio/L16; rate=16000")),
            Some(16_000)
        );
        assert_eq!(
            sample_rate_from_headers(Some("44100"), Some("audio/pcm")),
            Some(44_100)
        );
        assert_eq!(
            sample_rate_from_headers(Some("bogus"), Some("audio/L16; rate=16000")),
            None
        );
        assert_eq!(parse_pcm_sample_rate(" 22050 "), Some(22_050));
        assert_eq!(parse_pcm_sample_rate("0"), None);
        let mut headers = BTreeMap::new();
        headers.insert("X-Audio-Sample-Rate".to_owned(), "44100".to_owned());
        assert_eq!(sample_rate_from_header_map(&headers), Some(44_100));
    }

    #[test]
    fn provider_resolution_never_swaps_and_respects_auto_priority_and_managed() {
        let all = profile_with_env(
            "ELEVENLABS_API_KEY=e\nOPENAI_API_KEY=o\nXAI_API_KEY=x\nGEMINI_API_KEY=g\n",
        );
        let mut config = TtsConfig::default();
        config.streaming.provider = "auto".to_owned();
        assert_eq!(
            resolve_streaming_provider(all.path(), &config, None)
                .unwrap()
                .name(),
            "elevenlabs"
        );
        config.streaming.provider = "openai".to_owned();
        assert_eq!(
            resolve_streaming_provider(all.path(), &config, None)
                .unwrap()
                .name(),
            "openai"
        );
        config.streaming.provider = "gemini".to_owned();
        assert_eq!(
            resolve_streaming_provider(all.path(), &config, None)
                .unwrap()
                .name(),
            "gemini"
        );
        config.streaming.provider = "xai".to_owned();
        assert_eq!(
            resolve_streaming_provider(all.path(), &config, None)
                .unwrap()
                .name(),
            "xai"
        );
        config.streaming.provider = "elevenlabs".to_owned();
        config.provider = "edge".to_owned();
        assert_eq!(
            resolve_streaming_provider(all.path(), &config, None)
                .unwrap()
                .name(),
            "elevenlabs"
        );
        config.streaming.provider.clear();
        assert!(resolve_streaming_provider(all.path(), &config, None).is_none());

        config.provider = "openai".to_owned();
        assert_eq!(
            resolve_streaming_provider(all.path(), &config, None)
                .unwrap()
                .name(),
            "openai"
        );
        config.provider = "nous".to_owned();
        assert!(resolve_streaming_provider(all.path(), &config, None).is_none());

        let none = profile_with_env("");
        config.provider = "openai".to_owned();
        config.openai.api_key.clear();
        assert!(resolve_streaming_provider(none.path(), &config, None).is_none());
    }

    #[tokio::test]
    async fn openai_streaming_request_body_headers_and_reported_rate() {
        let dir = profile_with_env("OPENAI_API_KEY=env-key\n");
        let mut config = TtsConfig::default();
        config.provider = "openai".to_owned();
        config.openai.base_url = "http://127.0.0.1:9/v1".to_owned();
        config.openai.consent_attestation = "I have consent".to_owned();
        config.openai.language = "pt-BR".to_owned();
        config.openai.pcm_sample_rate = 22_050;
        config.openai.api_key = "cfg-key".to_owned();

        let mut headers = BTreeMap::new();
        headers.insert("X-Audio-Sample-Rate".to_owned(), "44100".to_owned());
        let fake = FakeHttp::responding(HttpStreamingResponse {
            status: 200,
            headers,
            chunks: vec![vec![1, 0], vec![2, 0]],
        });
        let audio = stream_openai_sentence(dir.path(), &config, "Streaming test.", &fake)
            .await
            .unwrap();
        assert_eq!(audio.provider, "openai");
        assert_eq!(audio.sample_rate, 44_100);
        assert_eq!(audio.channels, 1);
        assert_eq!(audio.chunks, vec![vec![1, 0], vec![2, 0]]);
        assert_eq!(audio.bytes(), vec![1, 0, 2, 0]);

        let requests = fake.requests.lock().unwrap();
        let request = &requests[0];
        assert_eq!(request.url, "http://127.0.0.1:9/v1/audio/speech");
        assert_eq!(request.headers["Authorization"], "Bearer cfg-key");
        assert_eq!(request.body["model"], "gpt-4o-mini-tts");
        assert_eq!(request.body["voice"], "alloy");
        assert_eq!(request.body["input"], "Streaming test.");
        assert_eq!(request.body["response_format"], "pcm");
        assert_eq!(request.body["consent_attestation"], "I have consent");
        assert_eq!(request.body["lang_code"], "pt-BR");

        // Unset consent/language fields are omitted so strict servers see an unchanged body.
        config.openai.consent_attestation.clear();
        config.openai.language.clear();
        let request = openai_streaming_request(dir.path(), &config, "hi").unwrap();
        assert!(request.body.get("consent_attestation").is_none());
        assert!(request.body.get("lang_code").is_none());
    }

    #[tokio::test]
    async fn gemini_streaming_request_parses_sse_chunks_across_response_chunks() {
        let dir = profile_with_env("GEMINI_API_KEY=g-key\n");
        let mut config = TtsConfig::default();
        config.provider = "gemini".to_owned();
        config.gemini.base_url = "http://127.0.0.1:9".to_owned();
        let pcm1 = vec![1u8, 0, 1, 0];
        let pcm2 = vec![2u8, 0, 2, 0];
        let event1 = format!(
            "data: {}\n",
            json!({"candidates": [{"content": {"parts": [{"inlineData": {"data": BASE64.encode(&pcm1)}}]}}]})
        );
        let event2 = format!(
            "data: {}\n",
            json!({"candidates": [{"content": {"parts": [{"inline_data": {"data": BASE64.encode(&pcm2)}}]}}]})
        );
        let body = format!("{event1}\n: heartbeat\ndata: not-json\n{event2}");
        let split = body.len() / 2;
        let fake = FakeHttp::responding(HttpStreamingResponse {
            status: 200,
            headers: BTreeMap::new(),
            chunks: vec![
                body.as_bytes()[..split].to_vec(),
                body.as_bytes()[split..].to_vec(),
            ],
        });
        let audio = stream_gemini_sentence(dir.path(), &config, "Hello there.", &fake)
            .await
            .unwrap();
        assert_eq!(audio.provider, "gemini");
        assert_eq!(audio.sample_rate, 24_000);
        assert_eq!(audio.chunks, vec![pcm1, pcm2]);
        let requests = fake.requests.lock().unwrap();
        let request = &requests[0];
        assert!(
            request.url.ends_with(
                "/v1beta/models/gemini-2.5-flash-preview-tts:streamGenerateContent?alt=sse"
            ),
            "{}",
            request.url
        );
        assert!(!request.url.contains("key="));
        assert_eq!(request.headers["x-goog-api-key"], "g-key");
        assert_eq!(
            request.body["contents"][0]["parts"][0]["text"],
            "Hello there."
        );
        assert_eq!(
            request.body["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]
                ["voiceName"],
            "Kore"
        );
    }

    #[tokio::test]
    async fn elevenlabs_streaming_request_uses_pcm_rate_model_fallback_and_key() {
        let dir = profile_with_env("ELEVENLABS_API_KEY=el-key\n");
        let mut config = TtsConfig::default();
        config.provider = "elevenlabs".to_owned();
        config.elevenlabs.base_url = "http://127.0.0.1:9".to_owned();
        config.elevenlabs.voice_id = "voice-a".to_owned();
        config.elevenlabs.streaming_model_id.clear();
        config.elevenlabs.model_id = "eleven_multilingual_v2".to_owned();
        let fake = FakeHttp::responding(HttpStreamingResponse {
            status: 200,
            headers: BTreeMap::new(),
            chunks: vec![vec![9, 0]],
        });
        let audio = stream_elevenlabs_sentence(dir.path(), &config, "Stream me.", &fake)
            .await
            .unwrap();
        assert_eq!(audio.provider, "elevenlabs");
        assert_eq!(audio.chunks, vec![vec![9, 0]]);
        let requests = fake.requests.lock().unwrap();
        let request = &requests[0];
        assert_eq!(
            request.url,
            "http://127.0.0.1:9/v1/text-to-speech/voice-a?output_format=pcm_24000"
        );
        assert_eq!(request.headers["xi-api-key"], "el-key");
        assert_eq!(request.body["text"], "Stream me.");
        assert_eq!(request.body["model_id"], "eleven_multilingual_v2");

        config.elevenlabs.streaming_model_id = "eleven_flash_v2_5".to_owned();
        let request = elevenlabs_streaming_request(dir.path(), &config, "x").unwrap();
        assert_eq!(request.body["model_id"], "eleven_flash_v2_5");
    }

    #[tokio::test]
    async fn xai_stream_ws_protocol_errors_cap_and_clean_close() {
        let dir = profile_with_env("XAI_API_KEY=xai-key\n");
        let mut config = TtsConfig::default();
        config.provider = "xai".to_owned();
        config.xai.voice_id = "test-voice".to_owned();
        config.xai.language = "test-language".to_owned();
        config.xai.streaming_url = "http://127.0.0.1:9/tts".to_owned();
        let pcm = vec![1u8, 0];
        let connector = FakeConnector::new(vec![
            StreamingRecv::Empty,
            text_frame(json!({"type": "audio.delta", "delta": BASE64.encode(&pcm)})),
            StreamingRecv::Frame(StreamingFrame::Binary(vec![0, 0])),
            text_frame(json!({"type": "audio.done"})),
        ]);
        let audio = stream_xai_sentence(dir.path(), &config, "A sentence.", &connector)
            .await
            .unwrap();
        assert_eq!(audio.provider, "xai");
        assert_eq!(audio.sample_rate, 24_000);
        assert_eq!(audio.chunks, vec![pcm.clone()]);
        {
            let seen = connector.seen.lock().unwrap();
            let (url, headers) = &seen[0];
            assert!(url.starts_with("ws://127.0.0.1:9/tts?"));
            assert!(url.contains("voice=test-voice"), "{url}");
            assert!(url.contains("language=test-language"), "{url}");
            assert!(url.contains("codec=pcm"), "{url}");
            assert!(url.contains("sample_rate=24000"), "{url}");
            assert_eq!(headers["Authorization"], "Bearer xai-key");
        }
        {
            let sent = connector.sent.lock().unwrap();
            assert_eq!(sent.len(), 2);
            let first: Value = serde_json::from_str(&sent[0]).unwrap();
            assert_eq!(first, json!({"type": "text.delta", "delta": "A sentence."}));
            assert_eq!(
                serde_json::from_str::<Value>(&sent[1]).unwrap(),
                json!({"type": "text.done"})
            );
        }

        // Error envelope surfaces upstream detail.
        let connector = FakeConnector::new(vec![text_frame(
            json!({"type": "error", "message": "example failure"}),
        )]);
        let error = stream_xai_sentence(dir.path(), &config, "hi", &connector)
            .await
            .unwrap_err();
        assert!(error.contains("example failure"), "{error}");

        // Clean close without audio.done returns what arrived; mid-stream error maps.
        let connector = FakeConnector::new(vec![
            text_frame(json!({"type": "audio.delta", "delta": BASE64.encode(&pcm)})),
            StreamingRecv::Closed,
        ]);
        assert_eq!(
            stream_xai_sentence(dir.path(), &config, "hi", &connector)
                .await
                .unwrap()
                .chunks,
            vec![pcm.clone()]
        );
        let connector = FakeConnector::new(vec![StreamingRecv::Error("closed".to_owned())]);
        assert!(
            stream_xai_sentence(dir.path(), &config, "hi", &connector)
                .await
                .unwrap_err()
                .contains("xAI WS closed mid-stream")
        );

        // Per-sentence byte cap stops before a crossing chunk; max empty polls time out.
        let connector = FakeConnector::new(vec![
            text_frame(json!({"type": "audio.delta", "delta": BASE64.encode(vec![0u8; 64])})),
            text_frame(json!({"type": "audio.delta", "delta": BASE64.encode(vec![0u8; 64])})),
            text_frame(json!({"type": "audio.done"})),
        ]);
        let audio = stream_xai_with_cap(dir.path(), &config, "hi", &connector, 100)
            .await
            .unwrap();
        assert_eq!(audio.chunks.len(), 1);
        assert_eq!(audio.chunks[0].len(), 64);

        let connector = FakeConnector::new(vec![StreamingRecv::Empty; 10]);
        let mut config_no_key = config.clone();
        config_no_key.xai.streaming_url = "wss://api.x.ai/v1/tts".to_owned();
        let empty = profile_with_env("");
        let error = stream_xai_sentence(empty.path(), &config_no_key, "hi", &connector)
            .await
            .unwrap_err();
        assert!(error.contains("No xAI credentials"), "{error}");
    }

    #[tokio::test]
    async fn stream_sentence_dispatches_or_returns_none_without_swapping() {
        let dir = profile_with_env("OPENAI_API_KEY=o\n");
        let mut config = TtsConfig::default();
        config.provider = "edge".to_owned();
        let fake = FakeHttp::responding(HttpStreamingResponse {
            status: 200,
            headers: BTreeMap::new(),
            chunks: vec![vec![1, 0]],
        });
        let connector = FakeConnector::new(Vec::new());
        let none = stream_sentence(dir.path(), &config, None, "hi", &fake, &connector)
            .await
            .unwrap();
        assert!(none.is_none());
        assert!(fake.requests.lock().unwrap().is_empty());

        config.provider = "openai".to_owned();
        config.openai.base_url = "http://127.0.0.1:9/v1".to_owned();
        let audio = stream_sentence(dir.path(), &config, None, "hi", &fake, &connector)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(audio.provider, "openai");
        assert_eq!(fake.requests.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn http_error_status_returns_redacted_detail() {
        let dir = profile_with_env("OPENAI_API_KEY=o\n");
        let mut config = TtsConfig::default();
        config.provider = "openai".to_owned();
        config.openai.base_url = "http://127.0.0.1:9/v1".to_owned();
        let fake = FakeHttp::responding(HttpStreamingResponse {
            status: 500,
            headers: BTreeMap::new(),
            chunks: vec![br#"{"error":{"message":"synthesis exploded"}}"#.to_vec()],
        });
        let error = stream_openai_sentence(dir.path(), &config, "hi", &fake)
            .await
            .unwrap_err();
        assert!(error.contains("HTTP 500"), "{error}");
        assert!(error.contains("synthesis exploded"), "{error}");
    }

    struct FakeGateway {
        route: Option<media_providers::ManagedRoute>,
    }

    impl media_providers::ManagedGateway for FakeGateway {
        fn resolve(&self, vendor: &str, _profile: &Path) -> Option<media_providers::ManagedRoute> {
            (vendor == "openai-audio")
                .then(|| self.route.clone())
                .flatten()
        }
    }

    #[tokio::test]
    async fn managed_nous_streaming_tts_routes_through_gateway_and_coerces_model() {
        let dir = profile_with_env("OPENAI_API_KEY=direct-key\n");
        let mut config = TtsConfig::default();
        config.provider = "nous".to_owned();
        config.openai.model = "unsupported-managed-model".to_owned();
        config.openai.language = "en".to_owned();
        let gateway = FakeGateway {
            route: Some(media_providers::ManagedRoute {
                vendor: "openai-audio".to_owned(),
                gateway_origin: "http://gateway.test".to_owned(),
                user_token: "nous-token".to_owned(),
            }),
        };
        assert_eq!(
            resolve_streaming_provider_with_gateway(dir.path(), &config, None, &gateway)
                .unwrap()
                .name(),
            "openai"
        );
        assert!(streaming_available_with_gateway(
            dir.path(),
            &config,
            &gateway
        ));
        let fake = FakeHttp::responding(HttpStreamingResponse {
            status: 200,
            headers: BTreeMap::new(),
            chunks: vec![vec![3, 0]],
        });
        let audio = stream_openai_sentence_with_gateway(
            dir.path(),
            &config,
            "Managed sentence.",
            &fake,
            &gateway,
        )
        .await
        .unwrap();
        assert_eq!(audio.chunks, vec![vec![3, 0]]);
        {
            let requests = fake.requests.lock().unwrap();
            let request = &requests[0];
            assert_eq!(request.url, "http://gateway.test/v1/audio/speech");
            assert_eq!(request.headers["Authorization"], "Bearer nous-token");
            assert_eq!(request.body["model"], "gpt-4o-mini-tts");
            assert_eq!(request.body["input"], "Managed sentence.");
            assert_eq!(request.body["response_format"], "pcm");
            assert_eq!(request.body["lang_code"], "en");
        }

        // Explicit managed selections ignore direct keys when the gateway is unavailable.
        let missing = FakeGateway { route: None };
        let error = stream_openai_sentence_with_gateway(dir.path(), &config, "hi", &fake, &missing)
            .await
            .unwrap_err();
        assert!(error.contains("tts is configured to use nous"), "{error}");
        assert!(
            resolve_streaming_provider_with_gateway(dir.path(), &config, None, &missing).is_none()
        );

        // Env-backed gateway resolution drives the default public wrapper too.
        let env_dir = profile_with_env(
            "TOOL_GATEWAY_USER_TOKEN=env-token\nOPENAI_AUDIO_GATEWAY_URL=http://env-gateway.test\n",
        );
        let request = openai_streaming_request(env_dir.path(), &config, "env route").unwrap();
        assert_eq!(request.url, "http://env-gateway.test/v1/audio/speech");
        assert_eq!(request.headers["Authorization"], "Bearer env-token");
        assert_eq!(request.body["model"], "gpt-4o-mini-tts");
    }

    struct FakePluginTts {
        name: String,
        available: bool,
        streams_pcm: bool,
        sample_rate: Option<u32>,
        chunks: Vec<Vec<u8>>,
        seen: Mutex<Vec<TtsRequest>>,
    }

    #[async_trait]
    impl TtsProvider for FakePluginTts {
        fn name(&self) -> &str {
            &self.name
        }
        fn is_available(&self) -> bool {
            self.available
        }
        fn streams_pcm(&self) -> bool {
            self.streams_pcm
        }
        fn stream_sample_rate(&self) -> Option<u32> {
            self.sample_rate
        }
        async fn synthesize(&self, _request: TtsRequest) -> Result<String, String> {
            Err("sync path should not run".to_owned())
        }
        async fn stream_pcm(&self, request: TtsRequest) -> Result<Vec<Vec<u8>>, String> {
            self.seen.lock().unwrap().push(request);
            Ok(self.chunks.clone())
        }
    }

    fn plugin_tts(name: &str, sample_rate: Option<u32>) -> Arc<FakePluginTts> {
        Arc::new(FakePluginTts {
            name: name.to_owned(),
            available: true,
            streams_pcm: true,
            sample_rate,
            chunks: vec![vec![1, 0], vec![2, 0]],
            seen: Mutex::new(Vec::new()),
        })
    }

    #[tokio::test]
    async fn plugin_pcm_streaming_adapts_registry_provider_with_cap_and_fallback_rules() {
        let dir = profile_with_env("");
        let registry = MediaProviderRegistry::new();
        let plugin = plugin_tts("pluginvoice", Some(16_000));
        registry
            .register_tts_provider(Arc::clone(&plugin) as Arc<dyn TtsProvider>)
            .unwrap();

        let mut config = TtsConfig::default();
        config.provider = "pluginvoice".to_owned();
        let http = FakeHttp::responding(HttpStreamingResponse {
            status: 200,
            headers: BTreeMap::new(),
            chunks: vec![vec![9, 0]],
        });
        let connector = FakeConnector::new(Vec::new());
        let audio = stream_sentence_with_registry(
            dir.path(),
            &config,
            None,
            "Hello plugin.",
            &http,
            &connector,
            &media_providers::NoManagedGateway,
            &registry,
        )
        .await
        .unwrap()
        .expect("plugin streamer resolved");
        assert_eq!(audio.provider, "pluginvoice");
        assert_eq!(audio.sample_rate, 16_000);
        assert_eq!(audio.channels, 1);
        assert_eq!(audio.chunks, vec![vec![1, 0], vec![2, 0]]);
        assert!(http.requests.lock().unwrap().is_empty());
        {
            let seen = plugin.seen.lock().unwrap();
            assert_eq!(seen.len(), 1);
            assert_eq!(seen[0].text, "Hello plugin.");
            assert_eq!(seen[0].format, "pcm");
            assert_eq!(seen[0].speed, Some(1.0));
        }

        // A same-named command provider wins over the plugin (config is more local).
        let mut command_config = config.clone();
        command_config.providers.insert(
            "pluginvoice".to_owned(),
            hermes_config::media::CommandProviderConfig {
                command: "fake {text}".to_owned(),
                ..Default::default()
            },
        );
        assert!(resolve_plugin_streaming_provider(&command_config, None, &registry).is_none());

        // Invalid / missing sample rate or streams_pcm=false keeps per-sentence synthesis.
        for (streams_pcm, rate) in [(true, None), (true, Some(0)), (false, Some(16_000))] {
            let bad = Arc::new(FakePluginTts {
                name: "badplugin".to_owned(),
                available: true,
                streams_pcm,
                sample_rate: rate,
                chunks: vec![],
                seen: Mutex::new(Vec::new()),
            });
            let bad_registry = MediaProviderRegistry::new();
            bad_registry
                .register_tts_provider(bad as Arc<dyn TtsProvider>)
                .unwrap();
            let mut bad_config = TtsConfig::default();
            bad_config.provider = "badplugin".to_owned();
            assert!(resolve_plugin_streaming_provider(&bad_config, None, &bad_registry).is_none());
            let none = stream_sentence_with_registry(
                dir.path(),
                &bad_config,
                None,
                "hi",
                &http,
                &connector,
                &media_providers::NoManagedGateway,
                &bad_registry,
            )
            .await
            .unwrap();
            assert!(none.is_none());
        }

        // Per-sentence byte cap truncates runaway plugin streams.
        let big = Arc::new(FakePluginTts {
            name: "bigplugin".to_owned(),
            available: true,
            streams_pcm: true,
            sample_rate: Some(24_000),
            chunks: vec![vec![0; STREAM_SENTENCE_BYTE_CAP], vec![1; 4]],
            seen: Mutex::new(Vec::new()),
        });
        let big_registry = MediaProviderRegistry::new();
        big_registry
            .register_tts_provider(big as Arc<dyn TtsProvider>)
            .unwrap();
        let mut big_config = TtsConfig::default();
        big_config.provider = "bigplugin".to_owned();
        let audio = stream_plugin_sentence(
            &big_config,
            &resolve_plugin_streaming_provider(&big_config, None, &big_registry).unwrap(),
            "runaway",
        )
        .await
        .unwrap();
        assert_eq!(audio.chunks.len(), 1);
        assert_eq!(audio.chunks[0].len(), STREAM_SENTENCE_BYTE_CAP);
    }
}
