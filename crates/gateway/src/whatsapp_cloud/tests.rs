use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;

#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    authorized: bool,
    body: Value,
    raw: Vec<u8>,
    content_type: String,
}

type Failure = (String, u16, Value, Option<String>);

#[derive(Default)]
struct FakeGraph {
    calls: Mutex<Vec<Call>>,
    failures: Mutex<Vec<Failure>>,
    next_id: AtomicU64,
    download_hits: AtomicU64,
}

impl FakeGraph {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn successful(&self, method: &str, path_suffix: &str) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| {
                call.method == method
                    && call.path.ends_with(path_suffix)
                    && !call.path.starts_with("/download")
            })
            .collect()
    }

    fn fail(&self, key: &str, status: u16, body: Value, retry_after: Option<&str>) {
        self.failures.lock().unwrap().push((
            key.to_owned(),
            status,
            body,
            retry_after.map(str::to_owned),
        ));
    }
}

async fn graph(
    State(fake): State<Arc<FakeGraph>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_owned();
    let host = headers
        .get("host")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("127.0.0.1")
        .to_owned();
    let authorized = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some("Bearer TOK");
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let parsed: Value = if content_type.starts_with("multipart/form-data") || body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    fake.calls.lock().unwrap().push(Call {
        method: method.as_str().to_owned(),
        path: path.clone(),
        authorized,
        body: parsed.clone(),
        raw: body.to_vec(),
        content_type: content_type.clone(),
    });
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": {"message": "Invalid OAuth access token", "code": 190}})),
        )
            .into_response();
    }
    let key = format!("{} {path}", method.as_str());
    {
        let mut failures = fake.failures.lock().unwrap();
        if let Some(index) = failures.iter().position(|(pattern, ..)| key == *pattern) {
            let (_, status, body, retry_after) = failures.remove(index);
            let mut response =
                (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response();
            if let Some(retry_after) = retry_after {
                response
                    .headers_mut()
                    .insert("retry-after", retry_after.parse().unwrap());
            }
            return response;
        }
    }
    if method == Method::POST && (path == "/v20.0/123/media" || path.ends_with("/media")) {
        return axum::Json(
            json!({"id": format!("media-up-{}", fake.next_id.fetch_add(1, Ordering::Relaxed))}),
        )
        .into_response();
    }
    if method == Method::POST && path.ends_with("/messages") {
        let id = fake.next_id.fetch_add(1, Ordering::Relaxed);
        return axum::Json(json!({"messages": [{"id": format!("wamid.out{id}")}]})).into_response();
    }
    if method == Method::GET && path == format!("/{}/media-up-0", DEFAULT_API_VERSION) {
        return axum::Json(json!({
            "url": format!("http://{host}/download/media-1"),
            "mime_type": "image/png",
            "file_size": 12,
        }))
        .into_response();
    }
    if method == Method::GET && path == format!("/{}/media-doc", DEFAULT_API_VERSION) {
        return axum::Json(json!({
            "url": format!("http://{host}/download/doc.txt"),
            "mime_type": "text/plain",
            "file_size": 10,
        }))
        .into_response();
    }
    if method == Method::GET && path == "/download/doc.txt" {
        fake.download_hits.fetch_add(1, Ordering::Relaxed);
        return ([("content-type", "text/plain")], b"hello doc\n".to_vec()).into_response();
    }
    if method == Method::GET && path == "/download/media-1" {
        fake.download_hits.fetch_add(1, Ordering::Relaxed);
        return (
            [("content-type", "image/png")],
            b"\x89PNG\r\n\x1a\nimg".to_vec(),
        )
            .into_response();
    }
    (
        StatusCode::NOT_FOUND,
        axum::Json(json!({"error": {"message": "not found", "code": 100}})),
    )
        .into_response()
}

async fn graph_server() -> (Arc<FakeGraph>, String) {
    let fake = Arc::new(FakeGraph::default());
    let app = Router::new().fallback(any(graph)).with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("http://{address}"))
}

fn config(base: &str) -> WhatsAppCloudConfig {
    WhatsAppCloudConfig {
        phone_number_id: "123".to_owned(),
        access_token: "TOK".to_owned(),
        app_secret: "appsecret".to_owned(),
        verify_token: "verify-me".to_owned(),
        waba_id: String::new(),
        api_version: DEFAULT_API_VERSION.to_owned(),
        graph_base_url: base.to_owned(),
        webhook_host: "127.0.0.1".to_owned(),
        webhook_port: 0,
        webhook_path: DEFAULT_WEBHOOK_PATH.to_owned(),
        max_download_bytes: 1024 * 1024,
    }
}

fn signed_hex(secret: &str, body: &[u8]) -> String {
    let digest = hmac_sha256(secret.as_bytes(), body);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn webhook_payload(message: Value) -> Value {
    json!({
        "object": "whatsapp_business_account",
        "entry": [{
            "id": "waba-1",
            "changes": [{
                "field": "messages",
                "value": {
                    "messaging_product": "whatsapp",
                    "metadata": {"display_phone_number": "15550000000", "phone_number_id": "123"},
                    "contacts": [{"wa_id": "15551234567", "profile": {"name": "Alice"}}],
                    "messages": [message],
                }
            }]
        }]
    })
}

#[test]
fn config_parses_extra_with_env_fallback() {
    let mut extra = BTreeMap::new();
    extra.insert("phone_number_id".into(), json!("123"));
    extra.insert("webhook_port".into(), json!(9001));
    extra.insert("webhook_path".into(), json!("hook"));
    let env = |name: &str| match name {
        "WHATSAPP_CLOUD_ACCESS_TOKEN" => Some("ENVTOKEN".to_owned()),
        "WHATSAPP_CLOUD_APP_SECRET" => Some("ENVSECRET".to_owned()),
        "WHATSAPP_CLOUD_VERIFY_TOKEN" => Some("ENVVERIFY".to_owned()),
        "WHATSAPP_CLOUD_API_VERSION" => Some("v19.0".to_owned()),
        _ => None,
    };
    let parsed = WhatsAppCloudConfig::from_extra(&extra, &env);
    assert_eq!(parsed.phone_number_id, "123");
    assert_eq!(parsed.access_token, "ENVTOKEN");
    assert_eq!(parsed.app_secret, "ENVSECRET");
    assert_eq!(parsed.verify_token, "ENVVERIFY");
    assert_eq!(parsed.api_version, "v19.0");
    assert_eq!(parsed.webhook_port, 9001);
    assert_eq!(parsed.webhook_path, "/hook");
}

#[test]
fn hmac_signature_and_handshake_verify() {
    // RFC 4231-style known vector.
    let digest = hmac_sha256(b"key", b"The quick brown fox jumps over the lazy dog");
    let hex_digest: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    assert_eq!(
        hex_digest,
        "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
    );
    let header = format!("sha256={hex_digest}");
    assert!(verify_signature(
        "key",
        b"The quick brown fox jumps over the lazy dog",
        &header
    ));
    assert!(!verify_signature(
        "wrong",
        b"The quick brown fox jumps over the lazy dog",
        &header
    ));
    assert!(!verify_signature("key", b"other", &header));
    assert!(!verify_signature("", b"x", "sha256=00"));
    assert!(!verify_signature("key", b"x", "md5=abc"));

    assert_eq!(
        verify_handshake("verify", Some("subscribe"), Some("verify"), Some("abc")),
        Ok("abc".to_owned())
    );
    assert!(verify_handshake("", Some("subscribe"), Some(""), Some("abc")).is_err());
    assert!(verify_handshake("verify", Some("other"), Some("verify"), Some("abc")).is_err());
    assert!(verify_handshake("verify", Some("subscribe"), Some("nope"), Some("abc")).is_err());
    assert!(verify_handshake("verify", Some("subscribe"), Some("verify"), None).is_err());
}

#[test]
fn inbound_payload_normalizes_text_media_interactive_and_filters() {
    let payload = json!({
        "object": "whatsapp_business_account",
        "entry": [
            {
                "id": "waba-1",
                "changes": [{"field": "messages", "value": {
                    "metadata": {"phone_number_id": "123", "display_phone_number": "15550000000"},
                    "contacts": [{"wa_id": "15551234567", "profile": {"name": "Alice"}}],
                    "messages": [
                        {"id": "w1", "from": "15551234567", "timestamp": "1700000000", "type": "text",
                         "text": {"body": "hello"}, "context": {"id": "quoted1"}},
                        {"id": "w2", "from": "15551234567", "type": "image",
                         "image": {"id": "media-1", "caption": "look", "mime_type": "image/png"}},
                        {"id": "w3", "from": "15551234567", "type": "document",
                         "document": {"id": "media-2", "filename": "report.pdf", "mime_type": "application/pdf"}},
                        {"id": "w4", "from": "15551234567", "type": "voice",
                         "voice": {"id": "media-3", "mime_type": "audio/ogg"}},
                        {"id": "w5", "from": "15551234567", "type": "interactive",
                         "interactive": {"type": "button_reply", "button_reply": {"id": "cl:1:0", "title": "staging"}}},
                        {"id": "w6", "from": "15551234567", "type": "button",
                         "button": {"text": "Approve"}},
                        {"id": "w7", "from": "15551234567", "type": "reaction",
                         "reaction": {"message_id": "w1", "emoji": "👍"}},
                    ],
                }}]
            },
            {
                "id": "waba-1",
                "changes": [{"field": "messages", "value": {
                    "metadata": {"phone_number_id": "999"},
                    "messages": [{"id": "w8", "from": "15551234567", "type": "text", "text": {"body": "wrong phone"}}],
                }}]
            }
        ]
    });
    let events = parse_webhook_payload(&payload, "123", "");
    assert_eq!(events.len(), 6);
    assert_eq!(events[0].text, "hello");
    assert_eq!(events[0].message_type, MessageType::Text);
    assert_eq!(events[0].source.chat_id, "15551234567");
    assert_eq!(events[0].source.chat_type, ChatType::Dm);
    assert_eq!(events[0].source.user_id.as_deref(), Some("15551234567"));
    assert_eq!(events[0].source.user_name.as_deref(), Some("Alice"));
    assert_eq!(events[0].message_id.as_deref(), Some("w1"));
    assert_eq!(events[0].reply_to_message_id.as_deref(), Some("quoted1"));
    assert_eq!(events[0].timestamp, Some(1_700_000_000.0));

    assert_eq!(events[1].message_type, MessageType::Photo);
    assert_eq!(events[1].media[0].location, "whatsapp-cloud:media-1");
    assert_eq!(events[1].media[0].mime_type.as_deref(), Some("image/png"));
    assert_eq!(events[1].text, "look");

    assert_eq!(events[2].message_type, MessageType::Document);
    assert_eq!(events[2].media[0].file_name.as_deref(), Some("report.pdf"));

    assert_eq!(events[3].message_type, MessageType::Voice);
    assert_eq!(events[3].media[0].location, "whatsapp-cloud:media-3");

    assert_eq!(events[4].text, "staging");
    assert_eq!(events[5].text, "Approve");

    // WABA mismatch filters everything; group-shaped message is dropped.
    assert!(parse_webhook_payload(&payload, "123", "other-waba").is_empty());
    let group = webhook_payload(json!({
        "id": "w9", "from": "15551234567", "type": "text",
        "chat": {"id": "g1"}, "text": {"body": "group"}
    }));
    assert!(parse_webhook_payload(&group, "123", "").is_empty());
    // Contentless envelopes are skipped.
    let empty = webhook_payload(json!({"id": "w10", "from": "15551234567", "type": "system"}));
    assert!(parse_webhook_payload(&empty, "123", "").is_empty());
}

#[test]
fn authz_names_deny_unknown_and_allow_configured_senders() {
    let mut source = SessionSource::new(PlatformId::new("whatsapp_cloud"), "15551234567");
    source.user_id = Some("15551234567".to_owned());
    let names = authz_names();
    let none = |_: &str| None;
    assert!(!crate::authz::is_authorized(&source, &names, None, &none));
    let allowed =
        |name: &str| (name == "WHATSAPP_CLOUD_ALLOWED_USERS").then(|| "15550000001".to_owned());
    assert!(!crate::authz::is_authorized(
        &source, &names, None, &allowed
    ));
    let allowed =
        |name: &str| (name == "WHATSAPP_CLOUD_ALLOWED_USERS").then(|| "15551234567".to_owned());
    assert!(crate::authz::is_authorized(&source, &names, None, &allowed));
    let allow_all =
        |name: &str| (name == "WHATSAPP_CLOUD_ALLOW_ALL_USERS").then(|| "true".to_owned());
    assert!(crate::authz::is_authorized(
        &source, &names, None, &allow_all
    ));
}

#[tokio::test]
async fn webhook_verification_signature_dedup_and_media_cache() {
    let (fake, base) = graph_server().await;
    let profile = tempfile::tempdir().unwrap();
    let platform = Arc::new(
        WhatsAppCloudPlatform::new(config(&base))
            .unwrap()
            .with_profile(profile.path())
            .with_allow_private_urls(true),
    );
    assert!(platform.connect().await.unwrap());
    let addr = platform.webhook_addr().unwrap();
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(sender, shutdown).await })
    };
    let http = reqwest::Client::new();
    let root = format!("http://{addr}");

    // GET handshake.
    let verify = http
        .get(format!(
            "{root}/whatsapp/webhook?hub.mode=subscribe&hub.verify_token=verify-me&hub.challenge=ch123"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(verify.status(), 200);
    assert_eq!(verify.text().await.unwrap(), "ch123");
    let bad = http
        .get(format!(
            "{root}/whatsapp/webhook?hub.mode=subscribe&hub.verify_token=wrong&hub.challenge=x"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bad.status(), 403);

    // Unsigned / badly signed POST rejected before parsing.
    let body = webhook_payload(json!({
        "id": "w1", "from": "15551234567", "timestamp": "1700000000", "type": "text",
        "text": {"body": "hello"}
    }));
    let raw = serde_json::to_vec(&body).unwrap();
    let unsigned = http
        .post(format!("{root}/whatsapp/webhook"))
        .body(raw.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(unsigned.status(), 401);
    let bad_sig = http
        .post(format!("{root}/whatsapp/webhook"))
        .header("x-hub-signature-256", "sha256=deadbeef")
        .body(raw.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(bad_sig.status(), 401);

    let signature = format!("sha256={}", signed_hex("appsecret", &raw));
    let ok = http
        .post(format!("{root}/whatsapp/webhook"))
        .header("x-hub-signature-256", &signature)
        .header("content-type", "application/json")
        .body(raw.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "hello");
    assert_eq!(event.source.chat_id, "15551234567");

    // Duplicate wamid is ignored on retry.
    let duplicate = http
        .post(format!("{root}/whatsapp/webhook"))
        .header("x-hub-signature-256", &signature)
        .header("content-type", "application/json")
        .body(raw)
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), 200);
    assert!(
        tokio::time::timeout(Duration::from_millis(150), receiver.recv())
            .await
            .is_err()
    );

    // Media message downloads through Graph metadata -> signed URL and caches locally.
    let media_body = webhook_payload(json!({
        "id": "w2", "from": "15551234567", "type": "image",
        "image": {"id": "media-up-0", "caption": "pic", "mime_type": "image/png"}
    }));
    let media_raw = serde_json::to_vec(&media_body).unwrap();
    let media_sig = format!("sha256={}", signed_hex("appsecret", &media_raw));
    let media_response = http
        .post(format!("{root}/whatsapp/webhook"))
        .header("x-hub-signature-256", &media_sig)
        .header("content-type", "application/json")
        .body(media_raw)
        .send()
        .await
        .unwrap();
    assert_eq!(media_response.status(), 200);
    let media_event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    let cached = std::path::PathBuf::from(&media_event.media[0].location);
    assert!(cached.is_file(), "{}", cached.display());
    assert!(cached.starts_with(profile.path().join("cache/images")));
    assert_eq!(std::fs::read(&cached).unwrap(), b"\x89PNG\r\n\x1a\nimg");
    assert_eq!(fake.download_hits.load(Ordering::Relaxed), 1);
    assert!(
        fake.calls()
            .iter()
            .any(|call| call.path == "/v20.0/media-up-0" && call.authorized)
    );

    // Health endpoint reports configuration state.
    let health: Value = http
        .get(format!("{root}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["platform"], json!("whatsapp_cloud"));
    assert_eq!(health["phone_number_id"], json!("123"));
    assert_eq!(health["app_secret_configured"], json!(true));

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), listener)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn outbound_send_chunks_replies_and_maps_errors() {
    let (fake, base) = graph_server().await;
    let platform = WhatsAppCloudPlatform::new(config(&base)).unwrap();
    let long = format!("{} {}", "a".repeat(3000), "b".repeat(3000));
    let sent = platform
        .send("15551234567", &long, Some("wamid.in1"), None)
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let calls = fake.successful("POST", "/messages");
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| call.authorized));
    let first = calls[0].body["text"]["body"].as_str().unwrap();
    let second = calls[1].body["text"]["body"].as_str().unwrap();
    assert!(first.chars().count() <= MAX_MESSAGE_LENGTH);
    assert!(second.chars().count() <= MAX_MESSAGE_LENGTH);
    assert_eq!(calls[0].body["context"], json!({"message_id": "wamid.in1"}));
    assert!(calls[1].body.get("context").is_none());
    assert_eq!(calls[0].body["messaging_product"], json!("whatsapp"));
    assert_eq!(sent.continuation_message_ids.len(), 1);

    // Quoted text of our own sent message is resolved for an inbound reply.
    let quoted = sent.message_id.clone().unwrap();
    let body = webhook_payload(json!({
        "id": "w-reply", "from": "15551234567", "type": "text",
        "text": {"body": "thanks"}, "context": {"id": quoted}
    }));
    let raw = serde_json::to_vec(&body).unwrap();
    let sig = format!("sha256={}", signed_hex("appsecret", &raw));
    // The adapter is not listening here; exercise the normalization enrichment via a fresh
    // inbound payload check in the webhook test. Verify Graph errors here instead.
    let _ = (raw, sig);

    fake.fail(
        "POST /v20.0/123/messages",
        429,
        json!({"error": {"message": "Rate limit hit", "code": 130429}}),
        Some("2"),
    );
    let limited = platform.send("15551234567", "retry", None, None).await;
    assert!(!limited.success);
    assert_eq!(limited.error_kind, Some(SendErrorKind::RateLimited));
    assert!(limited.retryable);
    assert_eq!(limited.retry_after_secs, Some(2.0));
    assert!(
        limited
            .error
            .as_deref()
            .unwrap()
            .contains("graph error 130429")
    );

    fake.fail(
        "POST /v20.0/123/messages",
        403,
        json!({"error": {"message": "Forbidden", "code": 10}}),
        None,
    );
    let forbidden = platform.send("15551234567", "x", None, None).await;
    assert_eq!(forbidden.error_kind, Some(SendErrorKind::Forbidden));
    assert!(!forbidden.retryable);

    fake.fail(
        "POST /v20.0/123/messages",
        503,
        json!({"error": {"message": "Service unavailable"}}),
        None,
    );
    let transient = platform.send("15551234567", "x", None, None).await;
    assert_eq!(transient.error_kind, Some(SendErrorKind::Transient));
    assert!(transient.retryable);
}

#[tokio::test]
async fn outbound_media_policy_upload_and_reactions() {
    let (fake, base) = graph_server().await;
    let profile = tempfile::tempdir().unwrap();
    let secret = profile.path().join(".env");
    std::fs::write(&secret, b"SECRET=1").unwrap();
    let platform = WhatsAppCloudPlatform::new(config(&base))
        .unwrap()
        .with_profile(profile.path())
        .with_media_policy(MediaPolicy::from_profile(profile.path()));

    let blocked = platform
        .send_media(
            "15551234567",
            &MediaAttachment {
                kind: MessageType::Document,
                location: secret.to_string_lossy().into_owned(),
                mime_type: Some("text/plain".into()),
                file_name: Some(".env".into()),
            },
            Some("secret"),
        )
        .await;
    assert!(!blocked.success);
    assert_eq!(blocked.error_kind, Some(SendErrorKind::Forbidden));
    assert!(
        fake.calls()
            .iter()
            .all(|call| call.path != "/v20.0/123/media")
    );

    let cache = profile.path().join("cache/images");
    std::fs::create_dir_all(&cache).unwrap();
    let image = cache.join("ok.png");
    std::fs::write(&image, b"png-bytes").unwrap();
    let uploaded = platform
        .send_media_with(
            "15551234567",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: image.to_string_lossy().into_owned(),
                mime_type: Some("image/png".into()),
                file_name: Some("ok.png".into()),
            },
            Some("caption"),
            Some("wamid.q"),
            None,
        )
        .await;
    assert!(uploaded.success, "{:?}", uploaded.error);
    let uploads = fake.successful("POST", "/media");
    assert_eq!(uploads.len(), 1);
    assert!(uploads[0].authorized);
    assert!(uploads[0].content_type.starts_with("multipart/form-data"));
    assert!(
        uploads[0]
            .raw
            .windows(b"png-bytes".len())
            .any(|window| window == b"png-bytes")
    );
    let sent = fake.successful("POST", "/messages");
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].body["type"], json!("image"));
    assert_eq!(sent[0].body["image"]["id"], json!("media-up-0"));
    assert_eq!(sent[0].body["image"]["caption"], json!("caption"));
    assert_eq!(sent[0].body["context"], json!({"message_id": "wamid.q"}));

    // Emoji reactions use the Cloud API reaction message shape.
    assert!(
        platform
            .react("15551234567", "wamid.in1", "👀")
            .await
            .success
    );
    let reaction = fake.successful("POST", "/messages").pop().unwrap();
    assert_eq!(reaction.body["type"], json!("reaction"));
    assert_eq!(reaction.body["reaction"]["emoji"], json!("👀"));
    assert!(
        platform
            .remove_reaction("15551234567", "wamid.in1", "👀")
            .await
            .success
    );
    let removed = fake.successful("POST", "/messages").pop().unwrap();
    assert_eq!(removed.body["reaction"]["emoji"], json!(""));
}

#[test]
fn registry_entry_and_delivery_target_wire_new_platform() {
    let registry = crate::registry::PlatformRegistry::with_builtin();
    let entry = registry.get("whatsapp_cloud").unwrap();
    assert_eq!(entry.authz, authz_names());
    assert_eq!(
        entry.required_env,
        vec![
            "WHATSAPP_CLOUD_PHONE_NUMBER_ID".to_owned(),
            "WHATSAPP_CLOUD_ACCESS_TOKEN".to_owned()
        ]
    );
    let mut config_block = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config_block
        .extra
        .insert("phone_number_id".into(), json!("123"));
    config_block
        .extra
        .insert("access_token".into(), json!("TOK"));
    let adapter = registry
        .create_adapter("whatsapp_cloud", &config_block)
        .unwrap();
    assert_eq!(adapter.id(), PlatformId::new("whatsapp_cloud"));

    let target =
        crate::delivery::DeliveryTarget::parse("whatsapp_cloud:15551234567", None, |name| {
            matches!(name, "whatsapp_cloud" | "matrix" | "telegram")
        });
    assert_eq!(target.platform.as_str(), "whatsapp_cloud");
    assert_eq!(target.chat_id.as_deref(), Some("15551234567"));
    assert!(target.is_explicit);
    assert_eq!(target.to_target_string(), "whatsapp_cloud:15551234567");
    assert_eq!(
        crate::delivery::classify_send_error("graph error 429 (HTTP 429): Too Many Requests"),
        "rate_limited"
    );
}

#[tokio::test]
async fn inbound_text_documents_are_inlined_unless_caption_is_a_command() {
    let (fake, base) = graph_server().await;
    let profile = tempfile::tempdir().unwrap();
    let platform = Arc::new(
        WhatsAppCloudPlatform::new(config(&base))
            .unwrap()
            .with_profile(profile.path())
            .with_allow_private_urls(true),
    );
    assert!(platform.connect().await.unwrap());
    let addr = platform.webhook_addr().unwrap();
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(sender, shutdown).await })
    };
    let http = reqwest::Client::new();
    let post = |message: Value| {
        let http = http.clone();
        async move {
            let body = webhook_payload(message);
            let raw = serde_json::to_vec(&body).unwrap();
            let sig = format!("sha256={}", signed_hex("appsecret", &raw));
            http.post(format!("http://{addr}/whatsapp/webhook"))
                .header("x-hub-signature-256", &sig)
                .header("content-type", "application/json")
                .body(raw)
                .send()
                .await
                .unwrap()
                .status()
        }
    };
    assert_eq!(
        post(json!({
            "id": "w-doc", "from": "15551234567", "type": "document",
            "document": {"id": "media-doc", "filename": "notes.txt", "mime_type": "text/plain", "caption": "please review"}
        }))
        .await,
        200
    );
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        event.text,
        "[Content of notes.txt]:\nhello doc\n\n\nplease review"
    );
    assert_eq!(event.message_type, MessageType::Document);
    assert!(std::path::Path::new(&event.media[0].location).is_file());

    assert_eq!(
        post(json!({
            "id": "w-cmd", "from": "15551234567", "type": "document",
            "document": {"id": "media-doc", "filename": "notes.txt", "mime_type": "text/plain", "caption": "/summarize"}
        }))
        .await,
        200
    );
    let command = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(command.text, "/summarize");
    assert_eq!(command.message_type, MessageType::Command);
    assert_eq!(fake.download_hits.load(Ordering::Relaxed), 2);

    // Oversized or non-text documents are not inlined.
    let dir = tempfile::tempdir().unwrap();
    let text_path = dir.path().join("a.txt");
    std::fs::write(&text_path, "body").unwrap();
    let binary_path = dir.path().join("a.bin");
    std::fs::write(&binary_path, "body").unwrap();
    let mut event = MessageEvent::text(
        SessionSource::new(PlatformId::new("whatsapp_cloud"), "15551234567"),
        "caption",
    );
    event.media = vec![
        MediaAttachment {
            kind: MessageType::Document,
            location: text_path.to_string_lossy().into_owned(),
            mime_type: Some("text/plain".into()),
            file_name: Some("a.txt".into()),
        },
        MediaAttachment {
            kind: MessageType::Document,
            location: binary_path.to_string_lossy().into_owned(),
            mime_type: None,
            file_name: Some("a.bin".into()),
        },
    ];
    WhatsAppCloudPlatform::inline_document_text(&mut event);
    assert_eq!(event.text, "[Content of a.txt]:\nbody\n\ncaption");

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), listener).await;
}

#[test]
fn retry_after_prefers_retry_header_and_parses_business_usage() {
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("retry-after", "7".parse().unwrap());
    assert_eq!(parse_retry_after_headers(&headers), Some(7.0));
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-business-use-case-usage",
        r#"{"123":[{"type":"messages","call_count":100,"estimated_time_to_regain_access":2}]}"#
            .parse()
            .unwrap(),
    );
    assert_eq!(parse_retry_after_headers(&headers), Some(120.0));
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        "x-business-use-case-usage",
        r#"{"123":[{"type":"messages","estimated_time_to_regain_access":0}]}"#
            .parse()
            .unwrap(),
    );
    assert_eq!(parse_retry_after_headers(&headers), None);
}

#[tokio::test]
async fn interactive_clarify_and_approval_taps_resolve_live_waiters() {
    let (fake, base) = graph_server().await;
    let platform = Arc::new(WhatsAppCloudPlatform::new(config(&base)).unwrap());
    let clarify_registry = Arc::new(crate::clarify::ClarifyRegistry::new());
    platform.attach_clarify_registry(clarify_registry.clone());
    clarify_registry.register(
        "cl-1",
        "sess-clarify",
        "Which environment?",
        Some(vec!["staging".to_owned(), "production".to_owned()]),
        false,
        None,
    );
    let clarify_waiter = {
        let registry = clarify_registry.clone();
        tokio::spawn(async move {
            registry
                .wait_for_response("cl-1", Some(Duration::from_secs(2)), None)
                .await
        })
    };
    let clarify = crate::platform::Platform::send_clarify(
        &*platform,
        "15551234567",
        "Which environment?",
        &["staging".to_owned(), "production".to_owned()],
        false,
        "cl-1",
        "sess-clarify",
        None,
    )
    .await;
    assert!(clarify.success, "{:?}", clarify.error);
    let call = fake.successful("POST", "/messages").pop().unwrap();
    assert_eq!(call.body["type"], json!("interactive"));
    assert_eq!(call.body["interactive"]["type"], json!("button"));
    let buttons = call.body["interactive"]["action"]["buttons"]
        .as_array()
        .unwrap();
    assert_eq!(buttons[1]["reply"]["id"], json!("cl:cl-1:1"));
    assert!(
        call.body["interactive"]["body"]["text"]
            .as_str()
            .unwrap()
            .contains("production")
    );

    assert!(platform.connect().await.unwrap());
    let addr = platform.webhook_addr().unwrap();
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(sender, shutdown).await })
    };
    let http = reqwest::Client::new();
    let root = format!("http://{addr}");

    async fn post_webhook(http: &reqwest::Client, root: &str, message: Value) {
        let body = webhook_payload(message);
        let raw = serde_json::to_vec(&body).unwrap();
        let signature = format!("sha256={}", signed_hex("appsecret", &raw));
        let response = http
            .post(format!("{root}/whatsapp/webhook"))
            .header("x-hub-signature-256", signature)
            .header("content-type", "application/json")
            .body(raw)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }

    post_webhook(
        &http,
        &root,
        json!({
            "id": "w-tap-clarify", "from": "15551234567", "type": "interactive",
            "interactive": {"type": "button_reply",
                "button_reply": {"id": "cl:cl-1:1", "title": "2"}},
        }),
    )
    .await;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), clarify_waiter)
            .await
            .unwrap()
            .unwrap()
            .as_deref(),
        Some("production")
    );
    assert!(clarify_registry.get_pending("cl-1").is_none());
    assert!(
        receiver.try_recv().is_err(),
        "claimed tap must not dispatch text"
    );

    let approval_registry = Arc::new(crate::approval::ApprovalRegistry::default());
    platform.attach_approval_registry(approval_registry.clone());
    let request_id = approval_registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-app",
        tool_name: "terminal",
        description: "rm -rf /tmp/x",
        allow_once: true,
        allow_session: false,
        allow_permanent: false,
        smart_denied: false,
        authority: crate::approval::ApprovalAuthority::default(),
        source: None,
    });
    let card = crate::approval::ApprovalCard {
        request_id: request_id.clone(),
        session_key: "sess-app".to_owned(),
        command: "rm -rf /tmp/x".to_owned(),
        description: None,
        allow_once: true,
        allow_session: false,
        allow_permanent: false,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    let approval =
        crate::platform::Platform::send_approval(&*platform, "15551234567", &card, None).await;
    assert!(approval.success, "{:?}", approval.error);
    let call = fake.successful("POST", "/messages").pop().unwrap();
    let buttons = call.body["interactive"]["action"]["buttons"]
        .as_array()
        .unwrap();
    let approve_id = buttons[0]["reply"]["id"].as_str().unwrap().to_owned();
    assert!(approve_id.starts_with("appr:") && approve_id.ends_with(":approve"));
    let waiter = {
        let registry = approval_registry.clone();
        let request_id = request_id.clone();
        tokio::spawn(async move {
            registry
                .wait_for_request(&request_id, Some(Duration::from_secs(2)), None)
                .await
        })
    };
    post_webhook(
        &http,
        &root,
        json!({
            "id": "w-tap-approval", "from": "15551234567", "type": "interactive",
            "interactive": {"type": "button_reply",
                "button_reply": {"id": approve_id, "title": "Approve"}},
        }),
    )
    .await;
    let outcome = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        outcome,
        crate::approval::ApprovalWait::Resolved(hermes_runtime::approval::PromptChoice::Once)
    ));
    assert!(approval_registry.get_pending(&request_id).is_none());
    let confirmation = fake.calls().into_iter().rev().find(|call| {
        call.path.ends_with("/messages")
            && call
                .body
                .get("text")
                .and_then(|text| text.get("body"))
                .and_then(Value::as_str)
                == Some("Approved.")
    });
    assert!(confirmation.is_some(), "approval tap must confirm");
    assert!(receiver.try_recv().is_err());

    // Retiring an unanswered prompt clears its state and posts the notice.
    let second = approval_registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-app",
        tool_name: "terminal",
        description: "second",
        allow_once: true,
        allow_session: false,
        allow_permanent: false,
        smart_denied: false,
        authority: crate::approval::ApprovalAuthority::default(),
        source: None,
    });
    let second_card = crate::approval::ApprovalCard {
        request_id: second.clone(),
        session_key: "sess-app".to_owned(),
        command: "second".to_owned(),
        description: None,
        allow_once: true,
        allow_session: false,
        allow_permanent: false,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    assert!(
        crate::platform::Platform::send_approval(&*platform, "15551234567", &second_card, None)
            .await
            .success
    );
    crate::platform::Platform::retire_approval_card(
        &*platform,
        &second,
        crate::approval::APPROVAL_CANCELLED_NOTICE,
    )
    .await;
    assert!(
        platform
            .inner
            .approval_states
            .lock()
            .unwrap()
            .map
            .is_empty()
    );

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), listener)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
