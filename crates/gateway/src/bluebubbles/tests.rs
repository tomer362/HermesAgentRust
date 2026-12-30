use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::*;

#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    body: String,
}

#[derive(Default)]
struct FakeBlueBubbles {
    calls: Mutex<Vec<Call>>,
    chats: Mutex<Value>,
    fail_text: Mutex<bool>,
}

async fn fake_handler(
    State(fake): State<Arc<FakeBlueBubbles>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Response {
    let path = uri.path().to_owned();
    let query = uri.query().unwrap_or("").to_owned();
    let body_text = String::from_utf8_lossy(&body).into_owned();
    fake.calls.lock().unwrap().push(Call {
        method: method.as_str().to_owned(),
        path: path.clone(),
        body: body_text.clone(),
    });
    let authorized = query.contains("password=secret") || body_text.contains("password=secret");
    if !authorized {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    match (method.as_str(), path.as_str()) {
        ("GET", "/api/v1/ping") | ("GET", "/api/v1/server/info") => {
            if path.ends_with("server/info") {
                return axum::Json(
                    json!({"status": 200, "data": {"private_api": true, "helper_connected": true}}),
                )
                .into_response();
            }
            axum::Json(json!({"status": 200})).into_response()
        }
        ("GET", "/api/v1/webhook") => {
            axum::Json(json!({"status": 200, "data": []})).into_response()
        }
        ("POST", "/api/v1/webhook") => {
            axum::Json(json!({"status": 200, "data": {"id": 7}})).into_response()
        }
        ("DELETE", path) if path.starts_with("/api/v1/webhook/") => {
            axum::Json(json!({"status": 200})).into_response()
        }
        ("POST", "/api/v1/chat/query") => {
            let chats = fake.chats.lock().unwrap().clone();
            axum::Json(json!({"status": 200, "data": chats})).into_response()
        }
        ("POST", "/api/v1/message/text") => {
            if *fake.fail_text.lock().unwrap() {
                return (StatusCode::INTERNAL_SERVER_ERROR, "boom secret").into_response();
            }
            axum::Json(json!({"status": 200, "data": {"guid": "sent-guid"}})).into_response()
        }
        ("POST", "/api/v1/message/attachment") => {
            axum::Json(json!({"status": 200, "data": {"guid": "att-sent"}})).into_response()
        }
        ("GET", path) if path.starts_with("/api/v1/attachment/") && path.ends_with("/download") => {
            b"\x89PNG\r\n\x1a\nbluebubbles-image"
                .to_vec()
                .into_response()
        }
        ("POST", path) if path.starts_with("/api/v1/chat/") && path.ends_with("/read") => {
            StatusCode::OK.into_response()
        }
        ("POST", path) if path.starts_with("/api/v1/chat/") && path.ends_with("/typing") => {
            StatusCode::OK.into_response()
        }
        ("GET", path) if path.starts_with("/api/v1/chat/") => axum::Json(json!({
            "status": 200,
            "data": {
                "displayName": "Family",
                "chatIdentifier": "chat123",
                "participants": [{"address": "+1555"}, {"address": "user@example.com"}]
            }
        }))
        .into_response(),
        _ => (StatusCode::NOT_FOUND, "unknown").into_response(),
    }
}

async fn fake_bluebubbles() -> (Arc<FakeBlueBubbles>, String) {
    let fake = Arc::new(FakeBlueBubbles::default());
    *fake.chats.lock().unwrap() = json!([{
        "guid": "iMessage;-;user@example.com",
        "chatIdentifier": "user@example.com",
        "participants": [{"address": "user@example.com"}]
    }]);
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

fn cfg(server: &str, extra: BTreeMap<String, Value>) -> BlueBubblesConfig {
    let mut base = BTreeMap::new();
    base.insert("server_url".into(), json!(server));
    base.insert("password".into(), json!("secret"));
    base.insert("webhook_host".into(), json!("127.0.0.1"));
    base.insert("webhook_port".into(), json!(0));
    for (key, value) in extra {
        base.insert(key, value);
    }
    BlueBubblesConfig::from_extra(&base, &|_| None)
}

#[test]
fn config_normalization_and_formatting() {
    let parsed = BlueBubblesConfig::from_extra(
        &BTreeMap::from([
            ("server_url".to_owned(), json!("localhost:1234/")),
            ("password".to_owned(), json!("secret")),
            ("webhook_path".to_owned(), json!("hook")),
        ]),
        &|_| None,
    );
    assert_eq!(parsed.server_url, "http://localhost:1234");
    assert_eq!(parsed.webhook_path, "/hook");
    assert!(parsed.api_url("/api/v1/ping").contains("password=secret"));
    let blank = BlueBubblesConfig::from_extra(
        &BTreeMap::from([
            ("server_url".to_owned(), json!("http://localhost:1234")),
            ("password".to_owned(), json!("   ")),
        ]),
        &|_| None,
    );
    assert_eq!(blank.password, "");
    assert!(!blank.configured());

    assert_eq!(
        format_message("Use /api_v2 with FEATURE_FLAG_NAME and config_file.json"),
        "Use /api_v2 with FEATURE_FLAG_NAME and config_file.json"
    );
    assert_eq!(format_message("## Heading\ntext"), "Heading\ntext");
    assert_eq!(
        format_message("**bold** [docs](https://example.test)"),
        "bold docs (https://example.test)"
    );
}

#[test]
fn payload_classification_ignores_self_echoes_and_tapbacks() {
    let payload = json!({
        "type": "new-message",
        "data": {
            "guid": "msg-1",
            "text": "hello",
            "handle": {"address": "user@example.com"},
            "isFromMe": false,
            "chats": [{"guid": "iMessage;-;user@example.com"}]
        }
    });
    let parsed = parse_webhook_payload(&serde_json::to_vec(&payload).unwrap()).unwrap();
    let classified = classify_webhook(&parsed).unwrap();
    assert_eq!(classified.text, "hello");
    assert_eq!(classified.sender.as_deref(), Some("user@example.com"));
    assert_eq!(
        classified.chat_guid.as_deref(),
        Some("iMessage;-;user@example.com")
    );
    assert_eq!(classified.message_id.as_deref(), Some("msg-1"));
    assert!(!classified.is_group);

    let mut own = payload.clone();
    own["data"]["isFromMe"] = json!(true);
    assert!(classify_webhook(&own).is_none());
    let mut tapback = payload.clone();
    tapback["data"]["associatedMessageType"] = json!(2001);
    assert!(classify_webhook(&tapback).is_none());
    let mut non_message = payload.clone();
    non_message["type"] = json!("typing-indicator");
    assert!(classify_webhook(&non_message).is_none());

    let form = b"payload=%7B%22text%22%3A%22form%20hello%22%7D";
    let form_payload = parse_webhook_payload(form).unwrap();
    assert_eq!(form_payload["text"], json!("form hello"));

    let fallback = json!({"data": {"text": "hi", "handle": {"address": "user@example.com"}}});
    let classified = classify_webhook(&fallback).unwrap();
    assert_eq!(
        classified.chat_identifier.as_deref(),
        Some("user@example.com")
    );
}

#[tokio::test]
async fn send_resolves_guid_strictly_and_uses_private_reply() {
    let (fake, url) = fake_bluebubbles().await;
    let temp = tempfile::tempdir().unwrap();
    let mut extra = BTreeMap::new();
    extra.insert("profile_root".into(), json!(temp.path()));
    let platform = BlueBubblesPlatform::new(cfg(&url, extra)).unwrap();
    assert!(platform.connect().await.unwrap());

    // Strict resolution: participant-only match is never returned.
    *fake.chats.lock().unwrap() = json!([{
        "guid": "iMessage;+;group-guid",
        "chatIdentifier": "group-chat",
        "participants": [{"address": "other@example.com"}]
    }]);
    assert!(
        platform
            .resolve_chat_guid("other@example.com")
            .await
            .is_none()
    );

    *fake.chats.lock().unwrap() = json!([{
        "guid": "iMessage;-;user@example.com",
        "chatIdentifier": "user@example.com"
    }]);
    let result = platform
        .send(
            "user@example.com",
            "para one\n\npara two",
            Some("orig-1"),
            None,
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let calls = fake.calls.lock().unwrap().clone();
    let sends: Vec<&Call> = calls
        .iter()
        .filter(|call| call.method == "POST" && call.path == "/api/v1/message/text")
        .collect();
    assert_eq!(sends.len(), 2);
    let first: Value = serde_json::from_str(&sends[0].body).unwrap();
    assert_eq!(first["chatGuid"], json!("iMessage;-;user@example.com"));
    assert_eq!(first["message"], json!("para one"));
    assert_eq!(first["method"], json!("private-api"));
    assert_eq!(first["selectedMessageGuid"], json!("orig-1"));
    let second: Value = serde_json::from_str(&sends[1].body).unwrap();
    assert_eq!(second["message"], json!("para two"));

    // Attachment upload is multipart and voice sets isAudioMessage.
    let dir = tempfile::tempdir().unwrap();
    let voice = dir.path().join("memo.caf");
    std::fs::write(&voice, b"caf-bytes").unwrap();
    let result = platform
        .send_media(
            "user@example.com",
            &MediaAttachment {
                kind: MessageType::Voice,
                location: voice.to_string_lossy().into_owned(),
                mime_type: Some("audio/x-caf".into()),
                file_name: Some("memo.caf".into()),
            },
            Some("caption"),
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let calls = fake.calls.lock().unwrap().clone();
    let upload = calls
        .iter()
        .find(|call| call.path == "/api/v1/message/attachment")
        .unwrap();
    assert!(upload.body.contains("isAudioMessage"));
    assert!(upload.body.contains("memo.caf"));
    assert!(upload.body.contains("caf-bytes"));

    // Errors redact the server password.
    *fake.fail_text.lock().unwrap() = true;
    let failed = platform
        .send("iMessage;-;user@example.com", "hello", None, None)
        .await;
    assert!(!failed.success);
    assert!(!failed.error.as_deref().unwrap_or("").contains("secret"));
    platform.disconnect().await.unwrap();
}

#[tokio::test]
async fn webhook_mention_gate_attachment_authorization_and_read_receipts() {
    let (fake, url) = fake_bluebubbles().await;
    let temp = tempfile::tempdir().unwrap();
    let extra = BTreeMap::from([
        ("allowed_users".to_owned(), json!(["+1555"])),
        ("require_mention".to_owned(), json!(true)),
        ("profile_root".to_owned(), json!(temp.path())),
    ]);
    let platform = BlueBubblesPlatform::new(cfg(&url, extra)).unwrap();
    assert!(platform.connect().await.unwrap());
    let port = platform.bound_port().unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let listen = BlueBubblesPlatform {
        inner: platform.inner.clone(),
    };
    let listener = tokio::spawn(async move { listen.listen(tx, stop).await });
    tokio::task::yield_now().await;
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    let webhook_url = format!("{base}{}?password=secret", platform.config().webhook_path);

    let unmentioned = json!({
        "type": "new-message",
        "data": {
            "guid": "msg-0",
            "text": "casual family chatter",
            "handle": {"address": "+1555"},
            "isFromMe": false,
            "isGroup": true,
            "chats": [{"guid": "iMessage;+;family"}],
            "attachments": [{"guid": "att0", "mimeType": "image/png"}]
        }
    });
    let response = client
        .post(&webhook_url)
        .json(&unmentioned)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    let mentioned = json!({
        "type": "new-message",
        "data": {
            "guid": "msg-1",
            "text": "hermes hello there",
            "handle": {"address": "+1555"},
            "isFromMe": false,
            "isGroup": true,
            "chats": [{"guid": "iMessage;+;family"}],
            "attachments": [{"guid": "att1", "mimeType": "image/png", "transferName": "photo.png"}]
        }
    });
    let response = client
        .post(&webhook_url)
        .json(&mentioned)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "hello there");
    assert_eq!(event.source.chat_id, "iMessage;+;family");
    assert_eq!(event.source.chat_type, ChatType::Group);
    assert_eq!(event.message_type, MessageType::Photo);
    assert_eq!(event.media.len(), 1);
    assert!(Path::new(&event.media[0].location).exists());

    // Unauthorized sender's attachment is not downloaded and the message still dispatches.
    let unauthorized = json!({
        "type": "new-message",
        "data": {
            "guid": "msg-2",
            "text": "hermes hi",
            "handle": {"address": "+1999"},
            "isFromMe": false,
            "isGroup": false,
            "chatGuid": "iMessage;-;+1999",
            "attachments": [{"guid": "att2", "mimeType": "image/png"}]
        }
    });
    let response = client
        .post(&webhook_url)
        .json(&unauthorized)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "hermes hi");
    assert!(event.media.is_empty());
    assert!(
        !fake
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.path.contains("/attachment/att2/"))
    );

    // Missing or wrong password is rejected before parsing.
    let response = client
        .post(format!("{base}{}", platform.config().webhook_path))
        .json(&unauthorized)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 401);

    // Private API typing/read actions resolve the chat GUID.
    assert!(platform.mark_read("iMessage;-;user@example.com").await);
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.method == "POST" && call.path.ends_with("/read"))
    );
    let info = platform.chat_info("iMessage;-;user@example.com").await;
    assert_eq!(info["name"], json!("Family"));

    shutdown.cancel();
    let _ = listener.await;
    platform.disconnect().await.unwrap();
}
