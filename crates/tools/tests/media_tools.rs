#![forbid(unsafe_code)]
//! Loopback tests for the media/speech tools: real request/response parsers against local fake
//! provider servers, with credentials and endpoints injected through profile config/.env.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use futures_util::{SinkExt, StreamExt};
use hermes_contracts::ToolCall;
use hermes_runtime::{ApprovalDecision, ToolDispatcher, ToolEffect, ToolPreparation};
use hermes_tools::Tools;
use hermes_tools::command_runner::{CommandError, CommandOutput, CommandRunner};
use hermes_tools::image_codec;
use hermes_tools::image_generate::ImageGenerate;
use hermes_tools::media_providers::{
    DiscoveredMediaPlugin, EnvManagedGateway, ImageGenProvider, ImageGenRequest, MediaPluginKind,
    MediaProviderRegistry, ProviderFailure, SttProvider, SttRequest, TtsProvider, TtsRequest,
    VideoGenProvider, VideoGenRequest,
};
use hermes_tools::registry::{self, Toolset};
use hermes_tools::speech::{TextToSpeech, TranscribeAudio};
use hermes_tools::speech_audio::SttAudioProcessor;
use hermes_tools::speech_delivery::AudioPostProcessor;
use hermes_tools::speech_streaming::{TungsteniteStreamingConnector, open_streaming_session};
use hermes_tools::speech_tags::SpeechTagRewriter;
use hermes_tools::speech_tts_streaming::{
    TungsteniteStreamingTtsWebSocketConnector, stream_xai_sentence,
};
use hermes_tools::video_generate::VideoGenerate;
use hermes_tools::video_output::RetryingVideoOutputDownloader;
use hermes_tools::video_xai::{XaiVideoAction, XaiVideoTool};
use hermes_tools::vision_analyze::{VisionAnalyze, VisionImageConverter};
use hermes_tools::vision_history::MemoryVisionHistory;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x02\x00\x00\x00\x90wS\xde\x00\x00\x00\x0cIDATx\x9cc```\x00\x00\x00\x04\x00\x01\xf6\x178U\x00\x00\x00\x00IEND\xaeB`\x82";

struct Fixture {
    _temp: TempDir,
    profile: PathBuf,
}

impl Fixture {
    fn new(config: &str) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        std::fs::create_dir_all(&profile).unwrap();
        std::fs::write(profile.join("config.yaml"), config).unwrap();
        Self {
            _temp: temp,
            profile,
        }
    }

    fn env(&self, name: &str, value: &str) {
        let path = self.profile.join(".env");
        let mut existing = std::fs::read_to_string(&path).unwrap_or_default();
        existing.push_str(&format!("{name}={value}\n"));
        std::fs::write(path, existing).unwrap();
    }

    fn write_file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.profile.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(&path, bytes).unwrap();
        path
    }
}

#[derive(Clone, Debug)]
struct Call {
    #[allow(dead_code)]
    method: String,
    path: String,
    headers: HeaderMap,
    body: Vec<u8>,
}

type Calls = Arc<Mutex<Vec<Call>>>;
type SequencedReply = (u16, String, &'static str);

async fn serve(reply: fn(&Call) -> (u16, String, &'static str)) -> (String, Calls) {
    #[derive(Clone)]
    struct Shared {
        calls: Calls,
        reply: fn(&Call) -> (u16, String, &'static str),
    }
    async fn handle(
        State(shared): State<Shared>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        bytes: Bytes,
    ) -> (StatusCode, [(&'static str, &'static str); 1], String) {
        let call = Call {
            method: method.to_string(),
            path: uri.path().to_owned(),
            headers,
            body: bytes.to_vec(),
        };
        let (status, body, content_type) = (shared.reply)(&call);
        shared.calls.lock().unwrap().push(call);
        (
            StatusCode::from_u16(status).unwrap(),
            [("content-type", content_type)],
            body,
        )
    }
    let calls = Calls::default();
    let app = Router::new()
        .fallback(handle)
        .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024))
        .with_state(Shared {
            calls: Arc::clone(&calls),
            reply,
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), calls)
}

async fn serve_sequence(replies: Vec<SequencedReply>) -> (String, Calls) {
    #[derive(Clone)]
    struct Shared {
        calls: Calls,
        replies: Arc<Mutex<VecDeque<SequencedReply>>>,
    }
    async fn handle(
        State(shared): State<Shared>,
        method: Method,
        uri: Uri,
        headers: HeaderMap,
        bytes: Bytes,
    ) -> (StatusCode, [(&'static str, &'static str); 1], String) {
        let call = Call {
            method: method.to_string(),
            path: uri.path().to_owned(),
            headers,
            body: bytes.to_vec(),
        };
        shared.calls.lock().unwrap().push(call);
        let mut replies = shared.replies.lock().unwrap();
        let (status, body, content_type) = if replies.len() > 1 {
            replies.pop_front().unwrap()
        } else {
            replies
                .front()
                .cloned()
                .unwrap_or((500, "no reply".to_owned(), "text/plain"))
        };
        (
            StatusCode::from_u16(status).unwrap(),
            [("content-type", content_type)],
            body,
        )
    }
    let calls = Calls::default();
    let app = Router::new()
        .fallback(handle)
        .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024))
        .with_state(Shared {
            calls: Arc::clone(&calls),
            replies: Arc::new(Mutex::new(replies.into())),
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{address}"), calls)
}

fn header(call: &Call, name: &str) -> String {
    call.headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned()
}

fn body_text(call: &Call) -> String {
    String::from_utf8_lossy(&call.body).into_owned()
}

fn body_json(call: &Call) -> Value {
    serde_json::from_slice(&call.body).unwrap()
}

fn parse(output: &str) -> Value {
    serde_json::from_str(output).unwrap_or_else(|error| panic!("bad JSON: {output}: {error}"))
}

fn all_media_config(base: &str) -> String {
    format!(
        "image_gen:\n  provider: openai\n  openai:\n    base_url: {base}/image\nauxiliary:\n  vision:\n    provider: openai\n    model: vision-model\n    base_url: {base}/vision\n    api_key: vision-key\ntts:\n  provider: openai\n  openai:\n    base_url: {base}/tts\nstt:\n  provider: openai\n  openai:\n    base_url: {base}/stt\n    model: whisper-1\nvideo_gen:\n  provider: fal\n  model: pixverse-v6\n  fal:\n    base_url: {base}/fal\n"
    )
}

#[tokio::test]
async fn registry_schema_effects_approval_and_aliases() {
    let fixture = Fixture::new(&all_media_config("http://127.0.0.1:9"));
    let tools = Tools::new(
        false,
        &[
            Toolset::VISION,
            Toolset::VIDEO,
            Toolset::IMAGE_GEN,
            Toolset::VIDEO_GEN,
            Toolset::TTS,
            Toolset::STT,
        ],
        None,
        &fixture.profile,
    );
    for name in [
        "vision_analyze",
        "video_analyze",
        "image_generate",
        "video_generate",
        "text_to_speech",
        "transcribe_audio",
    ] {
        assert!(tools.has_tool(name), "missing {name}");
    }
    assert_eq!(registry::toolset_of("vision_analyze"), Some("vision"));
    assert_eq!(registry::toolset_of("video_analyze"), Some("video"));
    assert_eq!(registry::toolset_of("image_generate"), Some("image_gen"));
    assert_eq!(registry::toolset_of("video_generate"), Some("video_gen"));
    assert_eq!(registry::toolset_of("text_to_speech"), Some("tts"));
    assert_eq!(registry::toolset_of("transcribe_audio"), Some("stt"));
    assert_eq!(
        registry::lookup("transcription").map(|entry| entry.name),
        Some("transcribe_audio")
    );
    assert_eq!(
        registry::lookup("vision_analyze").unwrap().effect,
        registry::EffectClass::ReadOnly
    );
    assert_eq!(
        registry::lookup("image_generate").unwrap().effect,
        registry::EffectClass::External
    );
    assert_eq!(
        registry::lookup("video_generate").unwrap().effect,
        registry::EffectClass::External
    );
    assert_eq!(
        registry::lookup("text_to_speech").unwrap().effect,
        registry::EffectClass::WorkspaceWrite
    );
    assert_eq!(
        registry::lookup("transcribe_audio").unwrap().effect,
        registry::EffectClass::ReadOnly
    );

    let definitions = tools.definitions().unwrap();
    let names: Vec<&str> = definitions
        .iter()
        .map(|definition| definition["function"]["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"image_generate"));
    let image = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "image_generate")
        .unwrap();
    assert_eq!(
        image["function"]["parameters"]["required"],
        json!(["prompt"])
    );
    assert!(
        image["function"]["parameters"]["properties"]
            .get("image_url")
            .is_some()
    );
    let tts = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "text_to_speech")
        .unwrap();
    assert_eq!(
        tts["function"]["parameters"]["properties"]["speed"]["maximum"],
        4.0
    );
    let video = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "video_generate")
        .unwrap();
    assert!(
        video["function"]["parameters"]["properties"]
            .get("image_url")
            .is_some()
    );

    let vision = ToolCall {
        id: "1".to_owned(),
        name: "vision_analyze".to_owned(),
        arguments: json!({"image_url": "x", "question": "q"}),
    };
    assert!(matches!(
        tools.prepare(&vision).unwrap(),
        ToolPreparation::Ready(ToolEffect::ReplaySafe)
    ));
    let image_call = ToolCall {
        id: "2".to_owned(),
        name: "image_generate".to_owned(),
        arguments: json!({"prompt": "x"}),
    };
    assert!(matches!(
        tools.prepare(&image_call).unwrap(),
        ToolPreparation::Ready(ToolEffect::External)
    ));
    let tts_call = ToolCall {
        id: "3".to_owned(),
        name: "text_to_speech".to_owned(),
        arguments: json!({"text": "hello"}),
    };
    assert!(matches!(
        tools.prepare(&tts_call).unwrap(),
        ToolPreparation::Ready(ToolEffect::External)
    ));
    let session = "session-1".parse().unwrap();
    assert_eq!(
        tools.approve_external(&session, &image_call).await,
        ApprovalDecision::Approved
    );
    assert_eq!(
        tools.approve_external(&session, &tts_call).await,
        ApprovalDecision::Approved
    );
    assert!(tools.uses_native_write_policy(&image_call));
    assert!(tools.uses_native_write_policy(&tts_call));

    // Unconfigured profiles do not advertise these tools.
    let empty = Fixture::new("{}\n");
    let unconfigured = Tools::new(
        false,
        &[Toolset::IMAGE_GEN, Toolset::TTS],
        None,
        &empty.profile,
    );
    assert!(!unconfigured.has_tool("image_generate"));
    assert!(!unconfigured.has_tool("text_to_speech"));
}

#[tokio::test]
async fn image_generate_fal_loopback_payload_and_edit_confinement() {
    let (base, calls) = serve(|call| {
        assert_eq!(header(call, "authorization"), "Key fal-test");
        assert_eq!(body_json(call)["prompt"], "a red square");
        if call.path.ends_with("/edit") {
            let body = body_json(call);
            assert!(
                body["image_urls"][0]
                    .as_str()
                    .unwrap()
                    .starts_with("data:image/png;base64,")
            );
            assert_eq!(body["aspect_ratio"], "16:9");
            assert!(body.get("image_size").is_none());
        } else {
            let body = body_json(call);
            assert_eq!(body["image_size"], "landscape_16_9");
            assert_eq!(body["num_inference_steps"], 4);
        }
        (
            200,
            json!({"images": [{"url": "https://cdn.test/out.png", "width": 1024, "height": 576}]})
                .to_string(),
            "application/json",
        )
    })
    .await;
    let fixture = Fixture::new(&format!(
        "image_gen:\n  provider: fal\n  fal:\n    base_url: {base}\n"
    ));
    fixture.env("FAL_KEY", "fal-test");
    let tool = ImageGenerate::new(&fixture.profile);
    let value = parse(
        &tool
            .invoke(&json!({"prompt": "a red square", "aspect_ratio": "landscape"}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["image"], "https://cdn.test/out.png");
    assert_eq!(value["provider"], "fal");
    assert_eq!(value["model"], "fal-ai/flux-2/klein/9b");
    assert_eq!(value["width"], 1024);
    assert_eq!(calls.lock().unwrap()[0].path, "/fal-ai/flux-2/klein/9b");

    // Edit with a local image is inlined as a data URL and routes to the edit endpoint.
    let config = format!(
        "image_gen:\n  provider: fal\n  model: fal-ai/nano-banana-pro\n  fal:\n    base_url: {base}\n"
    );
    std::fs::write(fixture.profile.join("config.yaml"), config).unwrap();
    let local = fixture.write_file("source.png", PNG);
    let value = parse(
        &tool
            .invoke(&json!({"prompt": "a red square", "image_url": local.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["modality"], "image");
    let last_path = calls.lock().unwrap().last().unwrap().path.clone();
    assert_eq!(last_path, "/fal-ai/nano-banana-pro/edit");

    // A secret-bearing source file is refused before any network request.
    let before = calls.lock().unwrap().len();
    let secret = fixture.write_file(".env", b"OPENAI_API_KEY=sk-secret-value-1234567890\n");
    let value = parse(
        &tool
            .invoke(&json!({"prompt": "edit", "image_url": secret.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], false);
    assert!(
        value["error"].as_str().unwrap().contains("secret-bearing"),
        "{value}"
    );
    assert_eq!(calls.lock().unwrap().len(), before);

    // Prompt is required.
    let value = parse(&tool.invoke(&json!({"prompt": "   "})).await);
    assert_eq!(value["success"], false);
    assert!(value["error"].as_str().unwrap().contains("prompt"));
}

#[tokio::test]
async fn image_generate_openai_loopback_base64_saved_and_error_redacted() {
    let (base, calls) = serve(|call| {
        assert_eq!(header(call, "authorization"), "Bearer image-key");
        let body = body_json(call);
        if body["prompt"] == "fail" {
            return (
                401,
                json!({"error": {"message": "bad key sk-live-abcdefghijklmnopqrstuvwxyz"}})
                    .to_string(),
                "application/json",
            );
        }
        assert_eq!(body["model"], "gpt-image-2");
        assert_eq!(body["size"], "1536x1024");
        assert_eq!(body["quality"], "medium");
        assert_eq!(body["n"], 1);
        let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, PNG);
        (
            200,
            json!({"data": [{"b64_json": encoded}]}).to_string(),
            "application/json",
        )
    })
    .await;
    let fixture = Fixture::new(&format!(
        "image_gen:\n  provider: openai\n  model: gpt-image-2-medium\n  openai:\n    base_url: {base}\n"
    ));
    fixture.env("OPENAI_API_KEY", "image-key");
    let tool = ImageGenerate::new(&fixture.profile);
    let value = parse(&tool.invoke(&json!({"prompt": "a cat"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "openai");
    assert_eq!(value["model"], "gpt-image-2-medium");
    let image_path = PathBuf::from(value["image"].as_str().unwrap());
    assert!(image_path.is_file());
    assert_eq!(std::fs::read(&image_path).unwrap(), PNG);
    assert_eq!(calls.lock().unwrap()[0].path, "/images/generations");

    let value = parse(&tool.invoke(&json!({"prompt": "fail"})).await);
    assert_eq!(value["success"], false);
    let error = value["error"].as_str().unwrap();
    assert!(error.contains("HTTP 401"), "{error}");
    assert!(
        !error.contains("sk-live-abcdefghijklmnopqrstuvwxyz"),
        "{error}"
    );
}

#[tokio::test]
async fn vision_and_video_analyze_loopback_request_shape_and_media_policy() {
    let (base, calls) = serve(|call| {
        assert_eq!(header(call, "authorization"), "Bearer vision-key");
        let body = body_json(call);
        assert_eq!(body["model"], "vision-model");
        let content = &body["messages"][0]["content"];
        assert_eq!(content[0]["type"], "text");
        let part = &content[1];
        let kind = part["type"].as_str().unwrap();
        let url = part[kind]["url"].as_str().unwrap();
        if kind == "image_url" {
            assert!(url.starts_with("data:image/png;base64,"));
        } else {
            assert!(url.starts_with("data:video/mp4;base64,"));
        }
        (
            200,
            json!({"choices": [{"message": {"content": "a red pixel"}}]}).to_string(),
            "application/json",
        )
    })
    .await;
    let fixture = Fixture::new(&format!(
        "auxiliary:\n  vision:\n    provider: openai\n    model: vision-model\n    base_url: {base}\n    api_key: vision-key\n"
    ));
    let image = fixture.write_file("pixel.png", PNG);
    let vision = VisionAnalyze::new(&fixture.profile);
    let value = parse(
        &vision
            .invoke_vision(
                &json!({"image_url": image.display().to_string(), "question": "what is this?"}),
            )
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["analysis"], "a red pixel");
    let request = body_json(&calls.lock().unwrap()[0]);
    assert!(
        request["messages"][0]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("what is this?")
    );

    // Local video mp4 sends a video_url content part.
    let video = fixture.write_file("clip.mp4", b"\x00\x00\x00\x18ftypmp42fake");
    let value = parse(
        &vision
            .invoke_video(
                &json!({"video_url": video.display().to_string(), "question": "what happens?"}),
            )
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["analysis"], "a red pixel");
    assert_eq!(value["media"]["mime"], "video/mp4");

    // Unsupported video extension fails before any provider call.
    let before = calls.lock().unwrap().len();
    let flv = fixture.write_file("clip.flv", b"fake");
    let value = parse(
        &vision
            .invoke_video(&json!({"video_url": flv.display().to_string(), "question": "q"}))
            .await,
    );
    assert_eq!(value["success"], false);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("unsupported video format")
    );
    assert_eq!(calls.lock().unwrap().len(), before);

    // Secret-bearing files are refused before provider dispatch.
    let secret = fixture.write_file(".env", b"OPENAI_API_KEY=sk-hidden-1234567890abcd\n");
    let value = parse(
        &vision
            .invoke_vision(&json!({"image_url": secret.display().to_string(), "question": "q"}))
            .await,
    );
    assert_eq!(value["success"], false);
    assert!(
        value["error"].as_str().unwrap().contains("secret-bearing"),
        "{value}"
    );
    assert_eq!(calls.lock().unwrap().len(), before);

    // Loopback URLs are blocked by SSRF policy by default.
    let value = parse(
        &vision
            .invoke_vision(&json!({"image_url": format!("{base}/image.png"), "question": "q"}))
            .await,
    );
    assert_eq!(value["success"], false);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("blocked"),
        "{value}"
    );
    assert_eq!(calls.lock().unwrap().len(), before);
}

#[tokio::test]
async fn vision_call_records_auxiliary_usage_under_vision_task() {
    let (base, _calls) = serve(|_| {
        (
            200,
            json!({
                "choices": [{"message": {"content": "a red pixel"}}],
                "usage": {
                    "prompt_tokens": 120,
                    "completion_tokens": 15,
                    "prompt_tokens_details": {"cached_tokens": 20},
                    "completion_tokens_details": {"reasoning_tokens": 3},
                    "cost": 0.0042
                }
            })
            .to_string(),
            "application/json",
        )
    })
    .await;
    let fixture = Fixture::new(&format!(
        "auxiliary:\n  vision:\n    provider: openai\n    model: vision-model\n    base_url: {base}\n    api_key: vision-key\n"
    ));
    let image = fixture.write_file("pixel.png", PNG);
    let session_id = hermes_contracts::SessionId::try_from("vision-session".to_owned()).unwrap();
    let session =
        hermes_sqlite::SqliteSession::open(fixture.profile.clone(), session_id.clone(), false)
            .await
            .unwrap();
    drop(session);
    let vision = VisionAnalyze::new(&fixture.profile).with_session_id(Some(session_id.to_string()));
    let value = parse(
        &vision
            .invoke_vision(
                &json!({"image_url": image.display().to_string(), "question": "what is this?"}),
            )
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    let session =
        hermes_sqlite::SqliteSession::open(fixture.profile.clone(), session_id.clone(), true)
            .await
            .unwrap();
    let rows = session.model_usage().await.unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.task, "vision");
    assert_eq!(row.model, "vision-model");
    assert_eq!(row.billing_provider, "openai");
    assert_eq!(
        (
            row.api_call_count,
            row.input_tokens,
            row.output_tokens,
            row.cache_read_tokens,
            row.reasoning_tokens
        ),
        (1, 100, 15, 20, 3)
    );
    assert!(
        (row.actual_cost_usd - 0.0042).abs() < 1e-12,
        "{}",
        row.actual_cost_usd
    );
    assert_eq!(row.cost_status.as_deref(), Some("actual"));
    assert_eq!(row.cost_source.as_deref(), Some("provider_generation_api"));
    let totals = session.usage_totals().await.unwrap();
    assert_eq!(totals.input_tokens, 0);
}

#[tokio::test]
async fn text_to_speech_loopback_audio_policy_and_failure_preserves_file() {
    let (base, calls) = serve(|call| {
        assert_eq!(header(call, "authorization"), "Bearer tts-key");
        let body = body_json(call);
        if body["input"] == "fail" {
            return (
                500,
                json!({"error": {"message": "synthesis exploded"}}).to_string(),
                "application/json",
            );
        }
        assert_eq!(body["model"], "gpt-4o-mini-tts");
        assert_eq!(body["voice"], "alloy");
        assert_eq!(body["response_format"], "mp3");
        if body["input"] == "hello" {
            assert_eq!(body["speed"], 2.0);
        } else {
            assert_eq!(body["input"], "Hello world");
        }
        (200, "ID3fakeaudio".to_owned(), "audio/mpeg")
    })
    .await;
    let fixture = Fixture::new(&format!(
        "tts:\n  provider: openai\n  openai:\n    base_url: {base}\n"
    ));
    fixture.env("OPENAI_API_KEY", "tts-key");
    let tool = TextToSpeech::new(&fixture.profile);
    let output = fixture.profile.join("voice.mp3");
    let value = parse(
        &tool
            .invoke(
                &json!({"text": "Hello **world**", "output_path": output.display().to_string()}),
            )
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["file_path"], output.display().to_string());
    assert_eq!(value["provider"], "openai");
    assert_eq!(value["media_tag"], format!("MEDIA:{}", output.display()));
    assert_eq!(std::fs::read(&output).unwrap(), b"ID3fakeaudio");
    assert_eq!(calls.lock().unwrap().len(), 1);

    // Traversal, MEDIA directive, protected credential paths and control characters are rejected.
    for bad in [
        "../escape.mp3",
        "x MEDIA:/tmp/evil.mp3",
        ".env",
        "/etc/passwd",
        "line\nbreak.mp3",
    ] {
        let value = parse(
            &tool
                .invoke(&json!({"text": "hello", "output_path": bad}))
                .await,
        );
        assert_eq!(value["success"], false, "{bad}: {value}");
    }
    assert_eq!(calls.lock().unwrap().len(), 1);

    // A failed synthesis preserves an existing output file untouched.
    let existing = fixture.profile.join("keep.mp3");
    std::fs::write(&existing, b"keep me").unwrap();
    let value = parse(
        &tool
            .invoke(&json!({"text": "fail", "output_path": existing.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], false);
    assert_eq!(std::fs::read(&existing).unwrap(), b"keep me");

    // Default output path lands under the profile audio cache.
    let value = parse(&tool.invoke(&json!({"text": "hello", "speed": 2.0})).await);
    assert_eq!(value["success"], true, "{value}");
    let default_path = PathBuf::from(value["file_path"].as_str().unwrap());
    assert!(default_path.starts_with(fixture.profile.join("cache/audio")));
    assert!(default_path.is_file());
}

#[tokio::test]
async fn transcribe_audio_loopback_validation_and_policy() {
    let (base, calls) = serve(|call| {
        assert_eq!(call.path, "/audio/transcriptions");
        assert_eq!(header(call, "authorization"), "Bearer stt-key");
        let body = body_text(call);
        assert!(body.contains("name=\"model\""), "{body}");
        assert!(
            body.contains("whisper-1") || body.contains("gpt-4o-mini-transcribe"),
            "{body}"
        );
        assert!(body.contains("name=\"file\""), "{body}");
        assert!(body.contains("name=\"response_format\""), "{body}");
        if body.contains("gpt-4o-mini-transcribe") {
            assert!(body.contains("\r\njson\r\n"), "{body}");
            (
                200,
                json!({"text": "json transcript"}).to_string(),
                "application/json",
            )
        } else {
            assert!(body.contains("\r\ntext\r\n"), "{body}");
            (200, "hello from audio".to_owned(), "text/plain")
        }
    })
    .await;
    let fixture = Fixture::new(&format!(
        "stt:\n  provider: openai\n  openai:\n    base_url: {base}\n    model: whisper-1\n    language: en\n"
    ));
    fixture.env("OPENAI_API_KEY", "stt-key");
    let tool = TranscribeAudio::new(&fixture.profile);
    let audio = fixture.write_file("clip.wav", b"RIFF\x24\x00\x00\x00WAVEfmt ");
    let value = parse(
        &tool
            .invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "hello from audio");
    assert_eq!(value["provider"], "openai");
    assert_eq!(calls.lock().unwrap().len(), 1);

    let value = parse(
        &tool
            .invoke(&json!({"file_path": audio.display().to_string(), "model": "gpt-4o-mini-transcribe"}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "json transcript");
    let body = body_text(&calls.lock().unwrap()[1]);
    assert!(body.contains("response_format"), "{body}");
    assert!(body.contains("json"), "{body}");

    let before = calls.lock().unwrap().len();
    // Secret-bearing files are refused before provider work.
    let secret = fixture.write_file(".env", b"OPENAI_API_KEY=sk-secret-1234567890\n");
    let value = parse(
        &tool
            .invoke(&json!({"file_path": secret.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], false);
    assert!(
        value["error"].as_str().unwrap().contains("secret-bearing"),
        "{value}"
    );
    // Unsupported formats, missing files and symlinks fail cleanly.
    let unsupported = fixture.write_file("clip.xyz", b"data");
    let value = parse(
        &tool
            .invoke(&json!({"file_path": unsupported.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], false);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("Unsupported format")
    );
    let value = parse(
        &tool
            .invoke(&json!({"file_path": "/does/not/exist.wav"}))
            .await,
    );
    assert_eq!(value["success"], false);
    assert!(value["error"].as_str().unwrap().contains("not found"));
    #[cfg(unix)]
    {
        let link = fixture.profile.join("link.wav");
        std::os::unix::fs::symlink(&audio, &link).unwrap();
        let value = parse(
            &tool
                .invoke(&json!({"file_path": link.display().to_string()}))
                .await,
        );
        assert_eq!(value["success"], false);
        assert!(value["error"].as_str().unwrap().contains("symbolic link"));
    }
    // Oversize uploads are refused before any request.
    let big = fixture.write_file("big.wav", b"");
    let file = std::fs::File::create(&big).unwrap();
    file.set_len(26 * 1024 * 1024).unwrap();
    let value = parse(
        &tool
            .invoke(&json!({"file_path": big.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], false);
    assert!(value["error"].as_str().unwrap().contains("File too large"));
    assert_eq!(calls.lock().unwrap().len(), before);
}

#[tokio::test]
async fn video_generate_fal_and_xai_loopback() {
    let (base, calls) = serve(|call| {
        if call.path.ends_with("/text-to-video") || call.path.ends_with("/image-to-video") {
            assert_eq!(header(call, "authorization"), "Key fal-video-key");
            let body = body_json(call);
            assert_eq!(body["prompt"], "a dog running");
            if call.path.ends_with("/image-to-video") {
                assert!(
                    body["image_url"]
                        .as_str()
                        .unwrap()
                        .starts_with("data:image/png;base64,")
                );
            } else {
                assert_eq!(body["duration"], "8");
                assert_eq!(body["resolution"], "720p");
            }
            return (
                200,
                json!({"video": {"url": "https://cdn.test/out.mp4"}}).to_string(),
                "application/json",
            );
        }
        if call.path == "/videos/generations" {
            assert_eq!(header(call, "authorization"), "Bearer xai-video-key");
            let body = body_json(call);
            assert_eq!(body["prompt"], "a dog running");
            assert_eq!(body["model"], "grok-imagine-video");
            assert_eq!(body["duration"], 8);
            return (
                200,
                json!({"request_id": "req-1"}).to_string(),
                "application/json",
            );
        }
        if call.path == "/videos/req-1" {
            return (
                200,
                json!({
                    "status": "done",
                    "video": {"url": "https://cdn.test/xai.mp4", "duration": 8},
                    "model": "grok-imagine-video"
                })
                .to_string(),
                "application/json",
            );
        }
        (404, "not found".to_owned(), "text/plain")
    })
    .await;
    let fixture = Fixture::new(&format!(
        "video_gen:\n  provider: fal\n  model: pixverse-v6\n  fal:\n    base_url: {base}\n"
    ));
    fixture.env("FAL_KEY", "fal-video-key");
    let tool = VideoGenerate::new(&fixture.profile);
    let value = parse(
        &tool
            .invoke(&json!({"prompt": "a dog running", "duration": 8}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["video"], "https://cdn.test/out.mp4");
    assert_eq!(value["model"], "pixverse-v6");
    assert_eq!(value["provider"], "fal");
    assert_eq!(value["modality"], "text");
    assert_eq!(
        calls.lock().unwrap()[0].path,
        "/fal-ai/pixverse/v6/text-to-video"
    );

    // Local image inlines and routes to the image-to-video endpoint.
    let local = fixture.write_file("still.png", PNG);
    let value = parse(
        &tool
            .invoke(&json!({"prompt": "a dog running", "image_url": local.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["modality"], "image");
    let last = calls.lock().unwrap().last().unwrap().path.clone();
    assert_eq!(last, "/fal-ai/pixverse/v6/image-to-video");

    // xAI async submit + poll shape.
    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!("video_gen:\n  provider: xai\n  model: grok-imagine-video\n  xai:\n    base_url: {base}\n"),
    )
    .unwrap();
    fixture.env("XAI_API_KEY", "xai-video-key");
    let value = parse(&tool.invoke(&json!({"prompt": "a dog running"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["video"], "https://cdn.test/xai.mp4");
    assert_eq!(value["provider"], "xai");
    assert_eq!(value["request_id"], "req-1");

    // Edit/extend arguments are refused by the unified surface.
    let value = parse(
        &tool
            .invoke(&json!({"prompt": "x", "video_url": "https://example.test/v.mp4"}))
            .await,
    );
    assert_eq!(value["success"], false);
    assert!(value["error"].as_str().unwrap().contains("edit/extend"));
}

type DynamicHandler = Arc<dyn Fn(&Call, &str) -> (u16, String, &'static str) + Send + Sync>;

#[derive(Clone)]
struct DynamicState {
    calls: Calls,
    base: String,
    handler: DynamicHandler,
}

async fn dynamic_handle(
    State(shared): State<DynamicState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    bytes: Bytes,
) -> (StatusCode, [(&'static str, &'static str); 1], String) {
    let call = Call {
        method: method.to_string(),
        path: uri.path().to_owned(),
        headers,
        body: bytes.to_vec(),
    };
    let (status, body, content_type) = (shared.handler)(&call, &shared.base);
    shared.calls.lock().unwrap().push(call);
    (
        StatusCode::from_u16(status).unwrap(),
        [("content-type", content_type)],
        body,
    )
}

async fn serve_dynamic<F>(handler: F) -> (String, Calls)
where
    F: Fn(&Call, &str) -> (u16, String, &'static str) + Send + Sync + 'static,
{
    let calls = Calls::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://{address}");
    let app = Router::new()
        .fallback(dynamic_handle)
        .layer(axum::extract::DefaultBodyLimit::max(32 * 1024 * 1024))
        .with_state(DynamicState {
            calls: Arc::clone(&calls),
            base: base.clone(),
            handler: Arc::new(handler) as DynamicHandler,
        });
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, calls)
}

fn test_png(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
    image_codec::RgbaImage::solid(width, height, rgba)
        .and_then(|image| image_codec::encode_png(&image))
        .unwrap()
}

fn noise_png(width: u32, height: u32) -> Vec<u8> {
    let mut state = 0x9E37_79B9u32;
    let mut pixels = Vec::with_capacity((width * height * 4) as usize);
    for _ in 0..width * height {
        state ^= state << 13;
        state ^= state >> 17;
        state ^= state << 5;
        pixels.extend_from_slice(&[state as u8, (state >> 8) as u8, (state >> 16) as u8, 255]);
    }
    let image = image_codec::RgbaImage::new(width, height, pixels).unwrap();
    image_codec::encode_png(&image).unwrap()
}

fn mp4_fixture(width: u32, height: u32, duration_seconds: u32) -> Vec<u8> {
    fn mp4_box(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&((payload.len() + 8) as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        out
    }
    let mut out = Vec::new();
    out.extend_from_slice(&mp4_box(b"ftyp", b"mp42isom"));
    let mut mvhd = vec![0u8; 100];
    mvhd[12..16].copy_from_slice(&1000u32.to_be_bytes());
    mvhd[16..20].copy_from_slice(&(duration_seconds * 1000).to_be_bytes());
    let mut tkhd = vec![0u8; 84];
    tkhd[76..80].copy_from_slice(&(width << 16).to_be_bytes());
    tkhd[80..84].copy_from_slice(&(height << 16).to_be_bytes());
    let mut stsd = vec![0u8; 20];
    stsd[12..16].copy_from_slice(b"avc1");
    let stbl = mp4_box(b"stbl", &mp4_box(b"stsd", &stsd));
    let minf = mp4_box(b"minf", &stbl);
    let mdia = mp4_box(b"mdia", &minf);
    let trak = mp4_box(b"trak", &[mp4_box(b"tkhd", &tkhd), mdia].concat());
    let mut moov_payload = mp4_box(b"mvhd", &mvhd);
    moov_payload.extend_from_slice(&trak);
    out.extend_from_slice(&mp4_box(b"moov", &moov_payload));
    out
}

fn arg_value(command: &str, prefix: &str) -> Option<String> {
    command
        .split_whitespace()
        .find_map(|token| token.strip_prefix(prefix))
        .map(|value| value.trim_matches('\'').to_owned())
}

type CommandHandler = Arc<dyn Fn(&str) -> Result<CommandOutput, CommandError> + Send + Sync>;

#[derive(Clone)]
struct FakeRunner {
    commands: Arc<Mutex<Vec<String>>>,
    handler: CommandHandler,
}

impl FakeRunner {
    fn new<F>(handler: F) -> Self
    where
        F: Fn(&str) -> Result<CommandOutput, CommandError> + Send + Sync + 'static,
    {
        Self {
            commands: Arc::new(Mutex::new(Vec::new())),
            handler: Arc::new(handler),
        }
    }

    fn commands(&self) -> Vec<String> {
        self.commands.lock().unwrap().clone()
    }
}

#[async_trait]
impl CommandRunner for FakeRunner {
    async fn run(
        &self,
        command: &str,
        _timeout: Duration,
        _env: &HashMap<String, String>,
    ) -> Result<CommandOutput, CommandError> {
        self.commands.lock().unwrap().push(command.to_owned());
        (self.handler)(command)
    }
}

struct FakeImageProvider {
    seen: Mutex<Vec<ImageGenRequest>>,
}

#[async_trait]
impl ImageGenProvider for FakeImageProvider {
    fn name(&self) -> &str {
        "fakeimg"
    }

    fn capabilities(&self) -> Value {
        json!({
            "modalities": ["text", "image"],
            "max_reference_images": 2,
            "creative_controls": ["intensity"]
        })
    }

    async fn generate(&self, request: ImageGenRequest) -> Result<Value, ProviderFailure> {
        let model = request
            .model
            .clone()
            .unwrap_or_else(|| "fake-model".to_owned());
        self.seen.lock().unwrap().push(request.clone());
        Ok(json!({
            "success": true,
            "image": format!("fake://{}", request.prompt),
            "model": model
        }))
    }
}

struct FakeVideoProvider {
    seen: Mutex<Vec<VideoGenRequest>>,
}

#[async_trait]
impl VideoGenProvider for FakeVideoProvider {
    fn name(&self) -> &str {
        "fakevid"
    }

    fn capabilities(&self) -> Value {
        json!({
            "modalities": ["text", "image"],
            "aspect_ratios": ["16:9", "1:1"],
            "resolutions": ["480p", "720p"],
            "max_duration": 12,
            "min_duration": 2,
            "max_inline_image_chars": 400_000
        })
    }

    async fn generate(&self, request: VideoGenRequest) -> Result<Value, ProviderFailure> {
        let model = request
            .model
            .clone()
            .unwrap_or_else(|| "fake-video-model".to_owned());
        self.seen.lock().unwrap().push(request.clone());
        Ok(json!({
            "success": true,
            "video": format!("fake://{}", request.prompt),
            "model": model
        }))
    }
}

struct FakeTtsProvider {
    seen: Mutex<Vec<TtsRequest>>,
}

#[async_trait]
impl TtsProvider for FakeTtsProvider {
    fn name(&self) -> &str {
        "faketts"
    }

    fn voice_compatible(&self) -> bool {
        true
    }

    async fn synthesize(&self, request: TtsRequest) -> Result<String, String> {
        self.seen.lock().unwrap().push(request.clone());
        std::fs::write(&request.output_path, b"fake-audio").map_err(|error| error.to_string())?;
        Ok(request.output_path.display().to_string())
    }
}

struct FakeSttProvider {
    seen: Mutex<Vec<SttRequest>>,
}

#[async_trait]
impl SttProvider for FakeSttProvider {
    fn name(&self) -> &str {
        "fakestt"
    }

    async fn transcribe(&self, request: SttRequest) -> Result<String, String> {
        self.seen.lock().unwrap().push(request);
        Ok("fake transcript".to_owned())
    }
}

#[tokio::test]
async fn vision_anthropic_gemini_shapes_region_crop_and_scale_note() {
    let (base, calls) = serve(|call| {
        if call.path == "/v1/messages" {
            assert_eq!(header(call, "x-api-key"), "anthropic-key");
            assert_eq!(header(call, "anthropic-version"), "2023-06-01");
            let body = body_json(call);
            assert_eq!(body["model"], "claude-test");
            assert_eq!(body["max_tokens"], 4096);
            assert_eq!(body["messages"][0]["content"][0]["type"], "text");
            let image = &body["messages"][0]["content"][1];
            assert_eq!(image["type"], "image");
            assert_eq!(image["source"]["type"], "base64");
            assert_eq!(image["source"]["media_type"], "image/png");
            let bytes = base64::Engine::decode(
                &base64::engine::general_purpose::STANDARD,
                image["source"]["data"].as_str().unwrap(),
            )
            .unwrap();
            let decoded = image_codec::decode_png(&bytes).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (50, 30));
            (
                200,
                json!({"content": [{"type": "text", "text": "anthropic answer"}]}).to_string(),
                "application/json",
            )
        } else if call.path == "/v1beta/models/gemini-test:generateContent" {
            assert_eq!(header(call, "x-goog-api-key"), "gemini-key");
            let body = body_json(call);
            let parts = &body["contents"][0]["parts"];
            assert!(parts[0]["text"].as_str().unwrap().contains("what is this?"));
            assert_eq!(parts[1]["inlineData"]["mimeType"], "image/png");
            let bytes = base64::Engine::decode(
                &base64::engine::general_purpose::STANDARD,
                parts[1]["inlineData"]["data"].as_str().unwrap(),
            )
            .unwrap();
            let decoded = image_codec::decode_png(&bytes).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (100, 50));
            (
                200,
                json!({"candidates": [{"content": {"parts": [{"text": "gemini answer"}]}}]})
                    .to_string(),
                "application/json",
            )
        } else {
            (404, "not found".to_owned(), "text/plain")
        }
    })
    .await;
    let fixture = Fixture::new(&format!(
        "auxiliary:\n  vision:\n    provider: anthropic\n    model: claude-test\n    base_url: {base}\n    api_key: anthropic-key\n"
    ));
    let image = fixture.write_file("photo.png", &test_png(100, 50, [200, 30, 30, 255]));
    let vision = VisionAnalyze::new(&fixture.profile);
    let value = parse(
        &vision
            .invoke_vision(&json!({
                "image_url": image.display().to_string(),
                "question": "what is this?",
                "region": [10, 10, 60, 40]
            }))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(
        value["analysis"],
        "[Analysis was performed on a cropped region of the original image starting at offset (10, 10); coordinates are relative to that crop origin — add the offset to map back to the full image.] anthropic answer"
    );
    assert!(
        value["scale_note"]
            .as_str()
            .unwrap()
            .contains("offset (10, 10)")
    );

    // Zero-area region names the real dimensions before any provider call.
    let before = calls.lock().unwrap().len();
    let value = parse(
        &vision
            .invoke_vision(&json!({
                "image_url": image.display().to_string(),
                "question": "zoom",
                "region": [500, 500, 600, 600]
            }))
            .await,
    );
    assert_eq!(value["success"], false);
    let error = value["error"].as_str().unwrap();
    assert!(error.contains("100x50"), "{error}");
    assert_eq!(calls.lock().unwrap().len(), before);

    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "auxiliary:\n  vision:\n    provider: gemini\n    model: gemini-test\n    base_url: {base}\n    api_key: gemini-key\n"
        ),
    )
    .unwrap();
    let value = parse(
        &vision
            .invoke_vision(&json!({
                "image_url": image.display().to_string(),
                "question": "what is this?"
            }))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["analysis"], "gemini answer");
}

#[tokio::test]
async fn video_analyze_metadata_and_frame_extraction_fixture() {
    let (base, calls) = serve(|call| {
        assert_eq!(call.path, "/chat/completions");
        let body = body_json(call);
        let content = body["messages"][0]["content"].as_array().unwrap();
        assert_eq!(content[0]["type"], "text");
        assert_eq!(content.len(), 3, "{body}");
        for part in &content[1..] {
            assert_eq!(part["type"], "image_url");
            let url = part["image_url"]["url"].as_str().unwrap();
            assert!(url.starts_with("data:image/png;base64,"), "{url}");
            let bytes = base64::Engine::decode(
                &base64::engine::general_purpose::STANDARD,
                url.split_once(',').unwrap().1,
            )
            .unwrap();
            let decoded = image_codec::decode_png(&bytes).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (4, 4));
        }
        (
            200,
            json!({"choices": [{"message": {"content": "frames answer"}}]}).to_string(),
            "application/json",
        )
    })
    .await;
    let fixture = Fixture::new(&format!(
        "auxiliary:\n  vision:\n    provider: openai\n    model: vision-model\n    base_url: {base}\n    api_key: vision-key\n"
    ));
    let video = fixture.write_file("clip.mp4", &mp4_fixture(1920, 1080, 5));
    let png = test_png(4, 4, [10, 20, 30, 255]);
    let runner = FakeRunner::new(move |command| {
        let output = command
            .split_whitespace()
            .last()
            .unwrap_or("")
            .trim_matches('\'');
        std::fs::write(output, &png).unwrap();
        Ok(CommandOutput::default())
    });
    let vision = VisionAnalyze::new(&fixture.profile).with_command_runner(Arc::new(runner.clone()));
    let value = parse(
        &vision
            .invoke_video(&json!({
                "video_url": video.display().to_string(),
                "question": "what happens?",
                "frame_count": 2
            }))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["analysis"], "frames answer");
    assert_eq!(value["media"]["metadata"]["container"], "mp4");
    assert_eq!(value["media"]["metadata"]["duration_seconds"], 5.0);
    assert_eq!(value["media"]["metadata"]["width"], 1920);
    assert_eq!(value["media"]["metadata"]["height"], 1080);
    assert_eq!(value["media"]["frames"], 2);
    assert_eq!(runner.commands().len(), 2);
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn media_provider_registry_plugin_discovery_and_fake_dispatch() {
    let fixture = Fixture::new(
        "plugins:\n  enabled: [image_gen/fakeimg, video_gen/fakevid, tts/faketts, stt/fakestt]\nimage_gen:\n  provider: fakeimg\nvideo_gen:\n  provider: fakevid\n  model: vid-model\ntts:\n  provider: faketts\nstt:\n  provider: fakestt\n",
    );
    for (category, name) in [
        ("image_gen", "fakeimg"),
        ("video_gen", "fakevid"),
        ("tts", "faketts"),
        ("stt", "fakestt"),
    ] {
        let dir = fixture.profile.join("plugins").join(category).join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("plugin.yaml"),
            format!("name: {name}\nversion: 1.0.0\ndescription: Fake {category} backend\nkind: backend\n"),
        )
        .unwrap();
    }
    let discovered: Vec<DiscoveredMediaPlugin> =
        hermes_tools::media_providers::discover_media_plugins(&fixture.profile);
    assert_eq!(discovered.len(), 4);
    assert!(discovered.iter().all(|plugin| plugin.enabled));
    assert!(
        discovered
            .iter()
            .any(|plugin| { plugin.kind == MediaPluginKind::ImageGen && plugin.name == "fakeimg" })
    );
    assert!(hermes_tools::media_providers::enabled_media_plugin(
        &fixture.profile,
        MediaPluginKind::Tts,
        "faketts"
    ));

    let image_provider = Arc::new(FakeImageProvider {
        seen: Mutex::new(Vec::new()),
    });
    let video_provider = Arc::new(FakeVideoProvider {
        seen: Mutex::new(Vec::new()),
    });
    let tts_provider = Arc::new(FakeTtsProvider {
        seen: Mutex::new(Vec::new()),
    });
    let stt_provider = Arc::new(FakeSttProvider {
        seen: Mutex::new(Vec::new()),
    });
    let registry = Arc::new(MediaProviderRegistry::new());
    registry
        .register_image_provider(Arc::clone(&image_provider) as Arc<dyn ImageGenProvider>)
        .unwrap();
    registry
        .register_video_provider(Arc::clone(&video_provider) as Arc<dyn VideoGenProvider>)
        .unwrap();
    registry
        .register_tts_provider(Arc::clone(&tts_provider) as Arc<dyn TtsProvider>)
        .unwrap();
    registry
        .register_stt_provider(Arc::clone(&stt_provider) as Arc<dyn SttProvider>)
        .unwrap();

    let image = ImageGenerate::new(&fixture.profile).with_providers(Arc::clone(&registry));
    let value = parse(
        &image
            .invoke(&json!({
                "prompt": "draw cat",
                "aspect_ratio": "square",
                "intensity": 80,
                "creativity": "raw"
            }))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "fakeimg");
    assert_eq!(value["image"], "fake://draw cat");
    assert_eq!(value["aspect_ratio"], "square");
    {
        let seen = image_provider.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(
            seen[0].controls.as_ref().unwrap().get("intensity"),
            Some(&json!(80))
        );
        assert!(
            !seen[0]
                .controls
                .as_ref()
                .unwrap()
                .contains_key("creativity")
        );
    }
    let definition = image.definition();
    let properties = &definition["parameters"]["properties"];
    assert!(properties.get("intensity").is_some(), "{definition}");
    assert!(properties.get("creativity").is_none(), "{definition}");
    assert!(properties.get("image_url").is_some(), "{definition}");
    assert_eq!(properties["reference_image_urls"]["maxItems"], 2);

    let video = VideoGenerate::new(&fixture.profile).with_providers(Arc::clone(&registry));
    let still = fixture.write_file("still.png", &noise_png(400, 400));
    let value = parse(
        &video
            .invoke(&json!({
                "prompt": "a dog running",
                "duration": 5,
                "image_url": still.display().to_string()
            }))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "fakevid");
    assert_eq!(value["model"], "vid-model");
    {
        let seen = video_provider.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        let image_url = seen[0].image_url.as_deref().unwrap();
        assert!(image_url.starts_with("data:image/png;base64,"));
        assert!(image_url.len() <= 400_000, "len={}", image_url.len());
        assert_eq!(seen[0].duration, Some(5));
    }

    let output = fixture.profile.join("fake-tts.mp3");
    let tts = TextToSpeech::new(&fixture.profile).with_providers(Arc::clone(&registry));
    let value = parse(
        &tts.invoke(&json!({"text": "hello", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "faketts");
    assert_eq!(value["voice_compatible"], true);
    assert!(
        value["media_tag"]
            .as_str()
            .unwrap()
            .starts_with("[[audio_as_voice]]\nMEDIA:")
    );
    assert_eq!(std::fs::read(&output).unwrap(), b"fake-audio");
    assert_eq!(tts_provider.seen.lock().unwrap().len(), 1);

    let audio = fixture.write_file("clip.wav", b"RIFF\x24\x00\x00\x00WAVEfmt ");
    let stt = TranscribeAudio::new(&fixture.profile).with_providers(Arc::clone(&registry));
    let value = parse(
        &stt.invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "fake transcript");
    assert_eq!(value["provider"], "fakestt");
    assert_eq!(stt_provider.seen.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn managed_fal_gateway_routing_retry_errors_and_strict_selection() {
    let (base, calls) = serve_sequence(vec![
        (
            429,
            r#"{"error":{"code":"RATE_LIMIT_EXCEEDED","retryAfter":0}}"#.to_owned(),
            "application/json",
        ),
        (
            200,
            json!({"images": [{"url": "https://cdn.test/out.png", "width": 512, "height": 512}]})
                .to_string(),
            "application/json",
        ),
        (
            409,
            json!({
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
            })
            .to_string(),
            "application/json",
        ),
        (403, "{}".to_owned(), "application/json"),
    ])
    .await;
    let fixture = Fixture::new("image_gen:\n  provider: nous\n");
    fixture.env("TOOL_GATEWAY_USER_TOKEN", "nous-token");
    fixture.env("FAL_QUEUE_GATEWAY_URL", &base);
    let tool =
        ImageGenerate::new(&fixture.profile).with_managed_gateway(Arc::new(EnvManagedGateway));
    let value = parse(&tool.invoke(&json!({"prompt": "a cat"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["image"], "https://cdn.test/out.png");
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].path, "/fal-ai/flux-2/klein/9b");
        assert_eq!(header(&calls[0], "authorization"), "Key nous-token");
        let first_key = header(&calls[0], "x-idempotency-key");
        let second_key = header(&calls[1], "x-idempotency-key");
        assert!(!first_key.is_empty());
        assert_ne!(first_key, second_key);
    }

    let value = parse(&tool.invoke(&json!({"prompt": "billing"})).await);
    assert_eq!(value["success"], false, "{value}");
    let error = value["error"].as_str().unwrap();
    assert!(error.contains("Charge authorization failed"), "{error}");
    assert!(error.contains("BILLING_ERROR"), "{error}");
    assert!(error.contains("unsupported_pricing_meter"), "{error}");
    assert!(!error.contains("may not yet be enabled"), "{error}");

    let value = parse(&tool.invoke(&json!({"prompt": "forbidden"})).await);
    assert_eq!(value["success"], false, "{value}");
    let error = value["error"].as_str().unwrap();
    assert!(error.contains("FAL_KEY"), "{error}");
    assert!(
        error.contains("Nous Tool Gateway is unavailable"),
        "{error}"
    );

    // Strict direct selection without a key never falls through to the managed gateway.
    let direct = Fixture::new(
        "image_gen:\n  provider: fal\n  fal:\n    base_url: https://fal.example.invalid\n",
    );
    direct.env("TOOL_GATEWAY_USER_TOKEN", "nous-token");
    let tool =
        ImageGenerate::new(&direct.profile).with_managed_gateway(Arc::new(EnvManagedGateway));
    let value = parse(&tool.invoke(&json!({"prompt": "x"})).await);
    assert_eq!(value["success"], false);
    let error = value["error"].as_str().unwrap();
    assert!(
        error.contains("image_gen is configured to use fal"),
        "{error}"
    );
    assert!(error.contains("FAL_KEY is not set"), "{error}");

    // Strict managed selection without gateway credentials fails with the selection error.
    let unavailable = Fixture::new("image_gen:\n  provider: nous\n");
    let tool = ImageGenerate::new(&unavailable.profile);
    let value = parse(&tool.invoke(&json!({"prompt": "x"})).await);
    assert_eq!(value["success"], false);
    let error = value["error"].as_str().unwrap();
    assert!(
        error.contains("image_gen is configured to use nous"),
        "{error}"
    );
    assert!(error.contains("hermes tools"), "{error}");

    // Video managed FAL selection routes through the same queue gateway.
    let (video_base, video_calls) = serve(|call| {
        assert_eq!(call.path, "/fal-ai/pixverse/v6/text-to-video");
        assert_eq!(header(call, "authorization"), "Key nous-token");
        (
            200,
            json!({"video": {"url": "https://cdn.test/video.mp4"}}).to_string(),
            "application/json",
        )
    })
    .await;
    let video_fixture = Fixture::new("video_gen:\n  provider: nous\n  model: pixverse-v6\n");
    video_fixture.env("TOOL_GATEWAY_USER_TOKEN", "nous-token");
    video_fixture.env("FAL_QUEUE_GATEWAY_URL", &video_base);
    let video = VideoGenerate::new(&video_fixture.profile)
        .with_managed_gateway(Arc::new(EnvManagedGateway));
    let value = parse(&video.invoke(&json!({"prompt": "a dog"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["video"], "https://cdn.test/video.mp4");
    assert_eq!(video_calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn command_edge_and_local_speech_providers_with_fake_runner() {
    let runner = FakeRunner::new(|command| {
        if let Some(out_dir) = arg_value(command, "--outdir=") {
            std::fs::create_dir_all(&out_dir).unwrap();
            std::fs::write(
                std::path::Path::new(&out_dir).join("transcript.txt"),
                "local transcript",
            )
            .unwrap();
            return Ok(CommandOutput::default());
        }
        if let Some(output) = arg_value(command, "--out=") {
            let bytes = if command.starts_with("fake-edge") {
                b"edge-audio".as_slice()
            } else if command.starts_with("fake-stt") {
                b"command transcript".as_slice()
            } else {
                b"cmd-audio".as_slice()
            };
            std::fs::write(output, bytes).unwrap();
            return Ok(CommandOutput::default());
        }
        Ok(CommandOutput::default())
    });
    let fixture = Fixture::new(
        "tts:\n  provider: py-copy\n  providers:\n    py-copy:\n      type: command\n      command: \"fake-tts --out={output_path} --voice={voice}\"\n      output_format: mp3\n      voice_compatible: true\n      voice: narrator\n",
    );
    let output = fixture.profile.join("cmd.mp3");
    let tts = TextToSpeech::new(&fixture.profile).with_command_runner(Arc::new(runner.clone()));
    let value = parse(
        &tts.invoke(&json!({"text": "hello world", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "py-copy");
    assert_eq!(value["voice_compatible"], true);
    assert!(
        value["media_tag"]
            .as_str()
            .unwrap()
            .starts_with("[[audio_as_voice]]\nMEDIA:")
    );
    assert_eq!(std::fs::read(&output).unwrap(), b"cmd-audio");
    let command = runner.commands().last().unwrap().clone();
    assert!(command.contains("--voice=narrator"), "{command}");
    assert!(
        !command.contains(&output.display().to_string()),
        "model output path must not reach the shell: {command}"
    );

    // Edge TTS command provider (the port's bounded pure-Rust/command seam for the default engine).
    let edge_fixture = Fixture::new(
        "tts:\n  provider: edge\n  edge:\n    command: \"fake-edge --out={output_path} --voice={voice} --speed={speed}\"\n    voice: en-US-JennyNeural\n",
    );
    let edge_output = edge_fixture.profile.join("edge.mp3");
    let edge =
        TextToSpeech::new(&edge_fixture.profile).with_command_runner(Arc::new(runner.clone()));
    let value = parse(
        &edge
            .invoke(&json!({"text": "hello", "output_path": edge_output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "edge");
    assert_eq!(std::fs::read(&edge_output).unwrap(), b"edge-audio");
    let edge_command = runner.commands().last().unwrap().clone();
    assert!(
        edge_command.contains("--voice=en-US-JennyNeural"),
        "{edge_command}"
    );

    // Command STT provider.
    let stt_fixture = Fixture::new(
        "stt:\n  provider: fake-stt\n  providers:\n    fake-stt:\n      type: command\n      command: \"fake-stt --in={input_path} --out={output_path} --lang={language} --model={model}\"\n      language: es\n",
    );
    let audio = stt_fixture.write_file("clip.wav", b"RIFF\x24\x00\x00\x00WAVEfmt ");
    let stt =
        TranscribeAudio::new(&stt_fixture.profile).with_command_runner(Arc::new(runner.clone()));
    let value = parse(
        &stt.invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "fake-stt");
    assert_eq!(value["transcript"], "command transcript");
    let stt_command = runner.commands().last().unwrap().clone();
    assert!(stt_command.contains("--lang=es"), "{stt_command}");
    assert!(stt_command.contains("--in="), "{stt_command}");

    // Local command STT path (HERMES_LOCAL_STT_COMMAND).
    let local_fixture = Fixture::new("stt:\n  provider: local_command\n");
    local_fixture.env(
        "HERMES_LOCAL_STT_COMMAND",
        "fake-local --in={input_path} --outdir={output_dir} --lang={language} --model={model}",
    );
    let audio = local_fixture.write_file("local.wav", b"RIFF\x24\x00\x00\x00WAVEfmt ");
    let local =
        TranscribeAudio::new(&local_fixture.profile).with_command_runner(Arc::new(runner.clone()));
    let value = parse(
        &local
            .invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "local_command");
    assert_eq!(value["transcript"], "local transcript");
    let local_command = runner.commands().last().unwrap().clone();
    assert!(local_command.contains("--lang=en"), "{local_command}");
    assert!(local_command.contains("--model=base"), "{local_command}");
}

#[tokio::test]
async fn mistral_and_deepinfra_speech_wire_subsets() {
    let (base, calls) = serve(|call| match call.path.as_str() {
        "/v1/audio/speech" => {
            assert_eq!(header(call, "authorization"), "Bearer mistral-key");
            let body = body_json(call);
            assert_eq!(body["model"], "voxtral-mini-tts-2603");
            assert_eq!(body["input"], "hello");
            assert_eq!(body["voice_id"], "c69964a6-ab8b-4f8a-9465-ec0925096ec8");
            assert_eq!(body["response_format"], "mp3");
            (
                200,
                json!({"audio_data": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, b"mistral-audio")})
                    .to_string(),
                "application/json",
            )
        }
        "/deepinfra/models" => {
            assert_eq!(header(call, "authorization"), "Bearer deepinfra-key");
            (
                200,
                json!({"data": [
                    {"id": "vendor/chat", "metadata": {"tags": ["chat"]}},
                    {"id": "deepinfra/tts", "metadata": {"tags": ["tts"]}},
                    {"id": "deepinfra/stt", "metadata": {"tags": ["stt"]}},
                    {"id": "vendor/stub", "metadata": null}
                ]})
                .to_string(),
                "application/json",
            )
        }
        "/deepinfra/audio/speech" => {
            assert_eq!(header(call, "authorization"), "Bearer deepinfra-key");
            let body = body_json(call);
            let model = body["model"].as_str().unwrap();
            assert!(
                matches!(model, "chatterbox" | "deepinfra/tts"),
                "{model}"
            );
            assert_eq!(body["voice"], "default");
            assert_eq!(body["input"], "hello");
            assert_eq!(body["response_format"], "mp3");
            (200, "deepinfra-audio".to_owned(), "audio/mpeg")
        }
        "/deepinfra/audio/transcriptions" => {
            assert_eq!(header(call, "authorization"), "Bearer deepinfra-key");
            let body = body_text(call);
            assert!(body.contains("deepinfra/stt"), "{body}");
            assert!(body.contains("name=\"file\""), "{body}");
            (
                200,
                json!({"text": "deepinfra transcript"}).to_string(),
                "application/json",
            )
        }
        other => panic!("unexpected path {other}"),
    })
    .await;
    let fixture = Fixture::new(&format!(
        "tts:\n  provider: mistral\n  mistral:\n    base_url: {base}\n"
    ));
    fixture.env("MISTRAL_API_KEY", "mistral-key");
    fixture.env("DEEPINFRA_API_KEY", "deepinfra-key");
    let tool = TextToSpeech::new(&fixture.profile);
    let output = fixture.profile.join("mistral.mp3");
    let value = parse(
        &tool
            .invoke(&json!({"text": "hello", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "mistral");
    assert_eq!(std::fs::read(&output).unwrap(), b"mistral-audio");

    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "tts:\n  provider: deepinfra\n  deepinfra:\n    model: chatterbox\n    base_url: {base}/deepinfra\n"
        ),
    )
    .unwrap();
    let output = fixture.profile.join("deepinfra.mp3");
    let value = parse(
        &tool
            .invoke(&json!({"text": "hello", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "deepinfra");
    assert_eq!(std::fs::read(&output).unwrap(), b"deepinfra-audio");

    // Missing model resolves the first `tts`-tagged live catalog model (tags filter).
    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!("tts:\n  provider: deepinfra\n  deepinfra:\n    base_url: {base}/deepinfra\n"),
    )
    .unwrap();
    let output = fixture.profile.join("deepinfra-live.mp3");
    let value = parse(
        &tool
            .invoke(&json!({"text": "hello", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(std::fs::read(&output).unwrap(), b"deepinfra-audio");

    // Empty/unreachable catalog keeps the honest no-model error.
    let unreachable = Fixture::new(
        "tts:\n  provider: deepinfra\n  deepinfra:\n    base_url: http://127.0.0.1:9/deepinfra-missing\n",
    );
    unreachable.env("DEEPINFRA_API_KEY", "deepinfra-key");
    let value = parse(
        &TextToSpeech::new(&unreachable.profile)
            .invoke(&json!({"text": "hello", "output_path": unreachable.profile.join("none.mp3").display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], false);
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("No DeepInfra TTS model available")
    );

    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!("stt:\n  provider: deepinfra\n  deepinfra:\n    base_url: {base}/deepinfra\n"),
    )
    .unwrap();
    let audio = fixture.write_file("clip.wav", b"RIFF\x24\x00\x00\x00WAVEfmt ");
    let stt = TranscribeAudio::new(&fixture.profile);
    let value = parse(
        &stt.invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "deepinfra transcript");
    assert_eq!(value["provider"], "deepinfra");
    // mistral speech + pinned deepinfra speech + one cached catalog fetch + live tts + live stt.
    assert_eq!(calls.lock().unwrap().len(), 5);
    let catalog_calls = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.path == "/deepinfra/models")
        .count();
    assert_eq!(catalog_calls, 1);
}

#[tokio::test]
async fn managed_openai_audio_gateway_for_tts_and_stt() {
    let (base, calls) = serve(|call| match call.path.as_str() {
        "/v1/audio/speech" => {
            assert_eq!(header(call, "authorization"), "Bearer nous-token");
            let body = body_json(call);
            assert_eq!(body["model"], "gpt-4o-mini-tts");
            assert_eq!(body["input"], "hello gateway");
            (200, "gateway-audio".to_owned(), "audio/mpeg")
        }
        "/v1/audio/transcriptions" => {
            assert_eq!(header(call, "authorization"), "Bearer nous-token");
            assert!(body_text(call).contains("whisper-1"));
            (200, "gateway transcript".to_owned(), "text/plain")
        }
        other => panic!("unexpected path {other}"),
    })
    .await;
    let fixture = Fixture::new("tts:\n  provider: nous\nstt:\n  provider: nous\n");
    fixture.env("TOOL_GATEWAY_USER_TOKEN", "nous-token");
    fixture.env("OPENAI_AUDIO_GATEWAY_URL", &base);
    fixture.env("OPENAI_API_KEY", "direct-key-must-be-ignored");
    let tts = TextToSpeech::new(&fixture.profile).with_managed_gateway(Arc::new(EnvManagedGateway));
    let output = fixture.profile.join("gateway.mp3");
    let value = parse(
        &tts.invoke(&json!({"text": "hello gateway", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(std::fs::read(&output).unwrap(), b"gateway-audio");
    let audio = fixture.write_file("clip.wav", b"RIFF\x24\x00\x00\x00WAVEfmt ");
    let stt =
        TranscribeAudio::new(&fixture.profile).with_managed_gateway(Arc::new(EnvManagedGateway));
    let value = parse(
        &stt.invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "gateway transcript");
    assert_eq!(calls.lock().unwrap().len(), 2);

    let unavailable = Fixture::new("tts:\n  provider: nous\n");
    let tts =
        TextToSpeech::new(&unavailable.profile).with_managed_gateway(Arc::new(EnvManagedGateway));
    let value = parse(&tts.invoke(&json!({"text": "hello"})).await);
    assert_eq!(value["success"], false);
    let error = value["error"].as_str().unwrap();
    assert!(error.contains("tts is configured to use nous"), "{error}");
    assert!(error.contains("hermes tools"), "{error}");
}

#[tokio::test]
async fn image_generate_fits_fal_inline_budget_by_downscaling_sources() {
    let (base, calls) = serve(|call| {
        assert_eq!(call.path, "/fal-ai/gpt-image-1.5/edit");
        let body = body_json(call);
        let urls = body["image_urls"].as_array().unwrap();
        let total: usize = urls.iter().map(|url| url.as_str().unwrap().len()).sum();
        assert!(total <= 3_500_000, "inline total {total}");
        for url in urls {
            let text = url.as_str().unwrap();
            assert!(text.starts_with("data:image/png;base64,"));
            let bytes = base64::Engine::decode(
                &base64::engine::general_purpose::STANDARD,
                text.split_once(',').unwrap().1,
            )
            .unwrap();
            let decoded = image_codec::decode_png(&bytes).unwrap();
            assert!(decoded.width() < 600 && decoded.height() < 600);
        }
        (
            200,
            json!({"images": [{"url": "https://cdn.test/budget.png"}]}).to_string(),
            "application/json",
        )
    })
    .await;
    let fixture = Fixture::new(&format!(
        "image_gen:\n  provider: fal\n  model: fal-ai/gpt-image-1.5\n  fal:\n    base_url: {base}\n"
    ));
    fixture.env("FAL_KEY", "fal-test");
    let a = fixture.write_file("a.png", &noise_png(600, 600));
    let b = fixture.write_file("b.png", &noise_png(600, 600));
    let c = fixture.write_file("c.png", &noise_png(600, 600));
    let tool = ImageGenerate::new(&fixture.profile);
    let value = parse(
        &tool
            .invoke(&json!({
                "prompt": "combine these",
                "image_url": a.display().to_string(),
                "reference_image_urls": [b.display().to_string(), c.display().to_string()]
            }))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["modality"], "image");
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn tools_toolset_wiring_injects_media_provider_seams() {
    let fixture = Fixture::new("image_gen:\n  provider: fakeimg\ntts:\n  provider: faketts\n");
    let registry = Arc::new(MediaProviderRegistry::new());
    registry
        .register_image_provider(Arc::new(FakeImageProvider {
            seen: Mutex::new(Vec::new()),
        }))
        .unwrap();
    registry
        .register_tts_provider(Arc::new(FakeTtsProvider {
            seen: Mutex::new(Vec::new()),
        }))
        .unwrap();
    let tools = Tools::new(
        false,
        &[Toolset::IMAGE_GEN, Toolset::TTS],
        None,
        &fixture.profile,
    )
    .with_media_providers(Arc::clone(&registry))
    .with_media_command_runner(Arc::new(FakeRunner::new(|_| Ok(CommandOutput::default()))));
    let definitions = tools.definitions().unwrap();
    let image = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "image_generate")
        .unwrap();
    assert!(
        image["function"]["parameters"]["properties"]
            .get("image_url")
            .is_some(),
        "external provider capabilities should drive dynamic schema"
    );
    assert!(
        definitions
            .iter()
            .any(|definition| definition["function"]["name"] == "text_to_speech")
    );
    let _ = &fixture;
}

#[tokio::test]
async fn fal_and_xai_video_outputs_download_locally_when_enabled() {
    let (base, calls) =
        serve_dynamic(
            |call, base| match (call.method.as_str(), call.path.as_str()) {
                ("POST", "/fal-ai/pixverse/v6/text-to-video") => (
                    200,
                    json!({"video": {"url": format!("{base}/files/fal.mp4")}}).to_string(),
                    "application/json",
                ),
                ("GET", "/files/fal.mp4") => (200, "fal-video-bytes".to_owned(), "video/mp4"),
                ("POST", "/videos/generations") => (
                    200,
                    json!({"request_id": "req-dl"}).to_string(),
                    "application/json",
                ),
                ("GET", "/videos/req-dl") => (
                    200,
                    json!({
                        "status": "done",
                        "video": {"url": format!("{base}/files/xai.mp4"), "duration": 8},
                        "model": "grok-imagine-video"
                    })
                    .to_string(),
                    "application/json",
                ),
                ("GET", "/files/xai.mp4") => (200, "xai-video-bytes".to_owned(), "video/mp4"),
                (_, other) => (404, format!("not found: {other}"), "text/plain"),
            },
        )
        .await;
    let fixture = Fixture::new(&format!(
        "security:\n  allow_private_urls: true\nvideo_gen:\n  provider: fal\n  model: pixverse-v6\n  fal:\n    base_url: {base}\n"
    ));
    fixture.env("FAL_KEY", "fal-video-key");
    let tool = VideoGenerate::new(&fixture.profile);
    let value = parse(&tool.invoke(&json!({"prompt": "a dog running"})).await);
    assert_eq!(value["success"], true, "{value}");
    let saved = PathBuf::from(value["video"].as_str().unwrap());
    let cache = std::fs::canonicalize(fixture.profile.join("cache/generated/videos")).unwrap();
    assert!(
        saved.starts_with(&cache),
        "{} not under {}",
        saved.display(),
        cache.display()
    );
    assert_eq!(std::fs::read(&saved).unwrap(), b"fal-video-bytes");

    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "security:\n  allow_private_urls: true\nvideo_gen:\n  provider: xai\n  model: grok-imagine-video\n  xai:\n    base_url: {base}\n"
        ),
    )
    .unwrap();
    fixture.env("XAI_API_KEY", "xai-video-key");
    let value = parse(&tool.invoke(&json!({"prompt": "a dog running"})).await);
    assert_eq!(value["success"], true, "{value}");
    let saved = PathBuf::from(value["video"].as_str().unwrap());
    assert!(
        saved.starts_with(&cache),
        "{} not under {}",
        saved.display(),
        cache.display()
    );
    assert_eq!(std::fs::read(&saved).unwrap(), b"xai-video-bytes");
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.path == "/files/fal.mp4")
    );
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.path == "/files/xai.mp4")
    );
}

#[tokio::test]
async fn vision_task_max_tokens_is_forwarded_on_every_wire_shape() {
    let (base, calls) = serve(|call| {
        if call.path == "/v1/messages" {
            (
                200,
                json!({"content": [{"type": "text", "text": "anthropic ok"}]}).to_string(),
                "application/json",
            )
        } else if call.path.starts_with("/v1beta/models/") {
            (
                200,
                json!({"candidates": [{"content": {"parts": [{"text": "gemini ok"}]}}]})
                    .to_string(),
                "application/json",
            )
        } else {
            (
                200,
                json!({"choices": [{"message": {"content": "openai ok"}}]}).to_string(),
                "application/json",
            )
        }
    })
    .await;
    let fixture = Fixture::new(&format!(
        "auxiliary:\n  vision:\n    provider: openai\n    model: vision-model\n    base_url: {base}\n    api_key: vision-key\n    max_tokens: 123\n"
    ));
    let image = fixture.write_file("pixel.png", PNG);
    let vision = VisionAnalyze::new(&fixture.profile);
    let value = parse(
        &vision
            .invoke_vision(&json!({"image_url": image.display().to_string(), "question": "q"}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(body_json(&calls.lock().unwrap()[0])["max_tokens"], 123);

    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "auxiliary:\n  vision:\n    provider: anthropic\n    model: claude-test\n    base_url: {base}\n    api_key: vision-key\n    max_tokens: 77\n"
        ),
    )
    .unwrap();
    let value = parse(
        &vision
            .invoke_vision(&json!({"image_url": image.display().to_string(), "question": "q"}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(body_json(&calls.lock().unwrap()[1])["max_tokens"], 77);

    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "auxiliary:\n  vision:\n    provider: gemini\n    model: gemini-test\n    base_url: {base}\n    api_key: vision-key\n    max_tokens: 88\n"
        ),
    )
    .unwrap();
    let value = parse(
        &vision
            .invoke_vision(&json!({"image_url": image.display().to_string(), "question": "q"}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(
        body_json(&calls.lock().unwrap()[2])["generationConfig"]["maxOutputTokens"],
        88
    );
}

#[tokio::test]
async fn managed_krea_gateway_payload_and_fal_fallback_with_fake_api() {
    let (base, calls) = serve_dynamic(|call, _base| {
        if call.path == "/generate/image/krea/krea-3" {
            let body = body_json(call);
            assert_eq!(header(call, "authorization"), "Bearer nous-token");
            assert!(!header(call, "x-idempotency-key").is_empty());
            if body["prompt"] == "fallback" {
                return (
                    429,
                    json!({"error": {"message": "shared key concurrency cap"}}).to_string(),
                    "application/json",
                );
            }
            assert_eq!(body["prompt"], "a cat");
            assert_eq!(body["aspect_ratio"], "16:9");
            assert_eq!(body["resolution"], "1K");
            assert_eq!(body["thinking_mode"], "fast");
            return (
                200,
                json!({"job_id": "kjob-1"}).to_string(),
                "application/json",
            );
        }
        if call.path == "/jobs/kjob-1" {
            assert_eq!(header(call, "authorization"), "Bearer nous-token");
            return (
                200,
                json!({
                    "status": "completed",
                    "result": {"urls": ["https://cdn.test/krea.png"]},
                    "completed_at": "2026-01-01T00:00:00Z"
                })
                .to_string(),
                "application/json",
            );
        }
        if call.path == "/fal-ai/flux-2/klein/9b" {
            let body = body_json(call);
            assert_eq!(header(call, "authorization"), "Key nous-token");
            assert_eq!(body["prompt"], "fallback");
            return (
                200,
                json!({"images": [{"url": "https://cdn.test/fal-fallback.png"}]}).to_string(),
                "application/json",
            );
        }
        (404, "not found".to_owned(), "text/plain")
    })
    .await;
    let fixture = Fixture::new(
        "image_gen:\n  provider: nous\n  model: krea-3\n  krea:\n    fallback_to_fal: true\n",
    );
    fixture.env("TOOL_GATEWAY_USER_TOKEN", "nous-token");
    fixture.env("KREA_GATEWAY_URL", &base);
    fixture.env("FAL_QUEUE_GATEWAY_URL", &base);
    let tool = ImageGenerate::new(&fixture.profile);
    let value = parse(
        &tool
            .invoke(&json!({"prompt": "a cat", "aspect_ratio": "landscape"}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "krea");
    assert_eq!(value["image"], "https://cdn.test/krea.png");
    assert_eq!(value["job_id"], "kjob-1");
    assert_eq!(value["model"], "krea-3");
    assert_eq!(value["managed"], true);

    let fallback = parse(&tool.invoke(&json!({"prompt": "fallback"})).await);
    assert_eq!(fallback["success"], true, "{fallback}");
    assert_eq!(fallback["provider"], "fal");
    assert_eq!(fallback["model"], "fal-ai/flux-2/klein/9b");
    assert_eq!(fallback["image"], "https://cdn.test/fal-fallback.png");
    assert_eq!(fallback["fallback_from"], "krea");
    assert!(
        fallback["fallback_reason"]
            .as_str()
            .unwrap()
            .contains("Krea gateway rejected"),
        "{fallback}"
    );
    assert!(
        fallback["note"]
            .as_str()
            .unwrap()
            .contains("Krea was unavailable"),
        "{fallback}"
    );

    let disabled = Fixture::new(
        "image_gen:\n  provider: nous\n  model: krea-3\n  krea:\n    fallback_to_fal: false\n",
    );
    disabled.env("TOOL_GATEWAY_USER_TOKEN", "nous-token");
    disabled.env("KREA_GATEWAY_URL", &base);
    disabled.env("FAL_QUEUE_GATEWAY_URL", &base);
    let tool = ImageGenerate::new(&disabled.profile);
    let before_fal = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.path.starts_with("/fal-ai/"))
        .count();
    let value = parse(&tool.invoke(&json!({"prompt": "fallback"})).await);
    assert_eq!(value["success"], false, "{value}");
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("Nous Subscription Krea gateway rejected 'krea-3'"),
        "{value}"
    );
    let after_fal = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.path.starts_with("/fal-ai/"))
        .count();
    assert_eq!(before_fal, after_fal, "fallback disabled must not call FAL");
}

#[tokio::test]
async fn local_tts_stt_runtime_seams_and_xai_tag_rewrite_fallbacks() {
    let runner = FakeRunner::new(|command| {
        if let Some(out_dir) = arg_value(command, "--outdir=") {
            std::fs::create_dir_all(&out_dir).unwrap();
            std::fs::write(
                std::path::Path::new(&out_dir).join("transcript.txt"),
                "local whisper transcript",
            )
            .unwrap();
            return Ok(CommandOutput::default());
        }
        if let Some(output) = arg_value(command, "--out=") {
            std::fs::write(output, b"local-runtime-audio").unwrap();
            return Ok(CommandOutput::default());
        }
        Ok(CommandOutput::default())
    });
    let fixture = Fixture::new(
        "tts:\n  provider: piper\n  piper:\n    command: \"fake-piper --out={output_path} --text={text} --voice={voice}\"\n    voice: en_US-lessac-medium\n",
    );
    let output = fixture.profile.join("piper.mp3");
    let tts = TextToSpeech::new(&fixture.profile).with_command_runner(Arc::new(runner.clone()));
    let value = parse(
        &tts.invoke(&json!({"text": "hello local", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "piper");
    assert_eq!(std::fs::read(&output).unwrap(), b"local-runtime-audio");
    let command = runner.commands().last().unwrap().clone();
    assert!(command.contains("--voice=en_US-lessac-medium"), "{command}");
    assert!(command.contains("--text="), "{command}");
    assert!(command.contains("hello local"), "{command}");
    assert!(
        !command.contains(&output.display().to_string()),
        "{command}"
    );

    std::fs::write(
        fixture.profile.join("config.yaml"),
        "tts:\n  provider: neutts\n  neutts:\n    command: \"fake-neutts --out={output_path} --text-file={text_path} --ref-audio={ref_audio} --model={model}\"\n    model: local-neutts-model\n",
    )
    .unwrap();
    let output = fixture.profile.join("neutts.wav");
    let value = parse(
        &tts.invoke(&json!({"text": "hello neutts", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "neutts");
    let command = runner.commands().last().unwrap().clone();
    assert!(command.contains("--model=local-neutts-model"), "{command}");
    assert!(command.contains("input.txt"), "{command}");

    std::fs::write(
        fixture.profile.join("config.yaml"),
        "tts:\n  provider: kittentts\n  kittentts:\n    command: \"fake-kitten --out={output_path} --voice={voice} --speed={speed}\"\n    voice: Jasper\n",
    )
    .unwrap();
    let output = fixture.profile.join("kitten.mp3");
    let value = parse(
        &tts.invoke(&json!({"text": "hi kitten", "speed": 1.25, "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "kittentts");
    assert!(runner.commands().last().unwrap().contains("--voice=Jasper"));

    // A missing local runtime command is an honest actionable error, not a network fallback.
    std::fs::write(
        fixture.profile.join("config.yaml"),
        "tts:\n  provider: piper\n",
    )
    .unwrap();
    let value = parse(
        &tts.invoke(&json!({"text": "hi", "output_path": fixture.profile.join("missing.mp3").display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], false, "{value}");
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("tts.piper.command"),
        "{value}"
    );

    // Local STT runtime configured through stt.local.command (no HERMES_LOCAL_STT_COMMAND env).
    std::fs::write(
        fixture.profile.join("config.yaml"),
        "stt:\n  provider: local\n  local:\n    command: \"fake-whisper --in={input_path} --outdir={output_dir} --lang={language} --model={model}\"\n    model: base\n",
    )
    .unwrap();
    let audio = fixture.write_file("local.wav", b"RIFF\x24\x00\x00\x00WAVEfmt ");
    let stt = TranscribeAudio::new(&fixture.profile).with_command_runner(Arc::new(runner.clone()));
    let value = parse(
        &stt.invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "local whisper transcript");
    assert_eq!(value["provider"], "local_command");
    let command = runner.commands().last().unwrap().clone();
    assert!(command.contains("--lang=en"), "{command}");
    assert!(command.contains("--model=base"), "{command}");

    // xAI auto speech tags go through the injectable rewriter, with local fallback on empty reply.
    let (base, calls) = serve(|call| {
        assert_eq!(call.path, "/tts");
        assert_eq!(header(call, "authorization"), "Bearer xai-tts-key");
        (200, "xai-audio".to_owned(), "audio/mpeg")
    })
    .await;
    let tag_fixture = Fixture::new(&format!(
        "tts:\n  provider: xai\n  xai:\n    base_url: {base}\n    auto_speech_tags: true\n"
    ));
    tag_fixture.env("XAI_API_KEY", "xai-tts-key");
    struct RecordingRewriter {
        seen: Arc<Mutex<Vec<(String, String)>>>,
        reply: &'static str,
    }
    #[async_trait]
    impl SpeechTagRewriter for RecordingRewriter {
        async fn rewrite(&self, system_prompt: &str, user_prompt: &str, _fallback: &str) -> String {
            self.seen
                .lock()
                .unwrap()
                .push((system_prompt.to_owned(), user_prompt.to_owned()));
            self.reply.to_owned()
        }
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let tts =
        TextToSpeech::new(&tag_fixture.profile).with_tag_rewriter(Arc::new(RecordingRewriter {
            seen: Arc::clone(&seen),
            reply: "rewritten [laugh] script",
        }));
    let output = tag_fixture.profile.join("tagged.mp3");
    let value = parse(
        &tts.invoke(&json!({"text": "hello tags", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(std::fs::read(&output).unwrap(), b"xai-audio");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].0.contains("xAI /v1/tts"), "{}", seen[0].0);
        assert!(seen[0].1.contains("hello tags"), "{}", seen[0].1);
    }
    assert_eq!(
        body_json(&calls.lock().unwrap()[0])["text"],
        "rewritten [laugh] script"
    );
    let fallback_tts =
        TextToSpeech::new(&tag_fixture.profile).with_tag_rewriter(Arc::new(RecordingRewriter {
            seen: Arc::new(Mutex::new(Vec::new())),
            reply: "",
        }));
    let output = tag_fixture.profile.join("tagged-fallback.mp3");
    let value = parse(
        &fallback_tts
            .invoke(&json!({"text": "First sentence here. More words.", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    let text = body_json(&calls.lock().unwrap()[1])["text"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(text.contains("[pause]"), "{text}");
    assert!(text.contains("First sentence here."), "{text}");
}

#[tokio::test]
async fn xai_video_edit_and_extend_tools_loopback_shapes_and_validation() {
    let (base, calls) = serve(|call| {
        assert_eq!(header(call, "authorization"), "Bearer xai-video-key");
        if call.method == "POST" {
            assert!(!header(call, "x-idempotency-key").is_empty());
        }
        if call.path == "/videos/edits" {
            let body = body_json(call);
            assert_eq!(body["prompt"], "make it brighter");
            assert_eq!(body["model"], "grok-imagine-video");
            assert_eq!(body["video"]["url"], "https://cdn.test/source.mp4");
            assert!(body.get("duration").is_none(), "{body}");
            return (
                200,
                json!({"request_id": "edit-1"}).to_string(),
                "application/json",
            );
        }
        if call.path == "/videos/extensions" {
            let body = body_json(call);
            assert_eq!(body["prompt"], "continue the scene");
            assert_eq!(body["video"]["url"], "https://cdn.test/source.mp4");
            assert_eq!(body["duration"], 10);
            return (
                200,
                json!({"request_id": "extend-1"}).to_string(),
                "application/json",
            );
        }
        if call.path == "/videos/edit-1" {
            return (
                200,
                json!({
                    "status": "done",
                    "model": "grok-imagine-video",
                    "video": {"url": "https://cdn.test/edit.mp4", "duration": 8}
                })
                .to_string(),
                "application/json",
            );
        }
        if call.path == "/videos/extend-1" {
            return (
                200,
                json!({
                    "status": "done",
                    "video": {"url": "https://cdn.test/extend.mp4", "duration": 10}
                })
                .to_string(),
                "application/json",
            );
        }
        if call.path == "/videos/edits-bool" {
            return (404, "not found".to_owned(), "text/plain");
        }
        (404, "not found".to_owned(), "text/plain")
    })
    .await;
    let fixture = Fixture::new(&format!(
        "video_gen:\n  provider: xai\n  model: grok-imagine-video\n  xai:\n    base_url: {base}\n"
    ));
    fixture.env("XAI_API_KEY", "xai-video-key");
    let edit = XaiVideoTool::new(&fixture.profile, XaiVideoAction::Edit);
    let value = parse(
        &edit
            .invoke(
                &json!({"prompt": "make it brighter", "video_url": "https://cdn.test/source.mp4"}),
            )
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["operation"], "edit");
    assert_eq!(value["modality"], "edit");
    assert_eq!(value["video"], "https://cdn.test/edit.mp4");
    assert_eq!(value["request_id"], "edit-1");
    assert_eq!(value["provider"], "xai");

    let extend = XaiVideoTool::new(&fixture.profile, XaiVideoAction::Extend);
    let value = parse(
        &extend
            .invoke(&json!({
                "prompt": "continue the scene",
                "video_url": "https://cdn.test/source.mp4",
                "duration": 99
            }))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["operation"], "extend");
    assert_eq!(value["video"], "https://cdn.test/extend.mp4");
    assert_eq!(value["duration"], 10);
    // The raw response duration and reported fields are preserved; poll used the edit id once.
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.method == "POST")
            .count(),
        2
    );

    for (arguments, needle) in [
        (
            json!({"video_url": "https://cdn.test/source.mp4"}),
            "prompt is required",
        ),
        (
            json!({"prompt": "x", "video_url": "ftp://cdn.test/source.mp4"}),
            "video_url must be a public HTTPS MP4 URL",
        ),
    ] {
        let raw = edit.invoke(&arguments).await;
        let value: Value = serde_json::from_str(&raw).unwrap();
        assert!(value["error"].as_str().unwrap().contains(needle), "{value}");
    }
    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "video_gen:\n  provider: fal\n  model: pixverse-v6\n  xai:\n    base_url: {base}\n"
        ),
    )
    .unwrap();
    let value = parse(
        &edit
            .invoke(&json!({"prompt": "x", "video_url": "https://cdn.test/source.mp4"}))
            .await,
    );
    assert_eq!(value["success"], false, "{value}");
    assert_eq!(value["error_type"], "provider_not_configured");
    let tools = Tools::new(false, &[Toolset::VIDEO_GEN], None, &fixture.profile);
    assert!(!tools.has_tool("xai_video_edit"));
    assert!(!tools.has_tool("xai_video_extend"));

    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!("video_gen:\n  provider: xai\n  model: grok-imagine-video\n  xai:\n    base_url: {base}\n"),
    )
    .unwrap();
    let tools = Tools::new(false, &[Toolset::VIDEO_GEN], None, &fixture.profile);
    assert!(tools.has_tool("xai_video_edit"));
    assert!(tools.has_tool("xai_video_extend"));
    assert_eq!(registry::toolset_of("xai_video_edit"), Some("video_gen"));
}

struct RecordingSleeper {
    sleeps: Arc<Mutex<Vec<f64>>>,
}

#[async_trait]
impl hermes_tools::media::MediaSleeper for RecordingSleeper {
    async fn sleep(&self, duration: Duration) {
        self.sleeps.lock().unwrap().push(duration.as_secs_f64());
    }
}

#[tokio::test]
async fn vision_media_download_retry_uses_injected_sleeper_and_rejects_cross_kind() {
    let (base, calls) = serve_sequence(vec![
        (503, "busy".to_owned(), "text/plain"),
        (200, "GIF89a".to_owned(), "image/gif"),
        (
            200,
            json!({"choices": [{"message": {"content": "retried image"}}]}).to_string(),
            "application/json",
        ),
    ])
    .await;
    let fixture = Fixture::new(&format!(
        "auxiliary:\n  vision:\n    provider: openai\n    model: vision-model\n    base_url: {base}\n    api_key: vision-key\n    temperature: 0.25\nsecurity:\n  allow_private_urls: true\n"
    ));
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let vision = VisionAnalyze::new(&fixture.profile).with_sleeper(Arc::new(RecordingSleeper {
        sleeps: Arc::clone(&sleeps),
    }));
    let value = parse(
        &vision
            .invoke_vision(&json!({
                "image_url": format!("{base}/pixel.gif"),
                "question": "q"
            }))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["analysis"], "retried image");
    assert_eq!(*sleeps.lock().unwrap(), vec![2.0]);
    {
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 3, "{recorded:?}");
        assert_eq!(recorded[0].path, "/pixel.gif");
        assert_eq!(recorded[1].path, "/pixel.gif");
        assert_eq!(recorded[2].path, "/chat/completions");
        let body = body_json(&recorded[2]);
        assert_eq!(body["temperature"], 0.25);
    }

    // Image downloads fail fast on 404 instead of retrying.
    let (base404, calls404) = serve(|_| (404, "gone".to_owned(), "text/plain")).await;
    let fixture404 = Fixture::new(&format!(
        "auxiliary:\n  vision:\n    provider: openai\n    model: vision-model\n    base_url: {base404}\n    api_key: vision-key\nsecurity:\n  allow_private_urls: true\n"
    ));
    let sleeps404 = Arc::new(Mutex::new(Vec::new()));
    let vision404 =
        VisionAnalyze::new(&fixture404.profile).with_sleeper(Arc::new(RecordingSleeper {
            sleeps: Arc::clone(&sleeps404),
        }));
    let value = parse(
        &vision404
            .invoke_vision(&json!({
                "image_url": format!("{base404}/missing.png"),
                "question": "q"
            }))
            .await,
    );
    assert_eq!(value["success"], false, "{value}");
    assert!(value["error"].as_str().unwrap().contains("HTTP 404"));
    assert_eq!(calls404.lock().unwrap().len(), 1);
    assert!(sleeps404.lock().unwrap().is_empty());

    // Video downloads retry the full failure class (including 404) with exponential backoff.
    let sleeps_video = Arc::new(Mutex::new(Vec::new()));
    let vision_video =
        VisionAnalyze::new(&fixture404.profile).with_sleeper(Arc::new(RecordingSleeper {
            sleeps: Arc::clone(&sleeps_video),
        }));
    let before = calls404.lock().unwrap().len();
    let value = parse(
        &vision_video
            .invoke_video(&json!({
                "video_url": format!("{base404}/missing.mp4"),
                "question": "q"
            }))
            .await,
    );
    assert_eq!(value["success"], false, "{value}");
    assert!(value["error"].as_str().unwrap().contains("HTTP 404"));
    assert_eq!(calls404.lock().unwrap().len(), before + 3);
    assert_eq!(*sleeps_video.lock().unwrap(), vec![2.0, 4.0]);

    // A PNG passed as a video is rejected by type sniffing before provider dispatch.
    let png_as_video = fixture404.write_file("still.mp4", PNG);
    let provider_calls_before = calls404.lock().unwrap().len();
    let value = parse(
        &vision404
            .invoke_video(&json!({
                "video_url": png_as_video.display().to_string(),
                "question": "q"
            }))
            .await,
    );
    assert_eq!(value["success"], false, "{value}");
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("source is an image"),
        "{value}"
    );
    let mp4_as_image = fixture404.write_file("clip.png", b"\x00\x00\x00\x18ftypmp42");
    let value = parse(
        &vision404
            .invoke_vision(&json!({
                "image_url": mp4_as_image.display().to_string(),
                "question": "q"
            }))
            .await,
    );
    assert_eq!(value["success"], false, "{value}");
    assert!(
        value["error"]
            .as_str()
            .unwrap()
            .contains("not a recognized image"),
        "{value}"
    );
    assert_eq!(calls404.lock().unwrap().len(), provider_calls_before);
}

#[tokio::test]
async fn vision_temperature_is_forwarded_on_all_wire_shapes() {
    let (base, calls) = serve(|call| {
        if call.path == "/v1/messages" {
            (
                200,
                json!({"content": [{"type": "text", "text": "anthropic ok"}]}).to_string(),
                "application/json",
            )
        } else if call.path.starts_with("/v1beta/models/") {
            (
                200,
                json!({"candidates": [{"content": {"parts": [{"text": "gemini ok"}]}}]})
                    .to_string(),
                "application/json",
            )
        } else {
            (
                200,
                json!({"choices": [{"message": {"content": "openai ok"}}]}).to_string(),
                "application/json",
            )
        }
    })
    .await;
    let fixture = Fixture::new(&format!(
        "auxiliary:\n  vision:\n    provider: openai\n    model: vision-model\n    base_url: {base}\n    api_key: vision-key\n    temperature: 0.35\n"
    ));
    let image = fixture.write_file("pixel.png", PNG);
    let vision = VisionAnalyze::new(&fixture.profile);
    for (provider, model) in [
        ("openai", "vision-model"),
        ("anthropic", "claude-test"),
        ("gemini", "gemini-test"),
    ] {
        std::fs::write(
            fixture.profile.join("config.yaml"),
            format!(
                "auxiliary:\n  vision:\n    provider: {provider}\n    model: {model}\n    base_url: {base}\n    api_key: vision-key\n    temperature: 0.35\n"
            ),
        )
        .unwrap();
        let value = parse(
            &vision
                .invoke_vision(&json!({
                    "image_url": image.display().to_string(),
                    "question": "q"
                }))
                .await,
        );
        assert_eq!(value["success"], true, "{provider}: {value}");
    }
    let recorded = calls.lock().unwrap();
    let openai = body_json(&recorded[0]);
    assert_eq!(openai["temperature"], 0.35);
    let anthropic = body_json(&recorded[1]);
    assert_eq!(anthropic["temperature"], 0.35);
    let gemini = body_json(&recorded[2]);
    assert_eq!(gemini["generationConfig"]["temperature"], 0.35);
}

#[tokio::test]
async fn openrouter_video_catalog_clamps_payload_caches_and_reports_cost() {
    let (base, calls) = serve_dynamic(|call, _| match (call.method.as_str(), call.path.as_str()) {
        ("GET", "/videos/models") => (
            200,
            json!({"data": [
                {
                    "id": "test/video",
                    "name": "Test Video",
                    "supported_durations": [5, 7],
                    "supported_resolutions": ["480p", "768p"],
                    "supported_aspect_ratios": ["16:9", "1:1"],
                    "supported_frame_images": ["first_frame"],
                    "generate_audio": false,
                    "seed": false
                },
                {
                    "id": "test/edit-only",
                    "supported_durations": [],
                    "supported_resolutions": [],
                    "supported_aspect_ratios": [],
                    "supported_frame_images": [],
                    "generate_audio": false,
                    "seed": false
                }
            ]})
            .to_string(),
            "application/json",
        ),
        ("POST", "/videos") => (200, json!({"id": "job-1"}).to_string(), "application/json"),
        ("GET", "/videos/job-1") => (
            200,
            json!({"status": "completed", "usage": {"cost": 0.42}}).to_string(),
            "application/json",
        ),
        ("GET", "/videos/job-1/content") => (200, "video-bytes".to_owned(), "video/mp4"),
        _ => (404, "not found".to_owned(), "text/plain"),
    })
    .await;
    let fixture = Fixture::new(&format!(
        "video_gen:\n  provider: openrouter\n  openrouter:\n    model: test/video\n    base_url: {base}\n"
    ));
    fixture.env("OPENROUTER_API_KEY", "or-key");
    let now = Arc::new(Mutex::new(1_000.0f64));
    let now_for_clock = Arc::clone(&now);
    let tool = VideoGenerate::new(&fixture.profile)
        .with_clock(Arc::new(move || *now_for_clock.lock().unwrap()));
    let arguments = json!({
        "prompt": "cat",
        "duration": 6,
        "aspect_ratio": "16:9",
        "resolution": "720p",
        "audio": true,
        "seed": 42,
        "image_url": "https://example.test/frame.png",
        "reference_image_urls": ["https://example.test/ref.png"]
    });
    let value = parse(&tool.invoke(&arguments).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "openrouter");
    assert_eq!(value["model"], "test/video");
    assert_eq!(value["aspect_ratio"], "16:9");
    assert_eq!(value["duration"], 5);
    assert_eq!(value["cost"], 0.42);
    let saved = PathBuf::from(value["video"].as_str().unwrap());
    assert_eq!(std::fs::read(&saved).unwrap(), b"video-bytes");
    {
        let recorded = calls.lock().unwrap();
        let post = recorded
            .iter()
            .find(|call| call.method == "POST" && call.path == "/videos")
            .unwrap();
        assert_eq!(header(post, "authorization"), "Bearer or-key");
        assert_eq!(
            header(post, "http-referer"),
            "https://github.com/NousResearch/hermes-agent"
        );
        assert_eq!(header(post, "x-title"), "Hermes Agent");
        let body = body_json(post);
        assert_eq!(body["model"], "test/video");
        assert_eq!(body["prompt"], "cat");
        assert_eq!(body["duration"], 5);
        assert_eq!(body["aspect_ratio"], "16:9");
        assert_eq!(body["resolution"], "768p");
        assert_eq!(body["frame_images"][0]["frame_type"], "first_frame");
        assert_eq!(
            body["frame_images"][0]["image_url"]["url"],
            "https://example.test/frame.png"
        );
        assert_eq!(
            body["input_references"][0]["image_url"]["url"],
            "https://example.test/ref.png"
        );
        assert!(body.get("generate_audio").is_none(), "{body}");
        assert!(body.get("seed").is_none(), "{body}");
    }

    // Cached catalog shapes the dynamic schema for the selected model.
    let definition = tool.definition();
    let properties = &definition["parameters"]["properties"];
    assert_eq!(properties["duration"]["minimum"], 5);
    assert_eq!(properties["duration"]["maximum"], 7);
    assert_eq!(properties["resolution"]["enum"], json!(["480p", "768p"]));
    assert_eq!(properties["aspect_ratio"]["enum"], json!(["16:9", "1:1"]));
    assert!(properties.get("audio").is_none(), "{definition}");
    assert!(properties.get("seed").is_none(), "{definition}");
    assert!(properties.get("image_url").is_some(), "{definition}");
    assert_eq!(properties["reference_image_urls"]["maxItems"], 3);

    // TTL cache: repeated call within 300s reuses the catalog; past TTL refreshes it.
    let value = parse(&tool.invoke(&arguments).await);
    assert_eq!(value["success"], true, "{value}");
    let catalog_calls = |calls: &Calls| {
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.path == "/videos/models")
            .count()
    };
    assert_eq!(catalog_calls(&calls), 1);
    *now.lock().unwrap() = 1_301.0;
    let value = parse(&tool.invoke(&arguments).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(catalog_calls(&calls), 2);
}

#[derive(Clone)]
struct FakeAudioProcessor {
    log: Arc<Mutex<Vec<String>>>,
    silk_bytes: Vec<u8>,
    caf_bytes: Vec<u8>,
    passthrough_huge: bool,
    duration: Option<f64>,
    parts: Vec<Vec<u8>>,
    trim_marker: Option<Vec<u8>>,
}

impl FakeAudioProcessor {
    fn new() -> Self {
        Self {
            log: Arc::new(Mutex::new(Vec::new())),
            silk_bytes: b"RIFF-silk-wav".to_vec(),
            caf_bytes: b"RIFF-caf-wav".to_vec(),
            passthrough_huge: false,
            duration: None,
            parts: Vec::new(),
            trim_marker: None,
        }
    }

    fn huge(duration: f64, parts: Vec<Vec<u8>>) -> Self {
        Self {
            log: Arc::new(Mutex::new(Vec::new())),
            silk_bytes: b"RIFF-silk-wav".to_vec(),
            caf_bytes: b"RIFF-caf-wav".to_vec(),
            passthrough_huge: true,
            duration: Some(duration),
            parts,
            trim_marker: None,
        }
    }

    fn with_trim(mut self, bytes: &[u8]) -> Self {
        self.trim_marker = Some(bytes.to_vec());
        self
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

#[async_trait]
impl SttAudioProcessor for FakeAudioProcessor {
    async fn transcode_to_m4a(
        &self,
        _runner: &dyn CommandRunner,
        _profile: &std::path::Path,
        input: &std::path::Path,
        output_dir: &std::path::Path,
    ) -> Result<PathBuf, String> {
        self.log
            .lock()
            .unwrap()
            .push(format!("transcode:{}", input.display()));
        if self.passthrough_huge
            && std::fs::metadata(input).map(|m| m.len()).unwrap_or(0) > 25 * 1024 * 1024
        {
            return Ok(input.to_path_buf());
        }
        let stem = input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("audio");
        let output = output_dir.join(format!("{stem}-stt.m4a"));
        std::fs::write(&output, b"m4a-bytes").map_err(|e| e.to_string())?;
        Ok(output)
    }

    async fn silk_to_wav(
        &self,
        _runner: &dyn CommandRunner,
        _profile: &std::path::Path,
        input: &std::path::Path,
        output_dir: &std::path::Path,
    ) -> Result<PathBuf, String> {
        self.log.lock().unwrap().push("silk".to_owned());
        let stem = input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("audio");
        let output = output_dir.join(format!("{stem}.wav"));
        std::fs::write(&output, &self.silk_bytes).map_err(|e| e.to_string())?;
        Ok(output)
    }

    async fn caf_to_wav(
        &self,
        _runner: &dyn CommandRunner,
        _profile: &std::path::Path,
        input: &std::path::Path,
        output_dir: &std::path::Path,
    ) -> Result<PathBuf, String> {
        self.log.lock().unwrap().push("caf".to_owned());
        let stem = input
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("audio");
        let output = output_dir.join(format!("{stem}.wav"));
        std::fs::write(&output, &self.caf_bytes).map_err(|e| e.to_string())?;
        Ok(output)
    }

    async fn probe_duration(
        &self,
        _runner: &dyn CommandRunner,
        _profile: &std::path::Path,
        _input: &std::path::Path,
    ) -> Option<f64> {
        self.duration
    }

    async fn split_audio(
        &self,
        _runner: &dyn CommandRunner,
        _profile: &std::path::Path,
        _input: &std::path::Path,
        output_dir: &std::path::Path,
        target_seconds: f64,
    ) -> Result<Vec<PathBuf>, String> {
        self.log
            .lock()
            .unwrap()
            .push(format!("split:{target_seconds:.2}"));
        let mut paths = Vec::new();
        for (index, bytes) in self.parts.iter().enumerate() {
            let path = output_dir.join(format!("part{index:03}.m4a"));
            std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
            paths.push(path);
        }
        Ok(paths)
    }

    async fn trim_silence_for_cloud(
        &self,
        _runner: &dyn CommandRunner,
        _profile: &std::path::Path,
        _input: &std::path::Path,
        work_dir: &std::path::Path,
        _settings: hermes_tools::speech_audio::CloudTrimSettings,
    ) -> Option<PathBuf> {
        let bytes = self.trim_marker.as_ref()?;
        self.log.lock().unwrap().push("trim".to_owned());
        let path = work_dir.join("trimmed.m4a");
        std::fs::write(&path, bytes).ok()?;
        Some(path)
    }
}

#[tokio::test]
async fn builtin_external_image_providers_wire_routes_and_cache_results() {
    let png_b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, PNG);
    let dynamic_png_b64 = png_b64.clone();
    let (base, calls) = serve_dynamic(move |call, base| match (call.method.as_str(), call.path.as_str()) {
        ("POST", "/or/chat/completions") => {
            assert_eq!(header(call, "authorization"), "Bearer or-key");
            assert_eq!(
                header(call, "http-referer"),
                "https://github.com/NousResearch/hermes-agent"
            );
            assert_eq!(header(call, "x-title"), "Hermes Agent");
            let body = body_json(call);
            assert_eq!(body["model"], "openai/gpt-5.4-image-2");
            assert_eq!(body["modalities"], json!(["image", "text"]));
            assert_eq!(body["image_config"]["aspect_ratio"], "16:9");
            let content = body["messages"][0]["content"].as_array().unwrap();
            assert_eq!(content[0]["type"], "text");
            assert!(
                content[1]["image_url"]["url"]
                    .as_str()
                    .unwrap()
                    .starts_with("data:image/png;base64,")
            );
            (
                200,
                json!({"choices": [{"message": {"images": [{"image_url": {"url": format!("data:image/png;base64,{dynamic_png_b64}")}}]}}]})
                    .to_string(),
                "application/json",
            )
        }
        ("POST", "/or/images/generations") => {
            assert_eq!(header(call, "authorization"), "Bearer or-key");
            let body = body_json(call);
            assert_eq!(body["model"], "openai/gpt-image-2");
            assert_eq!(body["prompt"], "api cat");
            assert_eq!(body["aspect_ratio"], "16:9");
            assert_eq!(body["quality"], "high");
            assert!(body.get("seed").is_none());
            (
                200,
                json!({
                    "data": [{"b64_json": dynamic_png_b64, "media_type": "image/png"}],
                    "usage": {"cost": 0.04, "total_tokens": 120}
                })
                .to_string(),
                "application/json",
            )
        }
        ("GET", "/di/models") => {
            assert_eq!(header(call, "authorization"), "Bearer di-key");
            (
                200,
                json!({"data": [
                    {"id": "vendor/chat", "metadata": {"tags": ["chat"]}},
                    {"id": "vendor/img", "metadata": {
                        "tags": ["image-gen"],
                        "description": "Nice image model",
                        "pricing": {"per_image_unit": 0.005},
                        "default_width": 1024
                    }}
                ]})
                .to_string(),
                "application/json",
            )
        }
        ("POST", "/di/images/generations") => {
            assert_eq!(header(call, "authorization"), "Bearer di-key");
            let body = body_json(call);
            assert_eq!(body["model"], "vendor/img");
            assert_eq!(body["size"], "1536x1024");
            assert_eq!(body["n"], 1);
            (
                200,
                json!({"data": [{"b64_json": dynamic_png_b64}]}).to_string(),
                "application/json",
            )
        }
        ("POST", "/meta/images/generations") => {
            assert_eq!(header(call, "authorization"), "Bearer meta-key");
            let body = body_json(call);
            assert_eq!(body["model"], "muse-image-1.0");
            assert_eq!(body["size"], "1536x1024");
            (
                200,
                json!({"data": [{"b64_json": dynamic_png_b64, "revised_prompt": "A tidy cat"}]})
                    .to_string(),
                "application/json",
            )
        }
        ("GET", "/xai/image-generation-models") => {
            assert_eq!(header(call, "authorization"), "Bearer xai-key");
            (
                200,
                json!({"models": [
                    {"id": "grok-imagine-image", "input_modalities": ["text"]},
                    {"id": "grok-imagine-image-3.0", "input_modalities": ["text", "image"]}
                ]})
                .to_string(),
                "application/json",
            )
        }
        ("POST", "/xai/images/generations") => {
            assert_eq!(header(call, "authorization"), "Bearer xai-key");
            let body = body_json(call);
            assert_eq!(body["model"], "grok-imagine-image-3.0");
            assert_eq!(body["aspect_ratio"], "16:9");
            assert_eq!(body["resolution"], "1k");
            assert_eq!(body["storage_options"]["public_url"], true);
            assert_eq!(body["storage_options"]["expires_after"], 120);
            assert!(
                body["storage_options"]["filename"]
                    .as_str()
                    .unwrap()
                    .starts_with("hermes-xai-image-")
            );
            (
                200,
                json!({"data": [{"url": format!("{base}/files/xai.png")}]}).to_string(),
                "application/json",
            )
        }
        ("POST", "/xai/images/edits") => {
            let body = body_json(call);
            assert_eq!(body["model"], "grok-imagine-image-3.0");
            assert!(
                body["image"]["url"]
                    .as_str()
                    .unwrap()
                    .starts_with("data:image/png;base64,")
            );
            (
                200,
                json!({"data": [{
                    "file_output": {"public_url": "https://cdn.test/public.png", "filename": "stored.png"},
                    "b64_json": dynamic_png_b64
                }]})
                .to_string(),
                "application/json",
            )
        }
        ("GET", "/files/xai.png") => (
            200,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\"></svg>".to_owned(),
            "image/svg+xml",
        ),
        _ => (404, "not found".to_owned(), "text/plain"),
    })
    .await;
    let fixture = Fixture::new(&format!(
        "security:\n  allow_private_urls: true\nimage_gen:\n  provider: openrouter\n  model: openai/gpt-5.4-image-2\n  openrouter:\n    base_url: {base}/or\n"
    ));
    fixture.env("OPENROUTER_API_KEY", "or-key");
    fixture.env("DEEPINFRA_API_KEY", "di-key");
    fixture.env("META_MODEL_API_KEY", "meta-key");
    fixture.env("XAI_API_KEY", "xai-key");
    let tool = ImageGenerate::new(&fixture.profile);
    let local_image = fixture.write_file("source.png", PNG);
    let cache_root = std::fs::canonicalize(fixture.profile.join("cache/generated/images"))
        .unwrap_or_else(|_| {
            std::fs::create_dir_all(fixture.profile.join("cache/generated/images")).unwrap();
            std::fs::canonicalize(fixture.profile.join("cache/generated/images")).unwrap()
        });
    let check_saved = |value: &Value| {
        let path = PathBuf::from(value["image"].as_str().unwrap());
        assert!(path.starts_with(&cache_root), "{}", path.display());
        assert_eq!(std::fs::read(&path).unwrap(), PNG);
    };

    // OpenRouter chat-completions surface saves the returned data URI locally.
    let value = parse(
        &tool
            .invoke(&json!({
                "prompt": "a cat",
                "image_url": local_image.display().to_string()
            }))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "openrouter");
    assert_eq!(value["model"], "openai/gpt-5.4-image-2");
    assert_eq!(value["modality"], "image");
    check_saved(&value);

    // OpenRouter Dedicated Image API surface.
    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "security:\n  allow_private_urls: true\nimage_gen:\n  provider: openrouter\n  model: openai/gpt-image-2\n  openrouter:\n    base_url: {base}/or\n"
        ),
    )
    .unwrap();
    std::fs::write(
        fixture.profile.join(".env"),
        "OPENROUTER_API_KEY=or-key\nDEEPINFRA_API_KEY=di-key\nMETA_MODEL_API_KEY=meta-key\nXAI_API_KEY=xai-key\nOPENROUTER_IMAGE_API_QUALITY=high\n",
    )
    .unwrap();
    let value = parse(&tool.invoke(&json!({"prompt": "api cat"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "openrouter");
    assert_eq!(value["model"], "openai/gpt-image-2");
    assert_eq!(value["endpoint"], "images/generations");
    assert_eq!(value["cost_usd"], 0.04);
    check_saved(&value);

    // DeepInfra live catalog selection + base64 cache.
    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "security:\n  allow_private_urls: true\nimage_gen:\n  provider: deepinfra\n  deepinfra:\n    base_url: {base}/di\n"
        ),
    )
    .unwrap();
    let value = parse(&tool.invoke(&json!({"prompt": "di cat"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "deepinfra");
    assert_eq!(value["model"], "vendor/img");
    assert_eq!(value["size"], "1536x1024");
    check_saved(&value);

    // Meta muse-image wire + revised_prompt passthrough.
    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "security:\n  allow_private_urls: true\nimage_gen:\n  provider: meta-ai\n  meta-ai:\n    base_url: {base}/meta\n"
        ),
    )
    .unwrap();
    let value = parse(&tool.invoke(&json!({"prompt": "meta cat"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "meta-ai");
    assert_eq!(value["model"], "muse-image-1.0");
    assert_eq!(value["revised_prompt"], "A tidy cat");
    check_saved(&value);

    // xAI: live model metadata resolves the model, storage options ride the payload, URL caches.
    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "security:\n  allow_private_urls: true\nimage_gen:\n  provider: xai\n  xai:\n    base_url: {base}/xai\n    model: grok-imagine-image-3.0\n    storage:\n      enabled: true\n      expires_after: 120\n"
        ),
    )
    .unwrap();
    let value = parse(&tool.invoke(&json!({"prompt": "xai cat"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "xai");
    assert_eq!(value["model"], "grok-imagine-image-3.0");
    assert_eq!(value["storage_enabled"], true);
    let xai_saved = PathBuf::from(value["image"].as_str().unwrap());
    assert!(xai_saved.starts_with(&cache_root));
    assert_eq!(
        std::fs::read_to_string(&xai_saved).unwrap(),
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\"></svg>"
    );

    // xAI edit path with an image-capable live model and public_url preference.
    let value = parse(
        &tool
            .invoke(&json!({
                "prompt": "edit cat",
                "image_url": local_image.display().to_string()
            }))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["model"], "grok-imagine-image-3.0");
    assert_eq!(value["modality"], "image");
    assert_eq!(value["image"], "https://cdn.test/public.png");
    assert_eq!(value["public_url"], "https://cdn.test/public.png");
    assert_eq!(value["filename"], "stored.png");
    let xai_calls = calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.path == "/xai/image-generation-models")
        .count();
    assert!(xai_calls >= 1);
}

#[tokio::test]
async fn krea_result_urls_are_cached_locally_when_allowed() {
    let (base, _calls) = serve_dynamic(|call, base| {
        match (call.method.as_str(), call.path.as_str()) {
        ("POST", "/generate/image/krea/krea-2/medium") => (
            200,
            json!({"job_id": "job-1"}).to_string(),
            "application/json",
        ),
        ("GET", "/jobs/job-1") => (
            200,
            json!({"status": "completed", "result": {"urls": [format!("{base}/files/krea.png")]}})
                .to_string(),
            "application/json",
        ),
        ("GET", "/files/krea.png") => (
            200,
            "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\"></svg>".to_owned(),
            "image/svg+xml",
        ),
        _ => (404, "not found".to_owned(), "text/plain"),
    }
    })
    .await;
    let fixture = Fixture::new(&format!(
        "security:\n  allow_private_urls: true\nimage_gen:\n  provider: krea\n  model: krea-2-medium\n  krea:\n    base_url: {base}\n"
    ));
    fixture.env("KREA_API_KEY", "krea-key");
    let tool = ImageGenerate::new(&fixture.profile);
    let value = parse(&tool.invoke(&json!({"prompt": "krea cat"})).await);
    assert_eq!(value["success"], true, "{value}");
    let saved = PathBuf::from(value["image"].as_str().unwrap());
    let cache_root = std::fs::canonicalize(fixture.profile.join("cache/generated/images")).unwrap();
    assert!(saved.starts_with(&cache_root));
    assert_eq!(
        std::fs::read_to_string(&saved).unwrap(),
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1\" height=\"1\"></svg>"
    );
}

#[tokio::test]
async fn transcription_command_normalize_and_silk_conversion_seams() {
    let runner = FakeRunner::new(|command| {
        if let Some(output) = arg_value(command, "--out=") {
            std::fs::write(output, "normalized transcript").unwrap();
        }
        Ok(CommandOutput::default())
    });
    let fixture = Fixture::new(
        "stt:\n  provider: fake-norm\n  providers:\n    fake-norm:\n      type: command\n      command: \"fake-norm --in={input_path} --out={output_path}\"\n      normalize: true\n",
    );
    let audio = fixture.write_file("voice.wav", b"RIFF\x24\x00\x00\x00WAVEfmt ");
    let processor = Arc::new(FakeAudioProcessor::new());
    let tool = TranscribeAudio::new(&fixture.profile)
        .with_command_runner(Arc::new(runner.clone()))
        .with_audio_processor(processor.clone());
    let value = parse(
        &tool
            .invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "normalized transcript");
    assert!(
        processor
            .log()
            .iter()
            .any(|entry| entry.starts_with("transcode:"))
    );
    let command = runner.commands().last().unwrap().clone();
    assert!(command.contains("-stt.m4a"), "{command}");

    // .silk source converts through the seam before the cloud upload.
    let (base, calls) = serve(|call| {
        assert_eq!(call.path, "/audio/transcriptions");
        (200, "silk transcript".to_owned(), "text/plain")
    })
    .await;
    let silk_fixture = Fixture::new(&format!(
        "stt:\n  provider: openai\n  openai:\n    base_url: {base}\n    model: whisper-1\n"
    ));
    silk_fixture.env("OPENAI_API_KEY", "stt-key");
    let silk_file = silk_fixture.write_file("voice.silk", b"silk-bytes");
    let default_tool = TranscribeAudio::new(&silk_fixture.profile);
    let value = parse(
        &default_tool
            .invoke(&json!({"file_path": silk_file.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], false, "{value}");
    assert!(value["error"].as_str().unwrap().contains("pilk"));
    let processor = Arc::new(FakeAudioProcessor::new());
    let tool = TranscribeAudio::new(&silk_fixture.profile).with_audio_processor(processor.clone());
    let value = parse(
        &tool
            .invoke(&json!({"file_path": silk_file.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "silk transcript");
    assert_eq!(processor.log(), vec!["silk".to_owned()]);
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn transcription_caf_conversion_local_audio_prep_and_local_fallback() {
    // CAF voice notes convert to WAV before a remote provider upload.
    let (base, calls) = serve(|call| {
        assert_eq!(call.path, "/audio/transcriptions");
        (200, "caf transcript".to_owned(), "text/plain")
    })
    .await;
    let fixture = Fixture::new(&format!(
        "stt:\n  provider: openai\n  openai:\n    base_url: {base}\n    model: whisper-1\n"
    ));
    fixture.env("OPENAI_API_KEY", "stt-key");
    let audio = fixture.write_file("voice.caf", b"caff-bytes");
    let processor = Arc::new(FakeAudioProcessor::new());
    let tool = TranscribeAudio::new(&fixture.profile).with_audio_processor(processor.clone());
    let value = parse(
        &tool
            .invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "caf transcript");
    assert_eq!(processor.log(), vec!["caf".to_owned()]);
    {
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        let body = body_text(&recorded[0]);
        assert!(body.contains("filename=\"voice.wav\""), "{body}");
        assert!(body.contains("RIFF-caf-wav"), "{body}");
    }

    // Local STT command gets ffmpeg-normalized WAV input for non-native containers.
    let local_fixture = Fixture::new("stt:\n  provider: local_command\n");
    local_fixture.env(
        "HERMES_LOCAL_STT_COMMAND",
        "fake-local --in={input_path} --outdir={output_dir} --lang={language} --model={model}",
    );
    let audio = local_fixture.write_file("local.mp3", b"ID3");
    let runner = FakeRunner::new(|command| {
        if command.starts_with("ffmpeg ") {
            let output = command
                .split_whitespace()
                .last()
                .unwrap()
                .trim_matches('\'')
                .to_owned();
            std::fs::write(output, b"RIFF-normalized").unwrap();
            return Ok(CommandOutput::default());
        }
        assert!(command.contains("fake-local"), "{command}");
        assert!(command.contains("--in="), "{command}");
        assert!(
            command.contains(".wav") && !command.contains("local.mp3"),
            "{command}"
        );
        let outdir = arg_value(command, "--outdir=").unwrap();
        std::fs::write(
            std::path::Path::new(&outdir).join("transcript.txt"),
            "local transcript",
        )
        .unwrap();
        Ok(CommandOutput::default())
    });
    let runner = Arc::new(runner);
    let tool = TranscribeAudio::new(&local_fixture.profile).with_command_runner(runner.clone());
    let value = parse(
        &tool
            .invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "local transcript");
    let commands = runner.commands();
    assert!(commands[0].starts_with("ffmpeg "), "{commands:?}");
    assert!(commands[1].contains("fake-local"), "{commands:?}");

    // Configured cloud provider failure falls back to the local STT command.
    let (base, _calls) = serve(|_| (500, "upstream down".to_owned(), "text/plain")).await;
    let fallback_fixture = Fixture::new(&format!(
        "stt:\n  provider: openai\n  openai:\n    base_url: {base}\n    model: whisper-1\n"
    ));
    fallback_fixture.env("OPENAI_API_KEY", "stt-key");
    fallback_fixture.env(
        "HERMES_LOCAL_STT_COMMAND",
        "fake-fallback --in={input_path} --outdir={output_dir}",
    );
    let audio = fallback_fixture.write_file("fallback.wav", b"RIFF-bytes");
    let runner = FakeRunner::new(|command| {
        if command.starts_with("ffprobe ") {
            return Ok(CommandOutput {
                status_code: 0,
                stdout: "5.0\n".to_owned(),
                stderr: String::new(),
            });
        }
        if command.starts_with("ffmpeg ") {
            let output = command
                .split_whitespace()
                .last()
                .unwrap()
                .trim_matches('\'')
                .to_owned();
            std::fs::write(output, b"m4a").unwrap();
            return Ok(CommandOutput::default());
        }
        assert!(command.contains("fake-fallback"), "{command}");
        let outdir = arg_value(command, "--outdir=").unwrap();
        std::fs::write(
            std::path::Path::new(&outdir).join("out.txt"),
            "local fallback transcript",
        )
        .unwrap();
        Ok(CommandOutput::default())
    });
    let tool =
        TranscribeAudio::new(&fallback_fixture.profile).with_command_runner(Arc::new(runner));
    let transcript = tool
        .transcribe_file_with_local_fallback(&audio.display().to_string())
        .await
        .unwrap();
    assert_eq!(transcript, "local fallback transcript");
}

#[tokio::test]
async fn transcription_container_retry_and_oversize_chunking() {
    let (base, calls) = serve_sequence(vec![
        (
            400,
            json!({"error": {"message": "Unsupported format"}}).to_string(),
            "application/json",
        ),
        (200, "retried transcript".to_owned(), "text/plain"),
    ])
    .await;
    let fixture = Fixture::new(&format!(
        "stt:\n  provider: openai\n  openai:\n    base_url: {base}\n    model: whisper-1\n"
    ));
    fixture.env("OPENAI_API_KEY", "stt-key");
    let audio = fixture.write_file("clip.ogg", b"OggS");
    let processor = Arc::new(FakeAudioProcessor::new());
    let tool = TranscribeAudio::new(&fixture.profile).with_audio_processor(processor.clone());
    let value = parse(
        &tool
            .invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "retried transcript");
    {
        let recorded = calls.lock().unwrap();
        assert_eq!(recorded.len(), 2);
        assert!(body_text(&recorded[0]).contains("clip.ogg"));
        assert!(body_text(&recorded[1]).contains("clip-stt.m4a"));
    }
    assert!(
        processor
            .log()
            .iter()
            .any(|entry| entry.starts_with("transcode:"))
    );

    // >25 MB upload re-encodes then splits into ordered segments and joins transcripts.
    let (split_base, split_calls) = serve(|call| {
        assert_eq!(call.path, "/audio/transcriptions");
        (200, "part transcript".to_owned(), "text/plain")
    })
    .await;
    let split_fixture = Fixture::new(&format!(
        "stt:\n  provider: openai\n  openai:\n    base_url: {split_base}\n    model: whisper-1\n"
    ));
    split_fixture.env("OPENAI_API_KEY", "stt-key");
    let big = split_fixture.write_file("big.wav", b"");
    let file = std::fs::File::create(&big).unwrap();
    file.set_len(26 * 1024 * 1024).unwrap();
    let processor = Arc::new(FakeAudioProcessor::huge(
        100.0,
        vec![b"part-one".to_vec(), b"part-two".to_vec()],
    ));
    let tool = TranscribeAudio::new(&split_fixture.profile).with_audio_processor(processor.clone());
    let value = parse(
        &tool
            .invoke(&json!({"file_path": big.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "part transcript part transcript");
    assert_eq!(value["segments"], 2);
    assert_eq!(split_calls.lock().unwrap().len(), 2);
    assert!(
        processor
            .log()
            .iter()
            .any(|entry| entry.starts_with("split:"))
    );
}

#[tokio::test]
async fn managed_audio_gateway_retries_429_with_injected_sleeper() {
    let (base, calls) = serve_sequence(vec![
        (
            429,
            json!({"error": {"message": "rate limited", "retryAfter": 2}}).to_string(),
            "application/json",
        ),
        (200, "gateway-audio".to_owned(), "audio/mpeg"),
        (
            429,
            json!({"error": {"message": "rate limited", "retryAfter": 1}}).to_string(),
            "application/json",
        ),
        (200, "gateway transcript".to_owned(), "text/plain"),
    ])
    .await;
    let fixture = Fixture::new("tts:\n  provider: nous\nstt:\n  provider: nous\n");
    fixture.env("TOOL_GATEWAY_USER_TOKEN", "nous-token");
    fixture.env("OPENAI_AUDIO_GATEWAY_URL", &base);
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let sleeper: Arc<dyn hermes_tools::media::MediaSleeper> = Arc::new(RecordingSleeper {
        sleeps: Arc::clone(&sleeps),
    });
    let tts = TextToSpeech::new(&fixture.profile)
        .with_managed_gateway(Arc::new(EnvManagedGateway))
        .with_sleeper(Arc::clone(&sleeper));
    let output = fixture.profile.join("retry.mp3");
    let value = parse(
        &tts.invoke(&json!({"text": "hello retry", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(std::fs::read(&output).unwrap(), b"gateway-audio");
    assert_eq!(*sleeps.lock().unwrap(), vec![2.0]);

    let audio = fixture.write_file("retry.wav", b"RIFF\x24\x00\x00\x00WAVEfmt ");
    let stt = TranscribeAudio::new(&fixture.profile)
        .with_managed_gateway(Arc::new(EnvManagedGateway))
        .with_sleeper(Arc::clone(&sleeper));
    let value = parse(
        &stt.invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "gateway transcript");
    assert_eq!(calls.lock().unwrap().len(), 4);
    assert_eq!(*sleeps.lock().unwrap(), vec![2.0, 1.0]);
}

struct RecordingDeliveryProcessor {
    calls: Arc<Mutex<Vec<String>>>,
    convert_ok: bool,
    concat_ok: bool,
}

impl RecordingDeliveryProcessor {
    fn new(convert_ok: bool, concat_ok: bool) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            convert_ok,
            concat_ok,
        }
    }
}

#[async_trait]
impl AudioPostProcessor for RecordingDeliveryProcessor {
    async fn concat(
        &self,
        inputs: &[std::path::PathBuf],
        output: &std::path::Path,
        voice_compatible: bool,
    ) -> bool {
        self.calls
            .lock()
            .unwrap()
            .push(format!("concat:{}:{voice_compatible}", inputs.len()));
        if !self.concat_ok {
            return false;
        }
        let mut bytes = Vec::new();
        for path in inputs {
            bytes.extend_from_slice(&std::fs::read(path).unwrap());
        }
        std::fs::write(output, bytes).unwrap();
        true
    }

    async fn convert_to_opus(&self, input: &std::path::Path, output: &std::path::Path) -> bool {
        self.calls
            .lock()
            .unwrap()
            .push(format!("convert:{}", input.display()));
        if !self.convert_ok {
            return false;
        }
        let bytes = std::fs::read(input).unwrap();
        std::fs::write(output, [b"OggS".as_slice(), &bytes].concat()).unwrap();
        true
    }
}

#[tokio::test]
async fn tts_container_repair_and_platform_opus_conversion_use_injected_processor() {
    let (base, calls) = serve(|call| match call.path.as_str() {
        "/tts" => {
            assert_eq!(body_json(call)["text"], "hello xai");
            (200, "ID3xai-mp3".to_owned(), "audio/mpeg")
        }
        "/audio/speech" => (200, "ID3openai-mp3".to_owned(), "audio/mpeg"),
        other => (404, format!("not found: {other}"), "text/plain"),
    })
    .await;
    let fixture = Fixture::new(&format!(
        "tts:\n  provider: xai\n  xai:\n    base_url: {base}\n  delivery_profiles:\n    telegram:\n      max_file_bytes: 50000\n    discord:\n      max_file_bytes: 9000\n      safety_ratio: 0.5\n"
    ));
    fixture.env("XAI_API_KEY", "xai-key");
    fixture.env("OPENAI_API_KEY", "openai-key");
    let processor = Arc::new(RecordingDeliveryProcessor::new(true, true));
    let calls_log = Arc::clone(&processor.calls);
    let tts = TextToSpeech::new(&fixture.profile)
        .with_delivery_processor(processor)
        .with_delivery_platform(Some("telegram".to_owned()));
    let output = fixture.profile.join("voice.mp3");
    let value = parse(
        &tts.invoke(&json!({"text": "hello xai", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(
        value["file_path"],
        fixture.profile.join("voice.ogg").display().to_string()
    );
    assert_eq!(value["voice_compatible"], true);
    assert!(
        value["media_tag"]
            .as_str()
            .unwrap()
            .starts_with("[[audio_as_voice]]\nMEDIA:"),
        "{value}"
    );
    assert_eq!(value["delivery_profile"]["platform"], "telegram");
    assert_eq!(value["delivery_profile"]["max_file_bytes"], 50000);
    assert_eq!(value["delivery_profile"]["target_file_bytes"], 42500);
    let converted = fixture.profile.join("voice.ogg");
    assert_eq!(std::fs::read(&converted).unwrap(), b"OggSID3xai-mp3");
    assert!(!output.exists());
    assert!(
        calls_log
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.starts_with("convert:") && call.contains("voice.mp3")),
        "{:?}",
        calls_log.lock().unwrap()
    );

    // An OpenAI response ignoring response_format="opus" into a .ogg path is repaired in place.
    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "tts:\n  provider: openai\n  openai:\n    base_url: {base}\n  delivery_profiles:\n    discord:\n      max_file_bytes: 9000\n      safety_ratio: 0.5\n"
        ),
    )
    .unwrap();
    let processor = Arc::new(RecordingDeliveryProcessor::new(true, true));
    let calls_log = Arc::clone(&processor.calls);
    let tts = TextToSpeech::new(&fixture.profile)
        .with_delivery_processor(processor)
        .with_delivery_platform(Some("discord".to_owned()));
    let output = fixture.profile.join("repaired.ogg");
    let value = parse(
        &tts.invoke(&json!({"text": "hello openai", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["file_path"], output.display().to_string());
    assert_eq!(value["voice_compatible"], false);
    assert_eq!(std::fs::read(&output).unwrap(), b"OggSID3openai-mp3");
    assert_eq!(calls_log.lock().unwrap().len(), 1);
    assert_eq!(value["delivery_profile"]["platform"], "discord");
    assert_eq!(value["delivery_profile"]["max_file_bytes"], 9000);
    assert_eq!(value["delivery_profile"]["target_file_bytes"], 4500);

    // When repair conversion fails, the .ogg path is renamed to the sniffed honest container.
    let failing = Arc::new(RecordingDeliveryProcessor::new(false, true));
    let tts = TextToSpeech::new(&fixture.profile).with_delivery_processor(failing);
    let output = fixture.profile.join("mislabelled.ogg");
    let value = parse(
        &tts.invoke(&json!({"text": "hello openai", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    let honest = fixture.profile.join("mislabelled.mp3");
    assert_eq!(value["file_path"], honest.display().to_string());
    assert_eq!(std::fs::read(&honest).unwrap(), b"ID3openai-mp3");
    assert!(!output.exists());
    let recorded = calls.lock().unwrap();
    let speech_calls: Vec<&Call> = recorded
        .iter()
        .filter(|call| call.path == "/audio/speech")
        .collect();
    assert_eq!(speech_calls.len(), 2);
    assert_eq!(body_json(speech_calls[0])["response_format"], "opus");
    assert_eq!(body_json(speech_calls[1])["response_format"], "opus");
}

#[tokio::test]
async fn tts_default_ffmpeg_processor_builds_opus_command_with_fake_runner() {
    let (base, _calls) = serve(|_| (200, "ID3xai-mp3".to_owned(), "audio/mpeg")).await;
    let fixture = Fixture::new(&format!(
        "tts:\n  provider: xai\n  xai:\n    base_url: {base}\n"
    ));
    fixture.env("XAI_API_KEY", "xai-key");
    let runner = FakeRunner::new(|command| {
        if command.starts_with("ffmpeg") {
            assert!(command.contains("libopus"), "{command}");
            let output = command
                .split_whitespace()
                .last()
                .unwrap()
                .trim_matches('\'');
            std::fs::write(output, b"OggSffmpeg-opus").unwrap();
        }
        Ok(CommandOutput::default())
    });
    let tts = TextToSpeech::new(&fixture.profile)
        .with_command_runner(Arc::new(runner.clone()))
        .with_delivery_platform(Some("telegram".to_owned()));
    let output = fixture.profile.join("ffmpeg-voice.mp3");
    let value = parse(
        &tts.invoke(&json!({"text": "hello ffmpeg", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    let converted = fixture.profile.join("ffmpeg-voice.ogg");
    assert_eq!(value["file_path"], converted.display().to_string());
    assert_eq!(std::fs::read(&converted).unwrap(), b"OggSffmpeg-opus");
    assert_eq!(value["voice_compatible"], true);
    assert_eq!(runner.commands().len(), 1);
    assert!(
        runner.commands()[0].starts_with("ffmpeg"),
        "{:?}",
        runner.commands()
    );
}

#[tokio::test]
async fn tts_chunk_combining_delivery_packing_and_oversize_refusal() {
    let runner = FakeRunner::new(|command| {
        let input = arg_value(command, "--in=").unwrap();
        let output = arg_value(command, "--out=").unwrap();
        std::fs::write(output, std::fs::read(input).unwrap()).unwrap();
        Ok(CommandOutput::default())
    });
    let fixture = Fixture::new(
        "tts:\n  provider: py-chunk\n  delivery_profiles:\n    discord:\n      max_file_bytes: 500\n      safety_ratio: 0.8\n  providers:\n    py-chunk:\n      type: command\n      command: \"fake-tts --in={input_path} --out={output_path}\"\n      output_format: mp3\n      max_text_length: 5\n",
    );
    let processor = Arc::new(RecordingDeliveryProcessor::new(true, true));
    let calls_log = Arc::clone(&processor.calls);
    let tts = TextToSpeech::new(&fixture.profile)
        .with_command_runner(Arc::new(runner))
        .with_delivery_processor(processor)
        .with_delivery_platform(Some("discord".to_owned()));
    let output = fixture.profile.join("combined.mp3");
    let value = parse(
        &tts.invoke(
            &json!({"text": "alpha beta gamma", "output_path": output.display().to_string()}),
        )
        .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["chunk_count"], 3);
    assert_eq!(value["combined_chunks"], true);
    assert_eq!(value["delivery_file_count"], 1);
    assert_eq!(value["file_path"], output.display().to_string());
    assert_eq!(std::fs::read(&output).unwrap(), b"alphabetagamma");
    assert_eq!(value["delivery_profile"]["platform"], "discord");
    assert_eq!(value["delivery_profile"]["max_file_bytes"], 500);
    assert_eq!(value["delivery_profile"]["target_file_bytes"], 400);
    assert_eq!(*calls_log.lock().unwrap(), vec!["concat:3:false"]);
    let leftover_chunks: Vec<_> = std::fs::read_dir(&fixture.profile)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .contains("combined.chunk")
        })
        .collect();
    assert!(leftover_chunks.is_empty(), "{leftover_chunks:?}");

    // A final-encoded chunk above the platform hard limit fails closed with no deliverable left.
    std::fs::write(
        fixture.profile.join("config.yaml"),
        "tts:\n  provider: py-chunk\n  delivery_profiles:\n    discord:\n      max_file_bytes: 2\n  providers:\n    py-chunk:\n      type: command\n      command: \"fake-tts --in={input_path} --out={output_path}\"\n      output_format: mp3\n      max_text_length: 5\n",
    )
    .unwrap();
    let processor = Arc::new(RecordingDeliveryProcessor::new(true, true));
    let tts = TextToSpeech::new(&fixture.profile)
        .with_command_runner(Arc::new(FakeRunner::new(|command| {
            let input = arg_value(command, "--in=").unwrap();
            let output = arg_value(command, "--out=").unwrap();
            std::fs::write(output, std::fs::read(input).unwrap()).unwrap();
            Ok(CommandOutput::default())
        })))
        .with_delivery_processor(processor)
        .with_delivery_platform(Some("discord".to_owned()));
    let output = fixture.profile.join("tiny.mp3");
    let value = parse(
        &tts.invoke(&json!({"text": "alpha beta", "output_path": output.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], false, "{value}");
    let error = value["error"].as_str().unwrap();
    assert!(error.contains("TTS delivery error (py-chunk)"), "{error}");
    assert!(error.contains("exceeds discord delivery limit"), "{error}");
    assert!(!output.exists());
}

#[tokio::test]
async fn vision_native_attach_fast_path_embed_budget_dedupe_and_repeat_cap() {
    let fixture = Fixture::new(
        "agent:\n  image_input_mode: native\nvision:\n  max_calls_per_image: 2\n  embed_target_bytes: 65536\n",
    );
    let image = fixture.write_file("dense.png", &noise_png(128, 128));
    let budget = Arc::new(MemoryVisionHistory::new());
    let vision = VisionAnalyze::new(&fixture.profile)
        .with_history_budget(budget.clone())
        .with_session_id(Some("native-session".to_owned()));
    let image_text = image.display().to_string();
    let value = parse(
        &vision
            .invoke_vision(&json!({"image_url": image_text, "question": "what is this?"}))
            .await,
    );
    assert_eq!(value["_multimodal"], true, "{value}");
    assert_eq!(value["meta"]["native_vision"], true);
    assert_eq!(value["meta"]["size_bytes"], noise_png(128, 128).len());
    let content = value["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    let text = content[0]["text"].as_str().unwrap();
    assert!(text.contains("Question: what is this?"), "{text}");
    assert!(text.contains("downscaled from 128x128"), "{text}");
    let url = content[1]["image_url"]["url"].as_str().unwrap();
    assert!(url.starts_with("data:image/png;base64,"));
    assert!(url.len() <= 65536, "embed url too large: {}", url.len());
    let decoded_bytes = base64::Engine::decode(
        &base64::engine::general_purpose::STANDARD,
        url.split_once(',').unwrap().1,
    )
    .unwrap();
    let decoded = image_codec::decode_png(&decoded_bytes).unwrap();
    assert_eq!((decoded.width(), decoded.height()), (64, 64));

    // Second embed of the same image is allowed under the cap of 2.
    let second = parse(
        &vision
            .invoke_vision(&json!({"image_url": image_text, "question": "again"}))
            .await,
    );
    assert_eq!(second["_multimodal"], true, "{second}");
    // Region crops share the same counter: the third load is refused with the upstream message.
    let refused = parse(
        &vision
            .invoke_vision(&json!({
                "image_url": image_text,
                "question": "zoom",
                "region": [0, 0, 32, 32]
            }))
            .await,
    );
    assert_eq!(refused["success"], false, "{refused}");
    let error = refused["error"].as_str().unwrap();
    assert!(error.contains("already been loaded"), "{error}");
    assert!(error.contains("2 time(s)"), "{error}");
    assert!(error.contains("max_calls_per_image = 2"), "{error}");

    // A different image in the same session is unaffected.
    let other = fixture.write_file("other.png", &test_png(4, 4, [1, 2, 3, 255]));
    let allowed = parse(
        &vision
            .invoke_vision(&json!({"image_url": other.display().to_string(), "question": "q"}))
            .await,
    );
    assert_eq!(allowed["_multimodal"], true, "{allowed}");
}

#[tokio::test]
async fn vision_native_turn_duplicate_and_failed_embed_release() {
    let fixture = Fixture::new("vision:\n  max_calls_per_image: 1\n");
    let image = fixture.write_file("pixel.png", &test_png(8, 8, [10, 20, 30, 255]));
    let image_text = image.display().to_string();
    let budget = Arc::new(MemoryVisionHistory::new());
    let vision = VisionAnalyze::new(&fixture.profile)
        .with_native_attach(true)
        .with_history_budget(budget.clone())
        .with_session_id(Some("turn-session".to_owned()))
        .with_native_turn_images(vec![image_text.clone()]);
    let duplicate = parse(
        &vision
            .invoke_vision(&json!({"image_url": image_text, "question": "q"}))
            .await,
    );
    assert_eq!(duplicate["success"], true, "{duplicate}");
    assert_eq!(duplicate["already_in_context"], true);
    assert!(duplicate.get("_multimodal").is_none(), "{duplicate}");
    // A region returns new detail, so it still embeds and consumes the cap slot.
    let cropped = parse(
        &vision
            .invoke_vision(&json!({
                "image_url": image_text,
                "question": "zoom",
                "region": [0, 0, 4, 4]
            }))
            .await,
    );
    assert_eq!(cropped["_multimodal"], true, "{cropped}");
    assert!(
        cropped["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("offset (0, 0)"),
        "{cropped}"
    );

    // Failed embeds release their reserved slot: an undecodable JPEG crop fails, then the same
    // path can still embed for real under cap=1.
    let jpeg = fixture.write_file("photo.jpg", b"\xff\xd8\xff\xe0fake-jpeg");
    let vision = VisionAnalyze::new(&fixture.profile)
        .with_native_attach(true)
        .with_history_budget(budget)
        .with_session_id(Some("release-session".to_owned()));
    let failed = parse(
        &vision
            .invoke_vision(&json!({
                "image_url": jpeg.display().to_string(),
                "question": "q",
                "region": [0, 0, 2, 2]
            }))
            .await,
    );
    assert_eq!(failed["success"], false, "{failed}");
    assert!(
        failed["error"]
            .as_str()
            .unwrap()
            .contains("region cropping requires"),
        "{failed}"
    );
    let succeeded = parse(
        &vision
            .invoke_vision(&json!({
                "image_url": jpeg.display().to_string(),
                "question": "q"
            }))
            .await,
    );
    assert_eq!(succeeded["_multimodal"], true, "{succeeded}");
}

#[tokio::test]
async fn xai_video_storage_options_response_extras_and_edit_payload() {
    let (base, _calls) =
        serve_dynamic(
            |call, _base| match (call.method.as_str(), call.path.as_str()) {
                ("POST", "/videos/generations") => {
                    let body = body_json(call);
                    if body["prompt"] == "no storage" {
                        assert!(body.get("storage_options").is_none(), "{body}");
                        return (
                            200,
                            json!({"request_id": "req-nostore"}).to_string(),
                            "application/json",
                        );
                    }
                    assert_eq!(body["storage_options"]["public_url"], true);
                    assert_eq!(body["storage_options"]["expires_after"], 120);
                    let filename = body["storage_options"]["filename"].as_str().unwrap();
                    assert!(filename.starts_with("hermes-xai-video-"), "{filename}");
                    assert!(filename.ends_with(".mp4"), "{filename}");
                    (
                        200,
                        json!({"request_id": "req-store"}).to_string(),
                        "application/json",
                    )
                }
                ("GET", "/videos/req-store") => (
                    200,
                    json!({
                        "status": "done",
                        "model": "grok-imagine-video",
                        "video": {
                            "url": "https://cdn.test/temp.mp4",
                            "duration": 8,
                            "file_output": {
                                "public_url": "https://files.test/stored.mp4",
                                "filename": "stored.mp4",
                                "expires_at": "2027-01-01T00:00:00Z",
                                "public_url_expires_at": "2027-01-02T00:00:00Z"
                            }
                        },
                        "usage": {"cost": 0.5}
                    })
                    .to_string(),
                    "application/json",
                ),
                ("GET", "/videos/req-nostore") => (
                    200,
                    json!({
                        "status": "done",
                        "video": {"url": "https://cdn.test/temporary.mp4", "duration": 8}
                    })
                    .to_string(),
                    "application/json",
                ),
                ("POST", "/videos/edits") => {
                    let body = body_json(call);
                    assert_eq!(body["prompt"], "make it brighter");
                    assert_eq!(body["storage_options"]["public_url"], true);
                    let filename = body["storage_options"]["filename"].as_str().unwrap();
                    assert!(filename.starts_with("hermes-xai-video-"), "{filename}");
                    (
                        200,
                        json!({"request_id": "edit-store"}).to_string(),
                        "application/json",
                    )
                }
                ("GET", "/videos/edit-store") => (
                    200,
                    json!({
                        "status": "done",
                        "video": {
                            "url": "https://cdn.test/edit-temp.mp4",
                            "duration": 8,
                            "file_output": {"public_url": "https://files.test/edit.mp4"}
                        }
                    })
                    .to_string(),
                    "application/json",
                ),
                ("GET", "/files/none") => (200, "unused".to_owned(), "text/plain"),
                (_, other) => (404, format!("not found: {other}"), "text/plain"),
            },
        )
        .await;
    let fixture = Fixture::new(&format!(
        "video_gen:\n  provider: xai\n  model: grok-imagine-video\n  xai:\n    base_url: {base}\n    storage:\n      enabled: true\n      public_url: true\n      expires_after: 120\n"
    ));
    fixture.env("XAI_API_KEY", "xai-video-key");
    let tool = VideoGenerate::new(&fixture.profile);
    let value = parse(&tool.invoke(&json!({"prompt": "stored video"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["video"], "https://files.test/stored.mp4");
    assert_eq!(value["public_url"], "https://files.test/stored.mp4");
    assert_eq!(value["temporary_url"], "https://cdn.test/temp.mp4");
    assert_eq!(value["storage_enabled"], true);
    assert_eq!(value["filename"], "stored.mp4");
    assert_eq!(value["expires_at"], "2027-01-01T00:00:00Z");
    assert_eq!(value["public_url_expires_at"], "2027-01-02T00:00:00Z");
    assert_eq!(value["usage"]["cost"], 0.5);

    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "video_gen:\n  provider: xai\n  model: grok-imagine-video\n  xai:\n    base_url: {base}\n    storage:\n      enabled: false\n"
        ),
    )
    .unwrap();
    let value = parse(&tool.invoke(&json!({"prompt": "no storage"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["video"], "https://cdn.test/temporary.mp4");
    assert_eq!(value["storage_enabled"], false);
    assert!(value.get("public_url").is_none(), "{value}");

    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "video_gen:\n  provider: xai\n  model: grok-imagine-video\n  xai:\n    base_url: {base}\n    storage:\n      enabled: true\n      expires_after: 120\n"
        ),
    )
    .unwrap();
    let edit = XaiVideoTool::new(&fixture.profile, XaiVideoAction::Edit);
    let value = parse(
        &edit
            .invoke(
                &json!({"prompt": "make it brighter", "video_url": "https://cdn.test/source.mp4"}),
            )
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["video"], "https://files.test/edit.mp4");
    assert_eq!(value["public_url"], "https://files.test/edit.mp4");
    assert_eq!(value["storage_enabled"], true);
}

#[tokio::test]
async fn transcription_cloud_silence_trim_routes_trimmed_upload_and_opt_out() {
    let (base, calls) = serve(|call| {
        assert_eq!(call.path, "/audio/transcriptions");
        (200, "trimmed transcript".to_owned(), "text/plain")
    })
    .await;
    let fixture = Fixture::new(&format!(
        "stt:\n  provider: openai\n  cloud_trim_silence: true\n  cloud_trim_threshold_db: -45\n  cloud_trim_keep_ms: 250\n  openai:\n    base_url: {base}\n    model: whisper-1\n"
    ));
    fixture.env("OPENAI_API_KEY", "stt-key");
    let audio = fixture.write_file("clip.wav", b"RIFF\x24\x00\x00\x00WAVEfmt ");
    let processor = Arc::new(FakeAudioProcessor::new().with_trim(b"trimmed-m4a"));
    let tool = TranscribeAudio::new(&fixture.profile)
        .with_audio_processor(Arc::clone(&processor) as Arc<dyn SttAudioProcessor>);
    let value = parse(
        &tool
            .invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["transcript"], "trimmed transcript");
    assert_eq!(processor.log(), vec!["trim".to_owned()]);
    let upload = body_text(&calls.lock().unwrap()[0]);
    assert!(upload.contains("trimmed.m4a"), "{upload}");
    assert!(!upload.contains("clip.wav"), "{upload}");

    // Explicit opt-out uploads the original bytes and never calls the trim seam.
    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "stt:\n  provider: openai\n  cloud_trim_silence: false\n  openai:\n    base_url: {base}\n    model: whisper-1\n"
        ),
    )
    .unwrap();
    let processor = Arc::new(FakeAudioProcessor::new().with_trim(b"trimmed-m4a"));
    let tool = TranscribeAudio::new(&fixture.profile)
        .with_audio_processor(Arc::clone(&processor) as Arc<dyn SttAudioProcessor>);
    let value = parse(
        &tool
            .invoke(&json!({"file_path": audio.display().to_string()}))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert!(processor.log().is_empty(), "{:?}", processor.log());
    let upload = body_text(&calls.lock().unwrap()[1]);
    assert!(upload.contains("clip.wav"), "{upload}");
}

#[tokio::test]
async fn deepinfra_video_catalog_submit_poll_download_and_content_fallback() {
    let (base, calls) =
        serve_dynamic(
            |call, base| match (call.method.as_str(), call.path.as_str()) {
                ("GET", "/di/models") => {
                    assert_eq!(header(call, "authorization"), "Bearer di-key");
                    (
                        200,
                        json!({"data": [
                            {"id": "vendor/chat", "metadata": {"tags": ["chat"]}},
                            {"id": "deepinfra/wan", "metadata": {"tags": ["video-gen"]}}
                        ]})
                        .to_string(),
                        "application/json",
                    )
                }
                ("POST", "/di/videos") => {
                    assert_eq!(header(call, "authorization"), "Bearer di-key");
                    let body = body_json(call);
                    let prompt = body["prompt"].as_str().unwrap();
                    match prompt {
                        "content only" => (
                            200,
                            json!({"id": "job-2", "status": "queued"}).to_string(),
                            "application/json",
                        ),
                        "fails" => (
                            200,
                            json!({"id": "job-3", "status": "queued"}).to_string(),
                            "application/json",
                        ),
                        _ => {
                            assert_eq!(body["model"], "deepinfra/wan");
                            assert_eq!(body["seconds"], "5");
                            assert_eq!(body["size"], "720p");
                            assert_eq!(body["negative_prompt"], "blur");
                            assert_eq!(body["aspect_ratio"], "16:9");
                            assert_eq!(body["seed"], 7);
                            assert!(
                                body["image_url"]
                                    .as_str()
                                    .unwrap()
                                    .starts_with("data:image/png;base64,"),
                                "{body}"
                            );
                            (
                                200,
                                json!({"id": "job-1", "status": "queued"}).to_string(),
                                "application/json",
                            )
                        }
                    }
                }
                ("GET", "/di/videos/job-1") => (
                    200,
                    json!({
                        "id": "job-1",
                        "status": "succeeded",
                        "data": [{"url": format!("{base}/files/di.mp4")}]
                    })
                    .to_string(),
                    "application/json",
                ),
                ("GET", "/files/di.mp4") => (200, "di-video-bytes".to_owned(), "video/mp4"),
                ("GET", "/di/videos/job-2") => (
                    200,
                    json!({"id": "job-2", "status": "completed", "data": []}).to_string(),
                    "application/json",
                ),
                ("GET", "/di/videos/job-2/content") => {
                    (200, "content-video-bytes".to_owned(), "video/mp4")
                }
                ("GET", "/di/videos/job-3") => (
                    200,
                    json!({"id": "job-3", "status": "failed", "error": "policy rejected"})
                        .to_string(),
                    "application/json",
                ),
                (_, other) => (404, format!("not found: {other}"), "text/plain"),
            },
        )
        .await;
    let fixture = Fixture::new(&format!(
        "security:\n  allow_private_urls: true\nvideo_gen:\n  provider: deepinfra\n  deepinfra:\n    base_url: {base}/di\n"
    ));
    fixture.env("DEEPINFRA_API_KEY", "di-key");
    let image = fixture.write_file("source.png", PNG);
    let tool = VideoGenerate::new(&fixture.profile);
    let value = parse(
        &tool
            .invoke(&json!({
                "prompt": "a wave",
                "image_url": image.display().to_string(),
                "duration": 5,
                "resolution": "720p",
                "negative_prompt": "blur",
                "seed": 7
            }))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["provider"], "deepinfra");
    assert_eq!(value["model"], "deepinfra/wan");
    assert_eq!(value["modality"], "image");
    assert_eq!(value["duration"], 5);
    assert_eq!(value["job_id"], "job-1");
    assert_eq!(value["aspect_ratio"], "16:9");
    let saved = PathBuf::from(value["video"].as_str().unwrap());
    let cache = std::fs::canonicalize(fixture.profile.join("cache/generated/videos")).unwrap();
    assert!(saved.starts_with(&cache), "{}", saved.display());
    assert_eq!(std::fs::read(&saved).unwrap(), b"di-video-bytes");

    // Pinned model with no data URL falls back to GET /videos/{id}/content.
    std::fs::write(
        fixture.profile.join("config.yaml"),
        format!(
            "security:\n  allow_private_urls: true\nvideo_gen:\n  provider: deepinfra\n  deepinfra:\n    model: deepinfra/wan\n    base_url: {base}/di\n"
        ),
    )
    .unwrap();
    let value = parse(&tool.invoke(&json!({"prompt": "content only"})).await);
    assert_eq!(value["success"], true, "{value}");
    assert_eq!(value["modality"], "text");
    assert_eq!(value["job_id"], "job-2");
    let saved = PathBuf::from(value["video"].as_str().unwrap());
    assert_eq!(std::fs::read(&saved).unwrap(), b"content-video-bytes");

    // Terminal failed jobs surface the provider error.
    let value = parse(&tool.invoke(&json!({"prompt": "fails"})).await);
    assert_eq!(value["success"], false, "{value}");
    assert_eq!(value["error_type"], "job_failed");
    assert!(value["error"].as_str().unwrap().contains("policy rejected"));

    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.path == "/di/models")
            .count(),
        1
    );
}

#[tokio::test]
async fn video_output_download_retries_caches_refreshes_and_keeps_url_on_failure() {
    let file_calls = Arc::new(Mutex::new(0usize));
    let fail_always = Arc::new(Mutex::new(false));
    let file_calls_for_handler = Arc::clone(&file_calls);
    let fail_for_handler = Arc::clone(&fail_always);
    let (base, _calls) =
        serve_dynamic(
            move |call, base| match (call.method.as_str(), call.path.as_str()) {
                ("POST", "/fal-ai/pixverse/v6/text-to-video") => (
                    200,
                    json!({"video": {"url": format!("{base}/files/output.mp4")}}).to_string(),
                    "application/json",
                ),
                ("GET", "/files/output.mp4") => {
                    let count = {
                        let mut count = file_calls_for_handler.lock().unwrap();
                        *count += 1;
                        *count
                    };
                    if *fail_for_handler.lock().unwrap() || count < 3 {
                        (500, "temporarily unavailable".to_owned(), "text/plain")
                    } else {
                        (200, "retry-video-bytes".to_owned(), "video/mp4")
                    }
                }
                (_, other) => (404, format!("not found: {other}"), "text/plain"),
            },
        )
        .await;
    let fixture = Fixture::new(&format!(
        "security:\n  allow_private_urls: true\nvideo_gen:\n  provider: fal\n  model: pixverse-v6\n  fal:\n    base_url: {base}\n"
    ));
    fixture.env("FAL_KEY", "fal-video-key");
    let sleeps = Arc::new(Mutex::new(Vec::new()));
    let sleeper: Arc<dyn hermes_tools::media::MediaSleeper> = Arc::new(RecordingSleeper {
        sleeps: Arc::clone(&sleeps),
    });
    let tool = VideoGenerate::new(&fixture.profile).with_video_output_downloader(Arc::new(
        RetryingVideoOutputDownloader::with_sleeper(sleeper),
    ));

    // 500, 500, 200: the retry ladder backs off through the injected sleeper and saves the file.
    let first = parse(&tool.invoke(&json!({"prompt": "retry video"})).await);
    assert_eq!(first["success"], true, "{first}");
    let saved = PathBuf::from(first["video"].as_str().unwrap());
    assert_eq!(std::fs::read(&saved).unwrap(), b"retry-video-bytes");
    assert_eq!(*file_calls.lock().unwrap(), 3);
    assert_eq!(*sleeps.lock().unwrap(), vec![2.0, 4.0]);

    // Repeated generation with the same output URL reuses the non-empty cached file.
    let second = parse(&tool.invoke(&json!({"prompt": "retry video"})).await);
    assert_eq!(second["success"], true, "{second}");
    assert_eq!(second["video"], first["video"]);
    assert_eq!(*file_calls.lock().unwrap(), 3);
    assert_eq!(*sleeps.lock().unwrap(), vec![2.0, 4.0]);

    // An empty/removed cache entry is refreshed from the URL (deterministic path reused).
    std::fs::remove_file(&saved).unwrap();
    let refreshed = parse(&tool.invoke(&json!({"prompt": "retry video"})).await);
    assert_eq!(refreshed["success"], true, "{refreshed}");
    assert_eq!(refreshed["video"], first["video"]);
    assert_eq!(std::fs::read(&saved).unwrap(), b"retry-video-bytes");
    assert_eq!(*file_calls.lock().unwrap(), 4);

    // Exhausted retries keep the provider URL in the envelope.
    std::fs::remove_file(&saved).unwrap();
    *fail_always.lock().unwrap() = true;
    let failed = parse(&tool.invoke(&json!({"prompt": "retry video"})).await);
    assert_eq!(failed["success"], true, "{failed}");
    assert_eq!(failed["video"], format!("{base}/files/output.mp4"));
    assert_eq!(*file_calls.lock().unwrap(), 7);
    assert_eq!(*sleeps.lock().unwrap(), vec![2.0, 4.0, 2.0, 4.0]);
}

struct FakeVisionConverter {
    calls: Arc<Mutex<Vec<(String, usize)>>>,
}

#[async_trait]
impl VisionImageConverter for FakeVisionConverter {
    async fn to_png(
        &self,
        _profile: &std::path::Path,
        bytes: &[u8],
        mime: &str,
    ) -> Result<(Vec<u8>, String), String> {
        self.calls
            .lock()
            .unwrap()
            .push((mime.to_owned(), bytes.len()));
        Ok((noise_png(128, 128), "image/png".to_owned()))
    }
}

#[tokio::test]
async fn vision_image_converter_seam_enables_jpeg_crop_and_embed_downscale() {
    let (base, _calls) = serve(|call| {
        assert_eq!(call.path, "/vision/chat/completions");
        let body = body_json(call);
        let url = body["messages"][0]["content"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|part| part["image_url"]["url"].as_str())
            .unwrap();
        assert!(url.starts_with("data:image/png;base64,"), "{url}");
        (
            200,
            json!({"choices": [{"message": {"content": "converted ok"}}]}).to_string(),
            "application/json",
        )
    })
    .await;
    let fixture = Fixture::new(&format!(
        "vision:\n  embed_target_bytes: 65536\nauxiliary:\n  vision:\n    provider: openai\n    model: vision-model\n    base_url: {base}/vision\n    api_key: vision-key\n"
    ));
    let jpeg = fixture.write_file("photo.jpg", b"\xFF\xD8\xFF\xE0fake-jpeg-bytes");
    let jpeg_len = std::fs::metadata(&jpeg).unwrap().len() as usize;
    let calls = Arc::new(Mutex::new(Vec::new()));
    let converter = Arc::new(FakeVisionConverter {
        calls: Arc::clone(&calls),
    });
    // Region crop on a JPEG source: the converter rasterizes it to PNG before the built-in codec.
    let vision = VisionAnalyze::new(&fixture.profile).with_image_converter(converter.clone());
    let value = parse(
        &vision
            .invoke_vision(&json!({
                "image_url": jpeg.display().to_string(),
                "question": "what is this?",
                "region": [0, 0, 64, 64]
            }))
            .await,
    );
    assert_eq!(value["success"], true, "{value}");
    assert!(value["analysis"].as_str().unwrap().contains("converted ok"));
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[("image/jpeg".to_owned(), jpeg_len)]
    );

    // Native multimodal attach path also converts before budget downscaling.
    let native = VisionAnalyze::new(&fixture.profile)
        .with_image_converter(converter)
        .with_native_attach(true);
    let value = parse(
        &native
            .invoke_vision(&json!({
                "image_url": jpeg.display().to_string(),
                "question": "describe"
            }))
            .await,
    );
    assert_eq!(value["_multimodal"], true, "{value}");
    let text = value["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("downscaled from 128x128"), "{text}");
    assert_eq!(calls.lock().unwrap().len(), 2);
}

type WsRequestInfo = (String, HashMap<String, String>);
type WsHandler = fn(
    tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// Loopback WebSocket server on its own thread (so the synchronous bundled client can block).
fn spawn_ws_server(
    handler: WsHandler,
) -> (
    u16,
    Arc<Mutex<Option<WsRequestInfo>>>,
    std::thread::JoinHandle<()>,
) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let captured: Arc<Mutex<Option<WsRequestInfo>>> = Arc::new(Mutex::new(None));
    let captured_for_server = Arc::clone(&captured);
    let handle = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let (stream, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let slot = Arc::clone(&captured_for_server);
            let callback =
                move |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
                    let mut headers = HashMap::new();
                    for (name, value) in request.headers() {
                        if let Ok(text) = value.to_str() {
                            headers.insert(name.as_str().to_ascii_lowercase(), text.to_owned());
                        }
                    }
                    *slot.lock().unwrap() = Some((request.uri().to_string(), headers));
                    Ok(response)
                };
            let ws = tokio_tungstenite::accept_hdr_async(stream, callback)
                .await
                .unwrap();
            handler(ws).await;
        });
    });
    (port, captured, handle)
}

async fn ws_text<S>(stream: &mut S) -> Value
where
    S: futures_util::Stream<Item = Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    serde_json::from_str(message.to_text().unwrap()).unwrap()
}

#[tokio::test]
async fn bundled_websocket_connectors_drive_xai_streaming_tts_and_openai_live_stt() {
    // xAI streaming TTS through the bundled tungstenite connector.
    let tts_server = spawn_ws_server(|ws| {
        Box::pin(async move {
            let (mut sink, mut stream) = ws.split();
            let delta = ws_text(&mut stream).await;
            assert_eq!(
                delta,
                json!({"type": "text.delta", "delta": "Hello stream."})
            );
            let done = ws_text(&mut stream).await;
            assert_eq!(done, json!({"type": "text.done"}));
            let pcm = vec![1u8, 0, 2, 0];
            let encoded = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &pcm);
            sink.send(Message::Text(
                json!({"type": "audio.delta", "delta": encoded})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            sink.send(Message::Text(
                json!({"type": "audio.done"}).to_string().into(),
            ))
            .await
            .unwrap();
        })
    });
    let tts_port = tts_server.0;
    let tts_captured = Arc::clone(&tts_server.1);
    let fixture = Fixture::new(&format!(
        "tts:\n  provider: xai\n  xai:\n    voice_id: test-voice\n    language: en\n    streaming_url: ws://127.0.0.1:{tts_port}/tts\n"
    ));
    fixture.env("XAI_API_KEY", "xai-key");
    let tts_config = hermes_tools::media::media_config(&fixture.profile).tts;
    let connector = TungsteniteStreamingTtsWebSocketConnector::default()
        .with_poll_timeout(Duration::from_millis(100));
    let audio = stream_xai_sentence(&fixture.profile, &tts_config, "Hello stream.", &connector)
        .await
        .unwrap();
    assert_eq!(audio.provider, "xai");
    assert_eq!(audio.sample_rate, 24_000);
    assert_eq!(audio.chunks, vec![vec![1, 0, 2, 0]]);
    tts_server.2.join().unwrap();
    let (uri, headers) = tts_captured.lock().unwrap().clone().unwrap();
    assert!(uri.starts_with("/tts?"), "{uri}");
    assert!(uri.contains("voice=test-voice"), "{uri}");
    assert!(uri.contains("language=en"), "{uri}");
    assert!(uri.contains("codec=pcm"), "{uri}");
    assert!(uri.contains("sample_rate=24000"), "{uri}");
    assert_eq!(
        headers.get("authorization").map(String::as_str),
        Some("Bearer xai-key")
    );

    // OpenAI Realtime streaming STT through the bundled tungstenite connector.
    let stt_server = spawn_ws_server(|ws| {
        Box::pin(async move {
            let (mut sink, mut stream) = ws.split();
            let open = ws_text(&mut stream).await;
            assert_eq!(open["type"], json!("session.update"));
            assert_eq!(open["session"]["type"], json!("transcription"));
            let append = ws_text(&mut stream).await;
            assert_eq!(append["type"], json!("input_audio_buffer.append"));
            assert!(
                append["audio"]
                    .as_str()
                    .is_some_and(|value| !value.is_empty())
            );
            let commit = ws_text(&mut stream).await;
            assert_eq!(commit, json!({"type": "input_audio_buffer.commit"}));
            sink.send(Message::Text(
                json!({"type": "response.input_audio_transcription.delta", "delta": "hel"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            sink.send(Message::Text(
                json!({
                    "type": "response.input_audio_transcription.completed",
                    "transcript": "hello world"
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
        })
    });
    let stt_port = stt_server.0;
    let stt_captured = Arc::clone(&stt_server.1);
    let fixture = Fixture::new(&format!(
        "stt:\n  provider: openai\n  streaming: true\n  openai:\n    base_url: http://127.0.0.1:{stt_port}/v1\n"
    ));
    fixture.env("OPENAI_API_KEY", "openai-key");
    let partials: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let partials_for_cb = Arc::clone(&partials);
    let stt_connector = TungsteniteStreamingConnector::default();
    let mut session = open_streaming_session(
        &fixture.profile,
        &stt_connector,
        Some(Box::new(move |text| {
            partials_for_cb.lock().unwrap().push(text.to_owned());
        })),
    )
    .expect("live STT session opens");
    assert_eq!(session.provider(), "openai");
    let mut pcm16 = Vec::new();
    for sample in [0i16, 120, 240, 360] {
        pcm16.extend_from_slice(&sample.to_le_bytes());
    }
    session.push_audio(&pcm16).unwrap();
    let result = session.finalize();
    assert_eq!(result["success"], true, "{result}");
    assert_eq!(result["transcript"], json!("hello world"));
    assert_eq!(result["provider"], json!("openai"));
    assert_eq!(partials.lock().unwrap().as_slice(), ["hel".to_owned()]);
    drop(session);
    stt_server.2.join().unwrap();
    let (uri, headers) = stt_captured.lock().unwrap().clone().unwrap();
    assert!(
        uri.starts_with("/v1/realtime?intent=transcription"),
        "{uri}"
    );
    assert_eq!(
        headers.get("authorization").map(String::as_str),
        Some("Bearer openai-key")
    );
}
