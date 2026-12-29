use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::*;

#[derive(Default)]
struct FakeBridge {
    calls: Mutex<Vec<(String, String, Value)>>,
    messages: Mutex<VecDeque<Value>>,
    proof_wrong: AtomicBool,
    next_id: AtomicU64,
}

async fn fake_handler(
    State(fake): State<Arc<FakeBridge>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_owned();
    let authorized = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some("Bearer tok");
    if method == Method::GET && path == "/auth-proof" {
        let challenge = headers
            .get("x-hermes-bridge-challenge")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let proof = if fake.proof_wrong.load(Ordering::SeqCst) {
            "wrong".to_owned()
        } else {
            bridge_auth_proof("tok", &challenge)
        };
        return axum::Json(json!({"authProof": proof})).into_response();
    }
    if !authorized {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    if method == Method::GET && path == "/health" {
        return axum::Json(json!({"status": "connected", "session": "/tmp/session"}))
            .into_response();
    }
    if method == Method::GET && path == "/messages" {
        let messages: Vec<Value> = fake.messages.lock().unwrap().drain(..).collect();
        return axum::Json(Value::Array(messages)).into_response();
    }
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    fake.calls
        .lock()
        .unwrap()
        .push((method.as_str().to_owned(), path.clone(), parsed.clone()));
    if method == Method::GET && path.starts_with("/chat/") {
        return axum::Json(json!({"name": "General", "isGroup": true, "participants": ["a"]}))
            .into_response();
    }
    if method == Method::POST && path == "/send" {
        let id = format!("wa-{}", fake.next_id.fetch_add(1, Ordering::Relaxed) + 1);
        return axum::Json(json!({"messageId": id})).into_response();
    }
    if method == Method::POST && path == "/send-media" {
        return axum::Json(json!({"messageId": "wa-media-1"})).into_response();
    }
    if method == Method::POST && path == "/send-poll" {
        return axum::Json(json!({"messageId": "wa-poll-1"})).into_response();
    }
    axum::Json(json!({})).into_response()
}

async fn fake_bridge() -> (Arc<FakeBridge>, String) {
    let fake = Arc::new(FakeBridge::default());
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

fn config(extra: Value) -> WhatsAppBridgeConfig {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.keep();
    let mut map = BTreeMap::from([
        ("profile_root".to_owned(), json!(profile)),
        ("bridge_token".to_owned(), json!("tok")),
        ("bridge_health_timeout_ms".to_owned(), json!(2000)),
    ]);
    if let Some(object) = extra.as_object() {
        for (key, value) in object {
            map.insert(key.clone(), value.clone());
        }
    }
    WhatsAppBridgeConfig::from_extra(&map, &|_| None)
}

fn config_at(profile: &Path, extra: Value) -> WhatsAppBridgeConfig {
    let mut map = BTreeMap::from([
        ("profile_root".to_owned(), json!(profile)),
        ("bridge_token".to_owned(), json!("tok")),
        ("bridge_health_timeout_ms".to_owned(), json!(2000)),
    ]);
    if let Some(object) = extra.as_object() {
        for (key, value) in object {
            map.insert(key.clone(), value.clone());
        }
    }
    WhatsAppBridgeConfig::from_extra(&map, &|_| None)
}

#[test]
fn jid_helpers_markdown_formatting_and_prefix_budget() {
    assert_eq!(
        to_whatsapp_jid("+50766715226"),
        "50766715226@s.whatsapp.net"
    );
    assert_eq!(
        to_whatsapp_jid("+1 (555) 123-4567"),
        "15551234567@s.whatsapp.net"
    );
    assert_eq!(
        to_whatsapp_jid("123456789-987654321@g.us"),
        "123456789-987654321@g.us"
    );
    assert_eq!(
        to_whatsapp_jid("130631430344750@lid"),
        "130631430344750@lid"
    );
    assert_eq!(to_whatsapp_jid("123@newsletter"), "123@newsletter");
    assert_eq!(
        normalize_whatsapp_mention_jid("15551234567@s.whatsapp.net"),
        "15551234567@s.whatsapp.net"
    );
    assert_eq!(normalize_whatsapp_mention_jid("123@g.us"), "");
    assert_eq!(
        normalize_whatsapp_identifier("6012:47@s.whatsapp.net"),
        "6012"
    );
    assert!(is_broadcast_chat("status@broadcast"));
    assert!(is_broadcast_chat("123@newsletter"));
    assert!(!is_broadcast_chat("123@g.us"));

    assert_eq!(format_message("~~deleted~~"), "~deleted~");
    assert_eq!(format_message("# Title"), "*Title*");
    assert_eq!(format_message("# **Title**"), "*Title*");
    assert_eq!(format_message("*italic*"), "_italic_");
    assert_eq!(format_message("_italic_"), "_italic_");
    assert_eq!(
        format_message("**bold** [docs](https://e.test) `code`"),
        "*bold* docs (https://e.test) `code`"
    );

    let platform = WhatsAppBridgePlatform::new(config(json!({}))).unwrap();
    let limit = platform.outgoing_chunk_limit();
    assert_eq!(
        limit,
        MAX_MESSAGE_LENGTH - DEFAULT_REPLY_PREFIX.chars().count()
    );
    let custom = WhatsAppBridgePlatform::new(config(json!({"reply_prefix": "Bot\\n"}))).unwrap();
    assert_eq!(custom.outgoing_chunk_limit(), MAX_MESSAGE_LENGTH - 4);
    let external = WhatsAppBridgePlatform::new(config(json!({"mode": "external"}))).unwrap();
    assert_eq!(external.outgoing_chunk_limit(), MAX_MESSAGE_LENGTH);
}

#[test]
fn dm_and_group_policies_allowlists_lid_aliases_and_mentions() {
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path();
    let make = |extra: Value| WhatsAppBridgePlatform::new(config_at(profile, extra)).unwrap();

    let disabled = make(json!({"dm_policy": "disabled", "group_policy": "open"}));
    assert!(!disabled.dm_intake_allowed("1555@s.whatsapp.net"));
    assert!(disabled.is_group_allowed("123@g.us"));
    assert!(!disabled.should_process_message(&json!({"isGroup": false, "chatId": "1555@s.whatsapp.net", "senderId": "1555@s.whatsapp.net", "body": "hi"})));
    assert!(disabled.should_process_message(&json!({"isGroup": true, "chatId": "123@g.us", "senderId": "1555@s.whatsapp.net", "body": "hi"})));

    // `open` requires the explicit allow-all opt-in.
    let open_closed = make(json!({"dm_policy": "open", "group_policy": "disabled"}));
    assert!(!open_closed.dm_intake_allowed("1555@s.whatsapp.net"));
    let open =
        make(json!({"dm_policy": "open", "allow_all_users": true, "group_policy": "pairing"}));
    assert!(open.dm_intake_allowed("1555@s.whatsapp.net"));
    assert!(!open.is_group_allowed("123@g.us"));

    let allow = make(json!({
        "dm_policy": "allowlist",
        "allow_from": ["1555@s.whatsapp.net"],
        "group_policy": "allowlist",
        "group_allow_from": ["120363001234567890@g.us"]
    }));
    assert!(allow.dm_intake_allowed("1555@s.whatsapp.net"));
    assert!(!allow.dm_intake_allowed("1666@s.whatsapp.net"));
    assert!(allow.is_group_allowed("120363001234567890@g.us"));
    assert!(!allow.is_group_allowed("999@g.us"));

    // LID aliases resolve through the bridge's session mapping files.
    let session = profile.join("platforms").join("whatsapp").join("session");
    std::fs::create_dir_all(&session).unwrap();
    std::fs::write(
        session.join("lid-mapping-1555.json"),
        json!("999000111").to_string(),
    )
    .unwrap();
    let alias = make(json!({
        "dm_policy": "allowlist",
        "allow_from": ["1555@s.whatsapp.net"]
    }));
    assert!(alias.dm_intake_allowed("999000111@lid"));

    // Group mention gate, reply-to-bot, commands, free response, patterns, broadcast.
    let gated = make(json!({
        "dm_policy": "open",
        "allow_all_users": true,
        "group_policy": "open",
        "require_mention": true,
        "free_response_chats": ["free@g.us"],
        "mention_patterns": ["^\\s*chompy\\b"]
    }));
    let group = |body: &str, extra: Value| {
        let mut value = json!({
            "isGroup": true,
            "chatId": "120363001234567890@g.us",
            "body": body,
            "botIds": ["15551230000:14@s.whatsapp.net", "15551230000:14@lid"],
            "mentionedIds": [],
            "quotedParticipant": ""
        });
        for (key, val) in extra.as_object().unwrap() {
            value[key] = val.clone();
        }
        value
    };
    assert!(!gated.should_process_message(&group("hello everyone", json!({}))));
    assert!(gated.should_process_message(&group(
        "hi",
        json!({"mentionedIds": ["15551230000@s.whatsapp.net"]})
    )));
    assert!(gated.should_process_message(&group(
        "replying",
        json!({"quotedParticipant": "15551230000@lid"})
    )));
    assert!(gated.should_process_message(&group("/status", json!({}))));
    assert!(gated.should_process_message(&group("chompy status", json!({}))));
    assert!(!gated.should_process_message(&group("hey chompy", json!({}))));
    assert!(gated.should_process_message(&group("hello", json!({"chatId": "free@g.us"}))));
    assert!(!gated.should_process_message(&group("hello", json!({"chatId": "other@g.us"}))));
    assert!(!gated.should_process_message(&json!({
        "isGroup": false, "chatId": "status@broadcast",
        "senderId": "1555@s.whatsapp.net", "body": "[video received]"
    })));
    assert_eq!(
        gated.clean_bot_mention_text("@15551230000 what is the weather?", &group("", json!({}))),
        "what is the weather?"
    );

    // Env-only group allowlist seeds, while an explicit config list wins over env.
    let env_cfg = WhatsAppBridgeConfig::from_extra(
        &BTreeMap::from([("group_policy".to_owned(), json!("allowlist"))]),
        &|name| match name {
            "WHATSAPP_GROUP_ALLOWED_USERS" => Some("120363001234567890@g.us".to_owned()),
            _ => None,
        },
    );
    let env_platform = WhatsAppBridgePlatform::new(env_cfg).unwrap();
    assert!(env_platform.is_group_allowed("120363001234567890@g.us"));
    let config_wins = WhatsAppBridgeConfig::from_extra(
        &BTreeMap::from([
            (
                "group_allow_from".to_owned(),
                json!(["120363001234567890@g.us"]),
            ),
            ("group_policy".to_owned(), json!("allowlist")),
        ]),
        &|name| (name == "WHATSAPP_GROUP_ALLOWED_USERS").then(|| "111@g.us".to_owned()),
    );
    let platform = WhatsAppBridgePlatform::new(config_wins).unwrap();
    assert!(platform.is_group_allowed("120363001234567890@g.us"));
    assert!(!platform.is_group_allowed("111@g.us"));
}

#[tokio::test]
async fn bridge_auth_proof_health_and_failure_modes() {
    let (fake, url) = fake_bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let platform = WhatsAppBridgePlatform::new(config_at(
        dir.path(),
        json!({"bridge_url": url, "dm_policy": "open", "allow_all_users": true}),
    ))
    .unwrap();
    assert!(platform.connect().await.unwrap());
    assert!(platform.is_connected());
    let result = platform.send("+15551234567", "hello", None, None).await;
    assert!(result.success);
    assert_eq!(result.message_id.as_deref(), Some("wa-1"));
    platform.disconnect().await.unwrap();

    // A listener that cannot prove the token is refused before the bearer is sent.
    fake.proof_wrong.store(true, Ordering::SeqCst);
    let rejected = WhatsAppBridgePlatform::new(config_at(
        dir.path(),
        json!({"bridge_url": url, "dm_policy": "open", "allow_all_users": true}),
    ))
    .unwrap();
    assert!(!rejected.connect().await.unwrap());
    assert_eq!(
        rejected.fatal_error().map(|(code, _, _)| code).as_deref(),
        Some("whatsapp_bridge_auth_failed")
    );

    // Persisted token is created atomically and readable.
    let session = dir.path().join("session");
    let token = load_or_create_bridge_token(&session, false).unwrap();
    assert!(token.len() >= 32);
    assert_eq!(read_bridge_token(&session), token);
    assert_eq!(load_or_create_bridge_token(&session, false).unwrap(), token);
    let rotated = load_or_create_bridge_token(&session, true).unwrap();
    assert_ne!(rotated, token);
    assert_eq!(read_bridge_token(&session), rotated);
    assert_ne!(bridge_auth_proof("tok", "a"), bridge_auth_proof("tok", "b"));
}

#[tokio::test]
async fn poll_once_normalizes_messages_media_owner_and_read_receipts() {
    let (fake, url) = fake_bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path();
    let cache_images = profile.join("cache").join("images");
    std::fs::create_dir_all(&cache_images).unwrap();
    let cached_image = cache_images.join("photo.jpg");
    std::fs::write(&cached_image, b"\xff\xd8\xffjpeg").unwrap();
    let media_path = cached_image.to_string_lossy().into_owned();
    let platform = WhatsAppBridgePlatform::new(config_at(
        profile,
        json!({
            "bridge_url": url,
            "dm_policy": "open",
            "allow_all_users": true,
            "group_policy": "open",
            "require_mention": true,
            "send_read_receipts": true
        }),
    ))
    .unwrap();
    assert!(platform.connect().await.unwrap());
    let (tx, mut rx) = mpsc::channel(16);
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let listen = WhatsAppBridgePlatform {
        inner: platform.inner.clone(),
    };
    let listener = tokio::spawn(async move { listen.listen(tx, stop).await });
    tokio::task::yield_now().await;

    let messages = vec![
        json!({
            "messageId": "m1", "chatId": "1555@s.whatsapp.net", "chatName": "Alice",
            "senderId": "1555@s.whatsapp.net", "senderName": "Alice", "isGroup": false,
            "body": "hello bridge", "hasMedia": false, "mediaType": "", "mediaUrls": [],
            "readReceiptKey": {"id": "m1"}
        }),
        json!({
            "messageId": "m2", "chatId": "120363001234567890@g.us", "isGroup": true,
            "senderId": "1555@s.whatsapp.net", "body": "@15551230000 what is the weather?",
            "botIds": ["15551230000:14@s.whatsapp.net"],
            "mentionedIds": ["15551230000@s.whatsapp.net"], "hasMedia": false,
            "mediaType": "", "mediaUrls": []
        }),
        json!({
            "messageId": "m-drop", "chatId": "120363001234567890@g.us", "isGroup": true,
            "senderId": "1555@s.whatsapp.net", "body": "unaddressed chatter",
            "botIds": ["15551230000@s.whatsapp.net"], "mentionedIds": [],
            "hasMedia": false, "mediaType": "", "mediaUrls": []
        }),
        json!({
            "messageId": "m-img", "chatId": "1555@s.whatsapp.net", "isGroup": false,
            "senderId": "1555@s.whatsapp.net", "body": "[image received]",
            "hasMedia": true, "mediaType": "image", "mediaUrls": [media_path],
            "mime": "image/jpeg", "fromOwner": true,
            "hasQuotedMessage": true, "quotedMessageId": "q1",
            "quotedParticipant": "15559999999@s.whatsapp.net",
            "quotedMediaType": "image", "quotedMediaUrls": [media_path]
        }),
        json!({
            "messageId": "m-badpath", "chatId": "1555@s.whatsapp.net", "isGroup": false,
            "senderId": "1555@s.whatsapp.net", "body": "[document received]",
            "hasMedia": true, "mediaType": "document",
            "mediaUrls": ["/etc/passwd"]
        }),
        json!({
            "messageId": "m-status", "chatId": "status@broadcast", "isGroup": false,
            "senderId": "1555@s.whatsapp.net", "body": "[video received]",
            "hasMedia": true, "mediaType": "video", "mediaUrls": []
        }),
        json!({"event": "delivery_status", "messageId": "out", "status": "read"}),
    ];
    fake.messages.lock().unwrap().extend(messages);
    assert_eq!(platform.poll_once().await, 4);

    let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.text, "hello bridge");
    assert_eq!(first.source.platform.as_str(), "whatsapp");
    assert_eq!(first.source.chat_id, "1555@s.whatsapp.net");
    assert_eq!(first.source.user_id.as_deref(), Some("1555@s.whatsapp.net"));
    assert_eq!(first.message_id.as_deref(), Some("m1"));

    let group = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(group.text, "what is the weather?");
    assert_eq!(group.source.chat_type, ChatType::Group);
    assert_eq!(group.source.chat_id, "120363001234567890@g.us");

    let image = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(image.source.chat_type, ChatType::Dm);
    assert_eq!(image.message_type, MessageType::Photo);
    assert!(image.text.starts_with("[owner reply] "));
    assert_eq!(image.media.len(), 2);
    assert_eq!(image.media[0].location, media_path);
    assert_eq!(image.media[0].kind, MessageType::Photo);
    assert_eq!(image.reply_to_message_id.as_deref(), Some("q1"));
    assert!(!image.reply_to_is_own_message);

    let bad_path = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(bad_path.message_id.as_deref(), Some("m-badpath"));
    assert!(bad_path.media.is_empty());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    let calls = fake.calls.lock().unwrap().clone();
    assert!(calls.iter().any(|(method, path, body)| method == "POST"
        && path == "/read"
        && body["key"]["id"] == json!("m1")));

    // chat_info queries the bridge.
    let info = platform.chat_info("120363001234567890@g.us").await;
    assert_eq!(info["name"], json!("General"));
    assert_eq!(info["type"], json!("group"));

    shutdown.cancel();
    let _ = listener.await;
    platform.disconnect().await.unwrap();
}

#[tokio::test]
async fn send_edit_media_poll_clarify_typing_and_reply_routing() {
    let (fake, url) = fake_bridge().await;
    let dir = tempfile::tempdir().unwrap();
    let profile = dir.path();
    let cache_images = profile.join("cache").join("images");
    std::fs::create_dir_all(&cache_images).unwrap();
    let image = cache_images.join("photo.png");
    std::fs::write(&image, b"\x89PNG\r\n\x1a\n").unwrap();
    let platform = WhatsAppBridgePlatform::new(config_at(
        profile,
        json!({"bridge_url": url, "dm_policy": "open", "allow_all_users": true}),
    ))
    .unwrap();
    assert!(platform.connect().await.unwrap());

    // Short send normalizes the JID and preserves replyTo on the first message only.
    let result = platform
        .send("+1 (555) 123-4567", "**hello**", Some("q1"), None)
        .await;
    assert!(result.success);
    let calls = fake.calls.lock().unwrap().clone();
    let first_send = calls.iter().find(|(_, path, _)| path == "/send").unwrap();
    assert_eq!(first_send.2["chatId"], json!("15551234567@s.whatsapp.net"));
    assert_eq!(first_send.2["message"], json!("*hello*"));
    assert_eq!(first_send.2["replyTo"], json!("q1"));

    // Long message is split to the prefix-aware budget with continuation ids.
    let long = "word ".repeat(1200);
    let result = platform
        .send("15551234567@s.whatsapp.net", &long, Some("q2"), None)
        .await;
    assert!(result.success);
    assert!(!result.continuation_message_ids.is_empty());
    assert_eq!(result.message_id.as_deref(), Some("wa-3"));
    let sends: Vec<_> = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(_, path, _)| path == "/send")
        .cloned()
        .collect();
    assert_eq!(sends.len(), 3);
    assert!(sends[1].2.get("replyTo").is_some());
    assert!(sends[2].2.get("replyTo").is_none());
    for (_, _, body) in &sends {
        assert!(
            body["message"].as_str().unwrap().chars().count() <= platform.outgoing_chunk_limit()
        );
    }

    let edited = platform
        .edit_message("15551234567@s.whatsapp.net", "wa-1", "edited text")
        .await;
    assert!(edited.success);
    assert_eq!(edited.message_id.as_deref(), Some("wa-1"));

    let result = platform
        .send_media(
            "15551234567@s.whatsapp.net",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: image.to_string_lossy().into_owned(),
                mime_type: Some("image/png".into()),
                file_name: Some("photo.png".into()),
            },
            Some("caption"),
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let calls = fake.calls.lock().unwrap().clone();
    let media_call = calls
        .iter()
        .find(|(_, path, _)| path == "/send-media")
        .unwrap();
    assert_eq!(media_call.2["mediaType"], json!("image"));
    assert_eq!(media_call.2["caption"], json!("caption"));
    assert_eq!(media_call.2["fileName"], json!("photo.png"));

    let result = platform
        .send_clarify(
            "15551234567@s.whatsapp.net",
            "Choose",
            &["A".into(), "B".into()],
            false,
            "cid",
            "sk",
            None,
        )
        .await;
    assert!(result.success);
    let calls = fake.calls.lock().unwrap().clone();
    assert!(
        calls
            .iter()
            .any(|(_, path, body)| path == "/send-poll" && body["options"] == json!(["A", "B"]))
    );
    let result = platform
        .send_clarify(
            "15551234567@s.whatsapp.net",
            "Only one",
            &["A".into()],
            false,
            "cid",
            "sk",
            None,
        )
        .await;
    assert!(result.success);
    platform
        .send_typing("15551234567@s.whatsapp.net")
        .await
        .unwrap();
    let calls = fake.calls.lock().unwrap().clone();
    assert!(calls.iter().any(|(_, path, _)| path == "/typing"));
    assert!(calls.iter().any(|(_, path, _)| path == "/edit"));

    // Missing media file is rejected before contacting the bridge.
    let before = fake.calls.lock().unwrap().len();
    let missing = platform
        .send_media(
            "15551234567@s.whatsapp.net",
            &MediaAttachment {
                kind: MessageType::Document,
                location: "/missing/doc.pdf".into(),
                mime_type: None,
                file_name: None,
            },
            None,
        )
        .await;
    assert!(!missing.success);
    assert_eq!(fake.calls.lock().unwrap().len(), before);

    platform.disconnect().await.unwrap();
}
