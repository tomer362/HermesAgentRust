use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State as AxumState;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::codec::{base64_encode, hmac_sha256};

#[derive(Default)]
struct FakeLine {
    replies: Mutex<Vec<Value>>,
    pushes: Mutex<Vec<Value>>,
    content: Mutex<Vec<u8>>,
}

async fn fake_handler(
    AxumState(fake): AxumState<Arc<FakeLine>>,
    method: axum::http::Method,
    uri: axum::http::Uri,
    body: Bytes,
) -> Response {
    let path = uri.path();
    if method == axum::http::Method::GET && path == "/v2/bot/info" {
        return axum::Json(json!({"userId": "Ubot"})).into_response();
    }
    if method == axum::http::Method::POST && path == "/v2/bot/message/reply" {
        let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        if parsed.get("replyToken").and_then(Value::as_str) == Some("expired") {
            return (StatusCode::BAD_REQUEST, "expired reply token").into_response();
        }
        fake.replies.lock().unwrap().push(parsed);
        return StatusCode::OK.into_response();
    }
    if method == axum::http::Method::POST && path == "/v2/bot/message/push" {
        let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        fake.pushes.lock().unwrap().push(parsed);
        return StatusCode::OK.into_response();
    }
    if method == axum::http::Method::GET
        && path.starts_with("/v2/bot/message/")
        && path.ends_with("/content")
    {
        return fake.content.lock().unwrap().clone().into_response();
    }
    if method == axum::http::Method::POST && path == "/v2/bot/chat/loading/start" {
        return StatusCode::OK.into_response();
    }
    (StatusCode::NOT_FOUND, "unknown").into_response()
}

async fn fake_line() -> (Arc<FakeLine>, String) {
    let fake = Arc::new(FakeLine::default());
    let app = Router::new()
        .fallback(axum::routing::any(fake_handler))
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (fake, format!("http://{address}"))
}

fn signed_headers(secret: &str, body: &[u8]) -> Vec<(&'static str, String)> {
    let signature = base64_encode(&hmac_sha256(secret.as_bytes(), body));
    vec![("x-line-signature", signature)]
}

fn line_config(api: &str, profile: &std::path::Path) -> LineConfig {
    LineConfig {
        channel_access_token: "tok".into(),
        channel_secret: "sec".into(),
        host: Some("127.0.0.1".into()),
        port: 0,
        api_base: api.to_owned(),
        data_base: api.to_owned(),
        allow_all_users: true,
        max_body_bytes: WEBHOOK_BODY_MAX_BYTES,
        profile_root: Some(profile.to_path_buf()),
        ..LineConfig::default()
    }
}

fn message_event(event_id: &str, chat_id: &str, msg_type: &str, extra: Value) -> Value {
    let mut message = json!({"id": "m1", "type": msg_type});
    if let Some(obj) = extra.as_object() {
        for (k, v) in obj {
            message[k] = v.clone();
        }
    }
    json!({
        "type": "message",
        "webhookEventId": event_id,
        "replyToken": "reply-1",
        "source": {"type": "user", "userId": chat_id},
        "message": message,
    })
}

#[test]
fn signature_source_allowlist_and_request_cache_helpers() {
    let body = b"{\"events\":[]}";
    let sig = base64_encode(&hmac_sha256(b"secret", body));
    assert!(verify_line_signature(body, &sig, "secret"));
    assert!(!verify_line_signature(body, &sig, "other"));
    assert!(!verify_line_signature(body, "AAAA", ""));

    let (id, chat_type) = resolve_chat(&json!({"type": "group", "groupId": "C1", "userId": "U1"}));
    assert_eq!(id, "C1");
    assert_eq!(chat_type, ChatType::Group);
    assert_eq!(
        resolve_chat(&json!({"type": "room", "roomId": "R1"})).1,
        ChatType::Channel
    );

    let user = json!({"type": "user", "userId": "Uok"});
    assert!(allowed_for_source(&user, false, &["Uok".into()], &[], &[]));
    assert!(allowed_for_source(&user, true, &[], &[], &[]));
    assert!(!allowed_for_source(&user, false, &[], &[], &[]));

    let mut cache = RequestCache::default();
    let rid = cache.register_pending("Uchat");
    assert_eq!(cache.get(&rid).unwrap().state, State::Pending);
    cache.set_ready(&rid, "answer");
    let other = cache.register_pending("Uother");
    cache.set_ready(&other, "other");
    cache.mark_delivered(&rid);
    cache.set_ready(&rid, "late");
    assert_eq!(cache.get(&rid).unwrap().state, State::Delivered);
    assert_eq!(cache.get(&rid).unwrap().payload, "answer");
}

#[test]
fn markdown_strip_chunking_and_postback_template() {
    assert_eq!(strip_markdown_preserving_urls("**hello**"), "hello");
    assert_eq!(strip_markdown_preserving_urls("*hello*"), "hello");
    assert_eq!(
        strip_markdown_preserving_urls("[docs](https://example.test)"),
        "docs (https://example.test)"
    );
    let long = vec!["x".repeat(100); 100].join("\n\n");
    let chunks = split_for_line(&long, LINE_SAFE_BUBBLE_CHARS);
    assert!(chunks.len() <= LINE_MAX_MESSAGES_PER_CALL);
    assert!(
        chunks
            .iter()
            .all(|c| c.chars().count() <= LINE_SAFE_BUBBLE_CHARS)
    );
    for chunk in split_for_line("para1\n\npara2\n\npara3", 8) {
        assert!(chunk.chars().count() <= 8);
    }
    let template = build_postback_button_message("thinking", "Get answer", "req-1");
    assert_eq!(template["type"], "template");
    assert_eq!(template["template"]["type"], "buttons");
    let data = template["template"]["actions"][0]["data"].as_str().unwrap();
    let parsed: Value = serde_json::from_str(data).unwrap();
    assert_eq!(parsed["request_id"], "req-1");
    assert_eq!(template["template"]["actions"][0]["label"], "Get answer");
}

#[test]
fn config_parses_extra_and_env_fallbacks() {
    let mut extra = BTreeMap::new();
    extra.insert("channel_access_token".into(), json!("extra-tok"));
    extra.insert("port".into(), json!(9001));
    extra.insert("allowed_groups".into(), json!(["C1"]));
    let env = |name: &str| match name {
        "LINE_CHANNEL_SECRET" => Some(" env-sec \n".to_owned()),
        "LINE_PUBLIC_URL" => Some("https://tunnel.example/".to_owned()),
        _ => None,
    };
    let cfg = LineConfig::from_extra(&extra, &env);
    assert_eq!(cfg.channel_access_token, "extra-tok");
    assert_eq!(cfg.channel_secret, "env-sec");
    assert_eq!(cfg.port, 9001);
    assert_eq!(cfg.public_url, "https://tunnel.example");
    assert_eq!(cfg.allowed_groups, vec!["C1"]);
    assert_eq!(cfg.webhook_path, "/line/webhook");
}

#[tokio::test]
async fn webhook_verifies_signature_dedupes_and_uses_reply_then_push() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, api) = fake_line().await;
    let platform = LinePlatform::new(line_config(&api, dir.path())).unwrap();
    assert!(platform.connect().await.unwrap());
    let port = platform.bound_port().unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let listen_platform = LinePlatform {
        inner: platform.inner.clone(),
    };
    let listener = tokio::spawn(async move { listen_platform.listen(tx, stop).await });
    tokio::task::yield_now().await;

    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}{}", platform.config().webhook_path);
    let payload =
        json!({"events": [message_event("evt-1", "U1", "text", json!({"text": "hello"}))]});
    let body = serde_json::to_vec(&payload).unwrap();
    let headers = signed_headers("sec", &body);
    let response = client
        .post(&url)
        .header(headers[0].0, &headers[0].1)
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    // Duplicate webhook redelivery is dropped.
    let response = client
        .post(&url)
        .header(headers[0].0, &headers[0].1)
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "hello");
    assert_eq!(event.source.chat_id, "U1");
    assert_eq!(event.source.user_id.as_deref(), Some("U1"));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    // Tampered signature and bad JSON fail closed.
    let resp = client
        .post(&url)
        .header("x-line-signature", "bad")
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 401);
    let invalid = b"not json";
    let invalid_sig = base64_encode(&hmac_sha256(b"sec", invalid));
    let resp = client
        .post(&url)
        .header("x-line-signature", invalid_sig)
        .body(invalid.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 400);

    // First send prefers the stashed reply token, second uses Push.
    let result = platform.send("U1", "**hello** there", None, None).await;
    assert!(result.success);
    assert_eq!(result.message_id.as_deref(), Some("reply-1"));
    let result = platform.send("U1", "second", None, None).await;
    assert!(result.success);
    assert_eq!(fake.replies.lock().unwrap().len(), 1);
    assert_eq!(fake.pushes.lock().unwrap().len(), 1);
    let reply_body = fake.replies.lock().unwrap()[0].clone();
    assert_eq!(reply_body["messages"][0]["text"], "hello there");
    let push_body = fake.pushes.lock().unwrap()[0].clone();
    assert_eq!(push_body["to"], "U1");

    // Expired reply token falls back to Push.
    tokio::time::sleep(Duration::from_millis(5)).await;
    {
        platform.inner.reply_tokens.lock().unwrap().insert(
            "U2".into(),
            ("expired".into(), Instant::now() + Duration::from_secs(10)),
        );
    }
    let result = platform.send("U2", "fallback", None, None).await;
    assert!(result.success);

    shutdown.cancel();
    let _ = listener.await;
    platform.disconnect().await.unwrap();
}

#[tokio::test]
async fn inbound_image_media_is_cached_and_slow_postback_delivers_cached_answer() {
    let dir = tempfile::tempdir().unwrap();
    let (fake, api) = fake_line().await;
    *fake.content.lock().unwrap() = b"\x89PNG\r\n\x1a\ncached-image".to_vec();
    let mut cfg = line_config(&api, dir.path());
    cfg.profile_root = Some(dir.path().to_path_buf());
    let platform = LinePlatform::new(cfg).unwrap();
    assert!(platform.connect().await.unwrap());
    let port = platform.bound_port().unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let listen_platform = LinePlatform {
        inner: platform.inner.clone(),
    };
    let listener = tokio::spawn(async move { listen_platform.listen(tx, stop).await });
    tokio::task::yield_now().await;

    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{port}/line/webhook");
    let payload = json!({"events": [message_event("evt-img", "U1", "image", json!({}))]});
    let body = serde_json::to_vec(&payload).unwrap();
    let headers = signed_headers("sec", &body);
    let response = client
        .post(&url)
        .header(headers[0].0, &headers[0].1)
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "[image]");
    assert_eq!(event.message_type, MessageType::Photo);
    assert_eq!(event.media.len(), 1);
    assert!(std::path::Path::new(&event.media[0].location).exists());

    // Slow postback: send a text event so a reply token exists, fire the button, then cache
    // the answer via send() and deliver it through a signed postback event.
    let payload = json!({"events": [{
        "type": "message", "webhookEventId": "evt-slow",
        "replyToken": "reply-2",
        "source": {"type": "user", "userId": "U9"},
        "message": {"id": "m2", "type": "text", "text": "question"}
    }]});
    let body = serde_json::to_vec(&payload).unwrap();
    let headers = signed_headers("sec", &body);
    let _ = client
        .post(&url)
        .header(headers[0].0, &headers[0].1)
        .body(body)
        .send()
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    let request_id = platform.fire_slow_postback("U9").await.unwrap().unwrap();
    // The button send consumed reply-2; simulate the tap with a fresh reply token.
    let cached = platform.send("U9", "final answer", None, None).await;
    assert!(cached.success);
    assert_eq!(cached.message_id.as_deref(), Some(request_id.as_str()));
    let tap = json!({"events": [{
        "type": "postback", "webhookEventId": "evt-tap", "replyToken": "reply-tap",
        "source": {"type": "user", "userId": "U9"},
        "postback": {"data": json!({"action": "show_response", "request_id": request_id}).to_string()}
    }]});
    let body = serde_json::to_vec(&tap).unwrap();
    let headers = signed_headers("sec", &body);
    let _ = client
        .post(&url)
        .header(headers[0].0, &headers[0].1)
        .body(body)
        .send()
        .await
        .unwrap();
    let replies = fake.replies.lock().unwrap().clone();
    let last = replies.last().unwrap();
    assert_eq!(last["messages"][0]["text"], "final answer");

    // Postback from another chat cannot read the cached answer.
    let rid2 = platform.inner.cache.lock().unwrap().register_pending("U9");
    platform
        .inner
        .cache
        .lock()
        .unwrap()
        .set_ready(&rid2, "secret answer");
    let tap_other = json!({"events": [{
        "type": "postback", "webhookEventId": "evt-tap-other", "replyToken": "reply-other",
        "source": {"type": "user", "userId": "U10"},
        "postback": {"data": json!({"action": "show_response", "request_id": rid2}).to_string()}
    }]});
    let body = serde_json::to_vec(&tap_other).unwrap();
    let headers = signed_headers("sec", &body);
    let _ = client
        .post(&url)
        .header(headers[0].0, &headers[0].1)
        .body(body)
        .send()
        .await
        .unwrap();
    let replies = fake.replies.lock().unwrap().clone();
    assert_ne!(
        replies.last().unwrap()["messages"][0]["text"],
        "secret answer"
    );

    // Media endpoint serves authored file only for a registered token.
    let path = std::path::Path::new(&replies[0]["messages"][0]["text"].as_str().unwrap_or(""))
        .to_path_buf();
    let _ = path;
    let media_file = dir.path().join("photo.png");
    std::fs::write(&media_file, b"png").unwrap();
    let token = platform.register_media_file(&media_file);
    let media_resp = client
        .get(format!(
            "http://127.0.0.1:{port}/line/media/{token}/photo.png"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(media_resp.status(), 200);
    let missing = client
        .get(format!("http://127.0.0.1:{port}/line/media/nope/photo.png"))
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 404);

    shutdown.cancel();
    let _ = listener.await;
    platform.disconnect().await.unwrap();
}
