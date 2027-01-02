//! Deterministic seam tests for the dashboard audio runtime: bundled streaming TTS route with
//! managed gateway support, WAV/ffmpeg decode fallback, live STT session adaptation and the
//! client-direct voice-config managed/hallucination fields.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hermes_config::media::MediaConfig;
use hermes_tools::media_providers::EnvManagedGateway;
use hermes_tools::speech_streaming::{
    StreamingConnection, StreamingConnectionSpec, StreamingFrame, StreamingRecv,
};
use hermes_tools::speech_tts_streaming::{
    HttpStreamingRequest, HttpStreamingResponse, StreamingTtsHttp, StreamingTtsWebSocket,
    StreamingTtsWebSocketConnector,
};
use serde_json::json;

use super::{
    AudioRuntime, DefaultAudioRuntime, DefaultSpeakAudioDecoder, FfmpegSpeakDecodeRunner,
    SpeakAudioDecodeRunner, SpeakAudioDecoder, SpeakPcm, resolve_voice_config, stt_client_config,
    tts_client_config,
};
use hermes_tools::media_providers::{MediaProviderRegistry, TtsProvider, TtsRequest};

struct FakePcmPluginTts;

#[async_trait]
impl TtsProvider for FakePcmPluginTts {
    fn name(&self) -> &str {
        "plugintts"
    }
    fn streams_pcm(&self) -> bool {
        true
    }
    fn stream_sample_rate(&self) -> Option<u32> {
        Some(22_050)
    }
    async fn synthesize(&self, _request: TtsRequest) -> Result<String, String> {
        Err("sync path should not run".to_owned())
    }
    async fn stream_pcm(&self, request: TtsRequest) -> Result<Vec<Vec<u8>>, String> {
        assert_eq!(request.format, "pcm");
        Ok(vec![vec![4, 0], vec![5, 0]])
    }
}

struct RecordingHttp {
    requests: Mutex<Vec<HttpStreamingRequest>>,
    response: HttpStreamingResponse,
}

#[async_trait]
impl StreamingTtsHttp for RecordingHttp {
    async fn post(&self, request: &HttpStreamingRequest) -> Result<HttpStreamingResponse, String> {
        self.requests.lock().unwrap().push(request.clone());
        Ok(self.response.clone())
    }
}

struct RecordingConnector {
    specs: Mutex<Vec<StreamingConnectionSpec>>,
}

struct FakeConnection {
    sent_text: Arc<Mutex<Vec<String>>>,
    sent_binary: Arc<Mutex<Vec<Vec<u8>>>>,
    incoming: Arc<Mutex<VecDeque<StreamingRecv>>>,
}

impl StreamingConnection for FakeConnection {
    fn send_text(&mut self, message: &str) -> Result<(), String> {
        self.sent_text.lock().unwrap().push(message.to_owned());
        if message.contains("input_audio_buffer.commit") {
            self.incoming
                .lock()
                .unwrap()
                .push_back(StreamingRecv::Frame(StreamingFrame::Text(
                    json!({
                        "type": "response.input_audio_transcription.completed",
                        "transcript": "hello world"
                    })
                    .to_string(),
                )));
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

impl hermes_tools::speech_streaming::StreamingConnector for RecordingConnector {
    fn connect(
        &self,
        spec: &StreamingConnectionSpec,
    ) -> Result<Box<dyn StreamingConnection>, String> {
        self.specs.lock().unwrap().push(spec.clone());
        Ok(Box::new(FakeConnection {
            sent_text: Arc::new(Mutex::new(Vec::new())),
            sent_binary: Arc::new(Mutex::new(Vec::new())),
            incoming: Arc::new(Mutex::new(VecDeque::from([
                StreamingRecv::Frame(StreamingFrame::Text(
                    json!({
                        "type": "response.input_audio_transcription.delta",
                        "delta": "hel"
                    })
                    .to_string(),
                )),
                StreamingRecv::Empty,
            ]))),
        }))
    }
}

struct EmptyTtsSocket;

impl StreamingTtsWebSocket for EmptyTtsSocket {
    fn send_text(&mut self, _message: &str) -> Result<(), String> {
        Ok(())
    }

    fn recv(&mut self) -> StreamingRecv {
        StreamingRecv::Empty
    }
}

struct RecordingTtsConnector {
    seen: Mutex<Vec<(String, BTreeMap<String, String>)>>,
}

impl StreamingTtsWebSocketConnector for RecordingTtsConnector {
    fn connect(
        &self,
        url: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<Box<dyn StreamingTtsWebSocket>, String> {
        self.seen
            .lock()
            .unwrap()
            .push((url.to_owned(), headers.clone()));
        Ok(Box::new(EmptyTtsSocket))
    }
}

struct CountingDecoder {
    calls: Arc<AtomicUsize>,
    pcm: Vec<u8>,
}

#[async_trait]
impl SpeakAudioDecoder for CountingDecoder {
    async fn decode(&self, _bytes: &[u8]) -> Result<SpeakPcm, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(SpeakPcm {
            bytes: self.pcm.clone(),
            sample_rate: 16_000,
            channels: 1,
        })
    }
}

fn hidden_manifest_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        "voice:\n  client_direct: true\n",
    )
    .unwrap();
    dir
}

fn wav_bytes(sample_rate: u32, channels: u16, data: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&channels.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    let byte_rate = sample_rate * u32::from(channels) * 2;
    bytes.extend_from_slice(&byte_rate.to_le_bytes());
    bytes.extend_from_slice(&(channels * 2).to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
    bytes.extend_from_slice(data);
    bytes
}

struct FakeDecodeRunner {
    calls: Mutex<Vec<(usize, u32)>>,
    reply: Result<Vec<u8>, String>,
}

#[async_trait]
impl SpeakAudioDecodeRunner for FakeDecodeRunner {
    async fn decode_s16le_mono(&self, input: Vec<u8>, sample_rate: u32) -> Result<Vec<u8>, String> {
        self.calls.lock().unwrap().push((input.len(), sample_rate));
        self.reply.clone()
    }
}

#[tokio::test]
async fn speak_decoder_prefers_wav_and_falls_back_to_ffmpeg_seam() {
    let runner = Arc::new(FakeDecodeRunner {
        calls: Mutex::new(Vec::new()),
        reply: Ok(vec![9, 0, 8, 0]),
    });
    let decoder = DefaultSpeakAudioDecoder::with_runner(
        Arc::clone(&runner) as Arc<dyn SpeakAudioDecodeRunner>
    );
    let pcm = decoder
        .decode(&wav_bytes(16_000, 1, &[1, 0, 2, 0]))
        .await
        .unwrap();
    assert_eq!(pcm.bytes, vec![1, 0, 2, 0]);
    assert_eq!(pcm.sample_rate, 16_000);
    assert_eq!(pcm.channels, 1);
    assert!(runner.calls.lock().unwrap().is_empty());

    // Non-WAV containers and stereo WAVs route through the ffmpeg seam at 24 kHz mono.
    let pcm = decoder.decode(b"ID3mp3-bytes").await.unwrap();
    assert_eq!(pcm.bytes, vec![9, 0, 8, 0]);
    assert_eq!(pcm.sample_rate, 24_000);
    assert_eq!(pcm.channels, 1);
    let pcm = decoder
        .decode(&wav_bytes(44_100, 2, &[1, 0, 2, 0, 3, 0, 4, 0]))
        .await
        .unwrap();
    assert_eq!(pcm.sample_rate, 24_000);
    assert_eq!(
        runner.calls.lock().unwrap().as_slice(),
        &[(12, 24_000), (52, 24_000)]
    );

    // Empty ffmpeg output and runner failures are surfaced as decode errors.
    let silent = DefaultSpeakAudioDecoder::with_runner(Arc::new(FakeDecodeRunner {
        calls: Mutex::new(Vec::new()),
        reply: Ok(Vec::new()),
    }));
    assert!(
        silent
            .decode(b"not-wav")
            .await
            .unwrap_err()
            .contains("silence")
    );
    let failing = DefaultSpeakAudioDecoder::with_runner(Arc::new(FakeDecodeRunner {
        calls: Mutex::new(Vec::new()),
        reply: Err("ffmpeg is required to decode TTS audio for speak-stream".to_owned()),
    }));
    assert!(
        failing
            .decode(b"not-wav")
            .await
            .unwrap_err()
            .contains("ffmpeg is required")
    );
    // The production runner type is constructible as the default engine.
    let _ = FfmpegSpeakDecodeRunner;
    let _ = DefaultSpeakAudioDecoder::default();
}

#[tokio::test]
async fn default_runtime_streams_openai_and_managed_nous_with_injected_seams() {
    let dir = hidden_manifest_dir();
    std::fs::write(
        dir.path().join("config.yaml"),
        "tts:\n  provider: openai\n  openai:\n    base_url: http://127.0.0.1:9/v1\n",
    )
    .unwrap();
    std::fs::write(dir.path().join(".env"), "OPENAI_API_KEY=direct-key\n").unwrap();
    let mut headers = BTreeMap::new();
    headers.insert("X-Audio-Sample-Rate".to_owned(), "44100".to_owned());
    let http = Arc::new(RecordingHttp {
        requests: Mutex::new(Vec::new()),
        response: HttpStreamingResponse {
            status: 200,
            headers,
            chunks: vec![vec![1, 0], vec![2, 0]],
        },
    });
    let connector = Arc::new(RecordingTtsConnector {
        seen: Mutex::new(Vec::new()),
    });
    let decode_calls = Arc::new(AtomicUsize::new(0));
    let runtime = DefaultAudioRuntime::with_seams(
        Arc::clone(&http) as Arc<dyn StreamingTtsHttp>,
        Arc::clone(&connector) as Arc<dyn StreamingTtsWebSocketConnector>,
        Arc::new(EnvManagedGateway),
        Arc::new(CountingDecoder {
            calls: Arc::clone(&decode_calls),
            pcm: vec![7, 7],
        }),
        Arc::new(RecordingConnector {
            specs: Mutex::new(Vec::new()),
        }),
    );
    let pcm = runtime
        .synthesize_sentence(dir.path(), "Hello.")
        .await
        .unwrap();
    assert_eq!(pcm.bytes, vec![1, 0, 2, 0]);
    assert_eq!(pcm.sample_rate, 44_100);
    assert_eq!(pcm.channels, 1);
    assert_eq!(decode_calls.load(Ordering::SeqCst), 0);
    {
        let requests = http.requests.lock().unwrap();
        assert_eq!(requests[0].url, "http://127.0.0.1:9/v1/audio/speech");
        assert_eq!(requests[0].headers["Authorization"], "Bearer direct-key");
        assert_eq!(requests[0].body["input"], "Hello.");
    }

    // Managed `nous` selection ignores direct keys and coerces unsupported models.
    std::fs::write(
        dir.path().join("config.yaml"),
        "tts:\n  provider: nous\n  openai:\n    model: custom-tts\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join(".env"),
        "OPENAI_API_KEY=direct-key\nTOOL_GATEWAY_USER_TOKEN=nous-token\nOPENAI_AUDIO_GATEWAY_URL=http://gateway.test\n",
    )
    .unwrap();
    runtime
        .synthesize_sentence(dir.path(), "Managed.")
        .await
        .unwrap();
    {
        let requests = http.requests.lock().unwrap();
        let request = &requests[1];
        assert_eq!(request.url, "http://gateway.test/v1/audio/speech");
        assert_eq!(request.headers["Authorization"], "Bearer nous-token");
        assert_eq!(request.body["model"], "gpt-4o-mini-tts");
        assert_eq!(request.body["input"], "Managed.");
    }
    assert_eq!(decode_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn default_runtime_adapts_plugin_pcm_streaming_providers() {
    let dir = hidden_manifest_dir();
    std::fs::write(
        dir.path().join("config.yaml"),
        "tts:\n  provider: plugintts\n",
    )
    .unwrap();
    let registry = Arc::new(MediaProviderRegistry::new());
    registry
        .register_tts_provider(Arc::new(FakePcmPluginTts))
        .unwrap();
    let runtime = DefaultAudioRuntime::default().with_providers(registry);
    let pcm = runtime
        .synthesize_sentence(dir.path(), "Plugin sentence.")
        .await
        .unwrap();
    assert_eq!(pcm.bytes, vec![4, 0, 5, 0]);
    assert_eq!(pcm.sample_rate, 22_050);
    assert_eq!(pcm.channels, 1);
}

#[tokio::test]
async fn default_runtime_falls_back_to_sync_wav_decode_when_streaming_fails() {
    use axum::Router;
    use axum::body::Bytes;
    use axum::http::StatusCode;

    let wav = wav_bytes(16_000, 1, &[5, 0, 6, 0]);
    let wav_for_server = wav.clone();
    let app = Router::new().fallback(
        move |_method: axum::http::Method, _uri: axum::http::Uri, _body: Bytes| {
            let wav = wav_for_server.clone();
            async move { (StatusCode::OK, [("content-type", "audio/wav")], wav) }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let dir = hidden_manifest_dir();
    std::fs::write(
        dir.path().join("config.yaml"),
        format!("tts:\n  provider: openai\n  openai:\n    base_url: http://{address}/v1\n"),
    )
    .unwrap();
    std::fs::write(dir.path().join(".env"), "OPENAI_API_KEY=direct-key\n").unwrap();
    let http = Arc::new(RecordingHttp {
        requests: Mutex::new(Vec::new()),
        response: HttpStreamingResponse {
            status: 500,
            headers: BTreeMap::new(),
            chunks: vec![br#"{"error":{"message":"stream failed"}}"#.to_vec()],
        },
    });
    let runtime = DefaultAudioRuntime::with_seams(
        Arc::clone(&http) as Arc<dyn StreamingTtsHttp>,
        Arc::new(RecordingTtsConnector {
            seen: Mutex::new(Vec::new()),
        }),
        Arc::new(EnvManagedGateway),
        Arc::new(DefaultSpeakAudioDecoder::default()),
        Arc::new(RecordingConnector {
            specs: Mutex::new(Vec::new()),
        }),
    );
    let pcm = runtime
        .synthesize_sentence(dir.path(), "Fallback sentence.")
        .await
        .unwrap();
    assert_eq!(pcm.bytes, vec![5, 0, 6, 0]);
    assert_eq!(pcm.sample_rate, 16_000);
    assert_eq!(http.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn default_runtime_adapts_live_stt_sessions_with_resampling_and_partials() {
    let dir = hidden_manifest_dir();
    std::fs::write(
        dir.path().join("config.yaml"),
        "stt:\n  provider: openai\n  streaming: true\n  openai:\n    base_url: http://127.0.0.1:9/v1\n",
    )
    .unwrap();
    std::fs::write(dir.path().join(".env"), "OPENAI_API_KEY=openai-key\n").unwrap();
    let connector = Arc::new(RecordingConnector {
        specs: Mutex::new(Vec::new()),
    });
    let runtime = DefaultAudioRuntime::with_seams(
        Arc::new(RecordingHttp {
            requests: Mutex::new(Vec::new()),
            response: HttpStreamingResponse {
                status: 500,
                headers: BTreeMap::new(),
                chunks: Vec::new(),
            },
        }),
        Arc::new(RecordingTtsConnector {
            seen: Mutex::new(Vec::new()),
        }),
        Arc::new(EnvManagedGateway),
        Arc::new(CountingDecoder {
            calls: Arc::new(AtomicUsize::new(0)),
            pcm: Vec::new(),
        }),
        Arc::clone(&connector) as Arc<dyn hermes_tools::speech_streaming::StreamingConnector>,
    );

    // Streaming disabled: no live session, client falls back to blob transcription.
    let (partial_tx, _partial_rx) = tokio::sync::mpsc::channel(8);
    let disabled_dir = tempfile::tempdir().unwrap();
    std::fs::write(
        disabled_dir.path().join("config.yaml"),
        "stt:\n  provider: openai\n",
    )
    .unwrap();
    assert!(
        runtime
            .open_transcribe_stream(disabled_dir.path(), partial_tx)
            .await
            .unwrap()
            .is_none()
    );

    let (partial_tx, mut partial_rx) = tokio::sync::mpsc::channel(8);
    let mut session = runtime
        .open_transcribe_stream(dir.path(), partial_tx)
        .await
        .unwrap()
        .expect("live STT session opens");
    {
        let specs = connector.specs.lock().unwrap();
        assert_eq!(specs.len(), 1);
        assert_eq!(
            specs[0].url,
            "ws://127.0.0.1:9/v1/realtime?intent=transcription"
        );
        assert_eq!(
            specs[0].headers.get("Authorization").map(String::as_str),
            Some("Bearer openai-key")
        );
    }
    session.set_input_rate(8_000).unwrap();
    let pcm8k: Vec<u8> = [1i16, 2, 3, 4, 5, 6, 7, 8]
        .into_iter()
        .flat_map(i16::to_le_bytes)
        .collect();
    session.push_audio(pcm8k).await.unwrap();
    assert_eq!(partial_rx.try_recv().unwrap(), "hel");
    let output = session.finalize().await.unwrap();
    assert_eq!(output.transcript, "hello world");
    assert_eq!(output.provider.as_deref(), Some("openai"));
}

#[tokio::test]
async fn voice_config_prelists_deepinfra_live_stt_tts_models_and_resolves_unpinned() {
    use axum::Router;
    use axum::body::Bytes;
    use axum::http::StatusCode;

    let catalog = json!({
        "data": [
            {"id": "deepinfra/stt-a", "metadata": {"tags": ["stt"]}},
            {"id": "deepinfra/stt-b", "metadata": {"tags": ["stt"]}},
            {"id": "deepinfra/tts-a", "metadata": {"tags": ["tts"]}},
            {"id": "deepinfra/tts-b", "metadata": {"tags": ["tts"]}},
            {"id": "deepinfra/chat", "metadata": {"tags": ["chat"]}}
        ]
    });
    let app = Router::new().fallback(
        move |_method: axum::http::Method, _uri: axum::http::Uri, _body: Bytes| {
            let catalog = catalog.clone();
            async move {
                (
                    StatusCode::OK,
                    [("content-type", "application/json")],
                    catalog.to_string(),
                )
            }
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        format!(
            "stt:\n  provider: deepinfra\n  deepinfra:\n    base_url: http://{address}/v1\ntts:\n  provider: deepinfra\n  deepinfra:\n    base_url: http://{address}/v1\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.path().join(".env"), "DEEPINFRA_API_KEY=di-live-key\n").unwrap();

    let config = resolve_voice_config(dir.path()).await.unwrap();
    assert_eq!(config["stt"]["mode"], json!("direct"), "{config}");
    assert_eq!(config["stt"]["model"], json!("deepinfra/stt-a"));
    assert_eq!(
        config["stt"]["models"],
        json!(["deepinfra/stt-a", "deepinfra/stt-b"])
    );
    assert_eq!(config["tts"]["mode"], json!("direct"), "{config}");
    assert_eq!(config["tts"]["model"], json!("deepinfra/tts-a"));
    assert_eq!(
        config["tts"]["models"],
        json!(["deepinfra/tts-a", "deepinfra/tts-b"])
    );

    // A pinned model stays selected and stays first in the picker rows.
    std::fs::write(
        dir.path().join("config.yaml"),
        format!(
            "stt:\n  provider: deepinfra\n  deepinfra:\n    model: deepinfra/stt-b\n    base_url: http://{address}/v1\ntts:\n  provider: deepinfra\n  deepinfra:\n    model: pinned-tts\n    base_url: http://{address}/v1\n"
        ),
    )
    .unwrap();
    let config = resolve_voice_config(dir.path()).await.unwrap();
    assert_eq!(config["stt"]["model"], json!("deepinfra/stt-b"));
    assert_eq!(
        config["stt"]["models"],
        json!(["deepinfra/stt-b", "deepinfra/stt-a"])
    );
    assert_eq!(config["tts"]["model"], json!("pinned-tts"));
    assert_eq!(
        config["tts"]["models"],
        json!(["pinned-tts", "deepinfra/tts-a", "deepinfra/tts-b"])
    );
}

#[test]
fn voice_config_managed_selection_hallucination_filter_and_extra_body() {
    let dir = hidden_manifest_dir();
    let media = MediaConfig::parse(
        "tts:\n  provider: nous\n  openai:\n    model: custom-tts\n    language: pt-BR\n    consent_attestation: yes-consent\n    voice: \"\"\nstt:\n  provider: nous\n",
    )
    .unwrap();
    let mut env = BTreeMap::new();
    env.insert(
        "TOOL_GATEWAY_USER_TOKEN".to_owned(),
        "nous-token".to_owned(),
    );
    env.insert(
        "OPENAI_AUDIO_GATEWAY_URL".to_owned(),
        "http://gateway.test".to_owned(),
    );
    env.insert("OPENAI_API_KEY".to_owned(), "direct-key".to_owned());
    let write_env = |path: &std::path::Path, env: &BTreeMap<String, String>| {
        let body: String = env
            .iter()
            .map(|(key, value)| format!("{key}={value}\n"))
            .collect();
        std::fs::write(path.join(".env"), body).unwrap();
    };
    write_env(dir.path(), &env);

    let tts = tts_client_config(dir.path(), &media, &env);
    assert_eq!(tts["mode"], json!("direct"));
    assert_eq!(tts["wire"], json!("openai-speech"));
    assert_eq!(tts["provider"], json!("openai"));
    assert_eq!(tts["base_url"], json!("http://gateway.test/v1"));
    assert_eq!(tts["api_key"], json!("nous-token"));
    assert_eq!(tts["model"], json!("gpt-4o-mini-tts"));
    assert_eq!(tts["voice"], json!("alloy"));
    assert_eq!(tts["extra_body"]["lang_code"], json!("pt-BR"));
    assert_eq!(
        tts["extra_body"]["consent_attestation"],
        json!("yes-consent")
    );

    let stt = stt_client_config(dir.path(), &media, &env);
    assert_eq!(stt["mode"], json!("direct"));
    assert_eq!(stt["wire"], json!("openai-multipart"));
    assert_eq!(stt["provider"], json!("openai"));
    assert_eq!(stt["base_url"], json!("http://gateway.test/v1"));
    assert_eq!(stt["api_key"], json!("nous-token"));
    assert_eq!(stt["model"], json!("whisper-1"));
    let phrases = stt["hallucination_filter"]["phrases"].as_array().unwrap();
    assert!(phrases.iter().any(|value| value == "thank you"), "{stt}");
    assert!(phrases.len() >= 17, "{stt}");

    // Missing gateway allows explicit selection to fail closed with the upstream error copy.
    let mut missing = env.clone();
    missing.remove("TOOL_GATEWAY_USER_TOKEN");
    write_env(dir.path(), &missing);
    let tts = tts_client_config(dir.path(), &media, &missing);
    assert_eq!(tts["mode"], json!("relay"));
    assert!(
        tts["reason"]
            .as_str()
            .unwrap()
            .starts_with("openai resolution failed: tts is configured to use nous"),
        "{tts}"
    );
    let stt = stt_client_config(dir.path(), &media, &missing);
    assert_eq!(stt["mode"], json!("relay"));
    assert!(
        stt["reason"]
            .as_str()
            .unwrap()
            .starts_with("openai resolution failed: stt is configured to use nous"),
        "{stt}"
    );

    // Direct openai without a key keeps the existing relay reason.
    let direct = MediaConfig::parse("tts:\n  provider: openai\n").unwrap();
    let tts = tts_client_config(dir.path(), &direct, &BTreeMap::new());
    assert_eq!(
        tts["reason"],
        json!("openai resolution failed: no credentials")
    );
}
