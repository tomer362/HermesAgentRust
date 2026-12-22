#![forbid(unsafe_code)]
//! Loopback tests for the media/speech tools: real request/response parsers against local fake
//! provider servers, with credentials and endpoints injected through profile config/.env.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use hermes_contracts::ToolCall;
use hermes_runtime::{ApprovalDecision, ToolDispatcher, ToolEffect, ToolPreparation};
use hermes_tools::Tools;
use hermes_tools::image_generate::ImageGenerate;
use hermes_tools::registry::{self, Toolset};
use hermes_tools::speech::{TextToSpeech, TranscribeAudio};
use hermes_tools::video_generate::VideoGenerate;
use hermes_tools::vision_analyze::VisionAnalyze;
use serde_json::{Value, json};
use tempfile::TempDir;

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
    let app = Router::new().fallback(handle).with_state(Shared {
        calls: Arc::clone(&calls),
        reply,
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
