use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use futures_util::stream;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use super::*;

#[derive(Clone, Debug)]
struct Call {
    path: String,
    body: Value,
}

struct FakeSidecar {
    events: broadcast::Sender<String>,
    calls: Mutex<Vec<Call>>,
    connected: Notify,
    fail_richlink: AtomicBool,
    fail_send: AtomicBool,
}

impl FakeSidecar {
    fn new() -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            events,
            calls: Mutex::new(Vec::new()),
            connected: Notify::new(),
            fail_richlink: AtomicBool::new(false),
            fail_send: AtomicBool::new(false),
        }
    }
}

async fn fake_handler(
    State(fake): State<Arc<FakeSidecar>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_owned();
    let token = headers
        .get("x-hermes-sidecar-token")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if token != "tok" {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if method == Method::GET && path == "/inbound" {
        let rx = fake.events.subscribe();
        fake.connected.notify_one();
        let stream = stream::unfold(rx, |mut rx| async move {
            match rx.recv().await {
                Ok(line) => Some((
                    Ok::<Bytes, std::io::Error>(Bytes::from(format!("{line}\n"))),
                    rx,
                )),
                Err(_) => None,
            }
        });
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/x-ndjson")
            .body(Body::from_stream(stream))
            .unwrap();
    }
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    fake.calls.lock().unwrap().push(Call {
        path: path.clone(),
        body: parsed,
    });
    if path == "/send-richlink" && fake.fail_richlink.load(Ordering::SeqCst) {
        return (
            StatusCode::BAD_GATEWAY,
            axum::Json(json!({"ok": false, "error": "richlink down", "retryable": true})),
        )
            .into_response();
    }
    if path == "/send" && fake.fail_send.load(Ordering::SeqCst) {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({
                "ok": false,
                "error": "target not allowed",
                "error_class": "target_not_allowed",
                "retryable": false
            })),
        )
            .into_response();
    }
    let id = match path.as_str() {
        "/send" | "/send-richlink" | "/send-attachment" | "/send-poll" => "ph-1",
        _ => "",
    };
    axum::Json(json!({"ok": true, "messageId": id})).into_response()
}

async fn fake_sidecar() -> (Arc<FakeSidecar>, String) {
    let fake = Arc::new(FakeSidecar::new());
    let app = Router::new()
        .fallback(any(fake_handler))
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (fake, format!("http://{address}"))
}

fn photon_config(url: &str, profile: &Path, extra: Value) -> PhotonConfig {
    let mut map = BTreeMap::from([
        ("project_id".to_owned(), json!("proj")),
        ("project_secret".to_owned(), json!("sec")),
        ("sidecar_token".to_owned(), json!("tok")),
        ("sidecar_url".to_owned(), json!(url)),
        ("profile_root".to_owned(), json!(profile)),
    ]);
    if let Some(object) = extra.as_object() {
        for (key, value) in object {
            map.insert(key.clone(), value.clone());
        }
    }
    PhotonConfig::from_extra(&map, &|_| None)
}

#[test]
fn config_helpers_and_formatting() {
    assert!(is_e164("+15551234567"));
    assert!(!is_e164("15551234567"));
    assert!(!is_e164("+0123456789"));
    assert_eq!(
        format_richlink_content(&json!({"url": "https://e.test", "title": "T", "summary": "T"})),
        "T\nhttps://e.test"
    );
    assert_eq!(
        format_richlink_content(&json!({})),
        "[Photon rich link received with no URL]"
    );
    assert_eq!(
        url_only_candidate("https://example.test/a"),
        Some("https://example.test/a".to_owned())
    );
    assert_eq!(url_only_candidate("see https://example.test"), None);

    let mut extra = BTreeMap::new();
    extra.insert("sidecar_url".into(), json!("http://127.0.0.1:9/"));
    let cfg = PhotonConfig::from_extra(&extra, &|_| None);
    assert_eq!(cfg.sidecar_base(), "http://127.0.0.1:9");
    assert_eq!(cfg.max_message_length, MAX_MESSAGE_LENGTH);
    assert!(!cfg.configured());
}

async fn start_platform(
    url: &str,
    profile: &Path,
    extra: Value,
) -> (
    PhotonPlatform,
    mpsc::Receiver<MessageEvent>,
    CancellationToken,
    tokio::task::JoinHandle<anyhow::Result<()>>,
) {
    let platform = PhotonPlatform::new(photon_config(url, profile, extra)).unwrap();
    assert!(platform.connect().await.unwrap());
    let (tx, rx) = mpsc::channel(16);
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let listen = PhotonPlatform {
        inner: platform.inner.clone(),
    };
    let handle = tokio::spawn(async move { listen.listen(tx, stop).await });
    (platform, rx, shutdown, handle)
}

#[tokio::test]
async fn inbound_normalization_dedup_mentions_media_and_replies() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, url) = fake_sidecar().await;
    let (platform, mut rx, shutdown, listener) = start_platform(
        &url,
        dir.path(),
        json!({
            "require_mention": true,
            "allowed_users": ["+1555"],
            "max_inline_attachment_bytes": 1024
        }),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(2), fake.connected.notified())
        .await
        .unwrap();

    let dm = json!({
        "messageId": "m1",
        "space": {"id": "any;-;+1555", "type": "dm"},
        "sender": {"id": "+1555"},
        "content": {"type": "text", "text": "hello phot"},
        "timestamp": "2026-01-01T00:00:00Z"
    });
    let _ = fake.events.send(dm.to_string());
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "hello phot");
    assert_eq!(event.source.platform.as_str(), "photon");
    assert_eq!(event.source.chat_id, "any;-;+1555");
    assert_eq!(event.source.user_id.as_deref(), Some("+1555"));
    assert!(event.timestamp.is_some());
    // Duplicate message id is dropped.
    let _ = fake.events.send(dm.to_string());
    // Unknown content type still surfaces a marker.
    let _ = fake.events.send(
        json!({"messageId": "m2", "space": {"id": "any;-;+1555", "type": "dm"}, "content": {"type": "mystery"}}).to_string(),
    );
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "[Photon content type not handled: mystery]");
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    // Poll vote becomes text; deselection is dropped.
    let _ = fake.events.send(
        json!({
            "messageId": "poll-1",
            "space": {"id": "any;-;+1555", "type": "dm"},
            "content": {"type": "poll_option", "title": "Option B", "selected": true}
        })
        .to_string(),
    );
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "Option B");
    let _ = fake.events.send(
        json!({
            "messageId": "poll-2",
            "space": {"id": "any;-;+1555", "type": "dm"},
            "content": {"type": "poll_option", "title": "Option B", "selected": false}
        })
        .to_string(),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    // Group mention gate and stripping.
    let _ = fake.events.send(
        json!({
            "messageId": "g0", "space": {"id": "group-1", "type": "group"},
            "sender": {"id": "+1555"}, "content": {"type": "text", "text": "casual chatter"}
        })
        .to_string(),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );
    let _ = fake.events.send(
        json!({
            "messageId": "g1", "space": {"id": "group-1", "type": "group"},
            "sender": {"id": "+1555"}, "content": {"type": "text", "text": "hermes, hello team"}
        })
        .to_string(),
    );
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "hello team");
    assert_eq!(event.source.chat_type, ChatType::Group);

    // Inline voice attachment is decoded and cached.
    let data = crate::codec::base64_encode(b"voice-data");
    let _ = fake.events.send(
        json!({
            "messageId": "v1", "space": {"id": "any;-;+1555", "type": "dm"},
            "content": {"type": "voice", "name": "voice.caf", "mimeType": "audio/x-caf", "data": data}
        })
        .to_string(),
    );
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.message_type, MessageType::Voice);
    assert_eq!(event.text, "(voice)");
    assert_eq!(event.media.len(), 1);
    assert_eq!(event.media[0].kind, MessageType::Voice);
    assert_eq!(event.media[0].mime_type.as_deref(), Some("audio/x-caf"));
    assert!(Path::new(&event.media[0].location).exists());

    // Grouped mixed payload keeps text and attachment.
    let _ = fake.events.send(
        json!({
            "messageId": "grp-1", "space": {"id": "any;-;+1555", "type": "dm"},
            "content": {"type": "group", "items": [
                {"content": {"type": "text", "text": "caption"}},
                {"content": {"type": "attachment", "name": "file.txt", "mimeType": "text/plain", "data": data}}
            ]}
        })
        .to_string(),
    );
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(event.text.contains("caption"));
    assert_eq!(event.media.len(), 1);

    // Outbound send records the sent id/text; threaded reply resolves quoted text.
    let sent = platform
        .send("any;-;+1555", "hello from bot", None, None)
        .await;
    assert!(sent.success);
    assert_eq!(sent.message_id.as_deref(), Some("ph-1"));
    let _ = fake.events.send(
        json!({
            "messageId": "reply-1", "space": {"id": "any;-;+1555", "type": "dm"},
            "content": {
                "type": "reply",
                "targetMessageId": "ph-1",
                "targetDirection": "outbound",
                "content": {"type": "text", "text": "what did you say?"}
            }
        })
        .to_string(),
    );
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "what did you say?");
    assert_eq!(event.reply_to_message_id.as_deref(), Some("ph-1"));
    assert_eq!(event.reply_to_text.as_deref(), Some("hello from bot"));
    assert!(event.reply_to_is_own_message);

    // Reaction on our sent message routes; reaction on an unrelated message is ignored.
    let _ = fake.events.send(
        json!({
            "messageId": "r1", "space": {"id": "any;-;+1555", "type": "dm"},
            "content": {"type": "reaction", "targetMessageId": "ph-1", "emoji": "❤️"}
        })
        .to_string(),
    );
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "reaction:added:❤️");
    assert!(event.reply_to_is_own_message);
    let _ = fake.events.send(
        json!({
            "messageId": "r2", "space": {"id": "any;-;+1555", "type": "dm"},
            "content": {"type": "reaction", "targetMessageId": "other", "emoji": "❤️"}
        })
        .to_string(),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    drop(fake);
    shutdown.cancel();
    let _ = listener.await;
    platform.disconnect().await.unwrap();
}

#[tokio::test]
async fn outbound_send_media_poll_reactions_and_error_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, url) = fake_sidecar().await;
    let (platform, _rx, shutdown, listener) =
        start_platform(&url, dir.path(), json!({"allowed_users": ["+1555"]})).await;

    let result = platform
        .send("any;-;+1555", "hello **world**", None, None)
        .await;
    assert!(result.success);
    assert_eq!(result.message_id.as_deref(), Some("ph-1"));
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls[0].path, "/send");
    assert_eq!(calls[0].body["text"], json!("hello **world**"));
    assert_eq!(calls[0].body["format"], json!("markdown"));

    let result = platform
        .send("any;-;+1555", "https://example.test/page", None, None)
        .await;
    assert!(result.success);
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls.last().unwrap().path, "/send-richlink");
    assert_eq!(
        calls.last().unwrap().body["url"],
        json!("https://example.test/page")
    );

    // Richlink failure falls back to plain /send without markdown.
    fake.fail_richlink.store(true, Ordering::SeqCst);
    let result = platform
        .send("any;-;+1555", "https://example.test/page", None, None)
        .await;
    assert!(result.success);
    let calls = fake.calls.lock().unwrap().clone();
    let fallback = calls.last().unwrap();
    assert_eq!(fallback.path, "/send");
    assert!(fallback.body.get("format").is_none());

    // Permanent sidecar failure classification.
    fake.fail_send.store(true, Ordering::SeqCst);
    let result = platform.send("any;-;+1555", "hello", None, None).await;
    assert!(!result.success);
    assert_eq!(result.error_kind, Some(SendErrorKind::Forbidden));
    assert!(!result.retryable);
    fake.fail_send.store(false, Ordering::SeqCst);

    // Attachment upload with policy-checked local file.
    let clip = dir.path().join("clip.caf");
    std::fs::write(&clip, b"voice").unwrap();
    let result = platform
        .send_media(
            "any;-;+1555",
            &MediaAttachment {
                kind: MessageType::Voice,
                location: clip.to_string_lossy().into_owned(),
                mime_type: Some("audio/x-caf".into()),
                file_name: Some("clip.caf".into()),
            },
            Some("listen"),
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let calls = fake.calls.lock().unwrap().clone();
    let upload = calls.last().unwrap();
    assert_eq!(upload.path, "/send-attachment");
    assert_eq!(upload.body["kind"], json!("voice"));
    assert_eq!(upload.body["name"], json!("clip.caf"));
    assert_eq!(upload.body["caption"], json!("listen"));

    // Clarify renders a native poll for multiple choices and text fallback otherwise.
    let result = platform
        .send_clarify(
            "any;-;+1555",
            "Pick one",
            &["A".into(), "B".into()],
            false,
            "cid",
            "sk",
            None,
        )
        .await;
    assert!(result.success);
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls.last().unwrap().path, "/send-poll");
    assert_eq!(calls.last().unwrap().body["options"], json!(["A", "B"]));
    let result = platform
        .send_clarify(
            "any;-;+1555",
            "Only one",
            &["A".into()],
            false,
            "cid",
            "sk",
            None,
        )
        .await;
    assert!(result.success);
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls.last().unwrap().path, "/send");
    assert!(
        calls.last().unwrap().body["text"]
            .as_str()
            .unwrap()
            .contains("Reply with a number")
    );

    // Reactions/typing/unreact and processing lifecycle.
    let result = platform.react("any;-;+1555", "ph-1", "👍").await;
    assert!(result.success);
    let result = platform.remove_reaction("any;-;+1555", "ph-1", "👍").await;
    assert!(result.success);
    platform.send_typing("any;-;+1555").await.unwrap();
    let calls_before = fake.calls.lock().unwrap().len();
    platform.send_typing("any;-;+1555").await.unwrap();
    assert_eq!(fake.calls.lock().unwrap().len(), calls_before);
    let event = MessageEvent::text(
        {
            let mut source = SessionSource::new(PlatformId::new("photon"), "any;-;+1555");
            source.user_id = Some("+1555".into());
            source
        },
        "hi",
    );
    let mut event = event;
    event.message_id = Some("m-life".into());
    platform.on_processing_start(&event).await;
    platform.on_processing_complete(&event, true).await;
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.path == "/react")
    );
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.path == "/unreact")
    );
    // Missing media path rejected before contacting the sidecar.
    let result = platform
        .send_media(
            "any;-;+1555",
            &MediaAttachment {
                kind: MessageType::Document,
                location: "/missing/file.txt".into(),
                mime_type: None,
                file_name: None,
            },
            None,
        )
        .await;
    assert!(!result.success);

    shutdown.cancel();
    let _ = listener.await;
    platform.disconnect().await.unwrap();
}
