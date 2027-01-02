use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use tokio::sync::mpsc;

use super::*;

struct Fake {
    calls: Mutex<Vec<(String, Value)>>,
    raw: Mutex<Vec<(String, Vec<u8>)>>,
    updates: Mutex<Vec<Value>>,
    /// Canned failures for the next calls of a method.
    failures: Mutex<Vec<(String, Value)>>,
    /// `getWebhookInfo.pending_update_count` returned by the fake API.
    pending_updates: Mutex<u64>,
    /// Incrementing message id handed to sent messages (starting at 900).
    next_message_id: Mutex<i64>,
    /// `message_thread_id` returned by `createForumTopic`.
    next_topic_id: Mutex<i64>,
}

impl Default for Fake {
    fn default() -> Self {
        Self {
            calls: Mutex::default(),
            raw: Mutex::default(),
            updates: Mutex::default(),
            failures: Mutex::default(),
            pending_updates: Mutex::default(),
            next_message_id: Mutex::new(900),
            next_topic_id: Mutex::new(777),
        }
    }
}

impl Fake {
    fn take_message_id(&self) -> i64 {
        let mut id = self.next_message_id.lock().unwrap();
        let value = *id;
        *id += 1;
        value
    }

    fn calls(&self, method: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, body)| body.clone())
            .collect()
    }

    fn raw_calls(&self, method: &str) -> Vec<Vec<u8>> {
        self.raw
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, body)| body.clone())
            .collect()
    }
}

async fn api(
    State(fake): State<Arc<Fake>>,
    Path((bot, method)): Path<(String, String)>,
    _headers: HeaderMap,
    body: Bytes,
) -> Json<Value> {
    assert_eq!(bot, "botTEST:TOKEN");
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    fake.calls
        .lock()
        .unwrap()
        .push((method.clone(), parsed.clone()));
    fake.raw
        .lock()
        .unwrap()
        .push((method.clone(), body.to_vec()));
    let body = parsed;
    {
        let mut failures = fake.failures.lock().unwrap();
        if let Some(index) = failures.iter().position(|(name, _)| *name == method) {
            return Json(failures.remove(index).1);
        }
    }
    let result = match method.as_str() {
        "getMe" => json!({"id": 777, "is_bot": true, "username": "hermes_bot"}),
        "getUpdates" => {
            let offset = body.get("offset").and_then(Value::as_i64).unwrap_or(0);
            let ready: Vec<Value> = fake
                .updates
                .lock()
                .unwrap()
                .iter()
                .filter(|update| update["update_id"].as_i64().unwrap() >= offset)
                .cloned()
                .collect();
            if ready.is_empty() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Value::Array(ready)
        }
        "getWebhookInfo" => json!({
            "url": "",
            "pending_update_count": *fake.pending_updates.lock().unwrap(),
        }),
        "getFile" => {
            let file_id = body.get("file_id").and_then(Value::as_str).unwrap_or("");
            if file_id == "doc-txt" {
                json!({
                    "file_id": "doc-txt",
                    "file_path": "documents/note.txt",
                    "file_size": 10
                })
            } else {
                json!({
                    "file_id": "file-1",
                    "file_path": "photos/file_1.jpg",
                    "file_size": 12
                })
            }
        }
        "sendMediaGroup" => json!([{"message_id": 901}, {"message_id": 902}]),
        "sendMessage" => {
            let id = fake.take_message_id();
            json!({"message_id": id})
        }
        "sendPhoto" | "sendDocument" | "sendAudio" | "sendVoice" | "sendVideo" | "sendSticker" => {
            let id = fake.take_message_id();
            json!({"message_id": id})
        }
        "editMessageText" => json!({"message_id": 900}),
        "createForumTopic" => {
            json!({"message_thread_id": *fake.next_topic_id.lock().unwrap()})
        }
        "editForumTopic" => json!(true),
        _ => json!(true),
    };
    Json(json!({"ok": true, "result": result}))
}

async fn file(
    State(fake): State<Arc<Fake>>,
    Path((bot, path)): Path<(String, String)>,
) -> impl axum::response::IntoResponse {
    assert_eq!(bot, "botTEST:TOKEN");
    fake.calls
        .lock()
        .unwrap()
        .push((format!("GET {path}"), Value::Null));
    if path.ends_with(".txt") {
        ([("content-type", "text/plain")], b"hello doc\n".to_vec())
    } else {
        (
            [("content-type", "image/jpeg")],
            b"\x89PNG\r\n\x1a\nimg".to_vec(),
        )
    }
}

async fn server() -> (Arc<Fake>, String) {
    let fake = Arc::new(Fake::default());
    let app = axum::Router::new()
        .route("/{bot}/{method}", post(api))
        .route("/file/{bot}/{*path}", get(file))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("http://{address}/bot"))
}

fn platform(base: &str) -> TelegramPlatform {
    TelegramPlatform::new("TEST:TOKEN", Some(base))
        .unwrap()
        .with_poll_timeout(0)
}

#[test]
fn chat_types_map_like_upstream() {
    assert_eq!(chat_type("private", false), ChatType::Dm);
    assert_eq!(chat_type("group", false), ChatType::Group);
    assert_eq!(chat_type("supergroup", false), ChatType::Group);
    assert_eq!(chat_type("supergroup", true), ChatType::Forum);
    assert_eq!(chat_type("channel", false), ChatType::Channel);
    assert_eq!(chat_type("weird", false), ChatType::Dm);
}

#[test]
fn messages_become_gateway_events() {
    let dm = message_event(&json!({
        "message_id": 5, "date": 1_700_000_000, "text": "hi",
        "chat": {"id": 42, "type": "private"},
        "from": {"id": 42, "is_bot": false, "first_name": "Ann", "last_name": "Lee"},
    }))
    .unwrap();
    assert_eq!(dm.text, "hi");
    assert_eq!(dm.message_id.as_deref(), Some("5"));
    assert_eq!(dm.source.chat_id, "42");
    assert_eq!(dm.source.chat_type, ChatType::Dm);
    assert_eq!(dm.source.user_id.as_deref(), Some("42"));
    assert_eq!(dm.source.user_name.as_deref(), Some("Ann Lee"));
    assert!(dm.source.thread_id.is_none());

    let topic = message_event(&json!({
        "message_id": 6, "caption": "look", "message_thread_id": 9, "is_topic_message": true,
        "chat": {"id": -100, "type": "supergroup", "is_forum": true, "title": "Team"},
        "from": {"id": 7, "is_bot": false, "username": "bo"},
        "reply_to_message": {"message_id": 3, "text": "earlier"},
    }))
    .unwrap();
    assert_eq!(topic.text, "look");
    assert_eq!(topic.source.chat_type, ChatType::Forum);
    assert_eq!(topic.source.thread_id.as_deref(), Some("9"));
    assert_eq!(topic.source.user_name.as_deref(), Some("bo"));
    assert_eq!(topic.reply_to_text.as_deref(), Some("earlier"));

    // A plain group reply thread is not a topic.
    let group = message_event(&json!({
        "message_id": 7, "text": "x", "message_thread_id": 4,
        "chat": {"id": -5, "type": "group"}, "from": {"id": 8, "is_bot": true},
    }))
    .unwrap();
    assert_eq!(group.source.chat_type, ChatType::Group);
    assert!(group.source.thread_id.is_none());
    assert!(group.source.is_bot);

    let channel = message_event(&json!({
        "message_id": 8, "text": "post",
        "chat": {"id": -9, "type": "channel"}, "sender_chat": {"id": -9, "title": "News"},
    }))
    .unwrap();
    assert_eq!(channel.source.user_id.as_deref(), Some("-9"));
    assert_eq!(channel.source.user_name.as_deref(), Some("News"));

    assert!(
        message_event(&json!({"message_id": 1, "chat": {"id": 1, "type": "private"}})).is_none()
    );
}

#[tokio::test]
async fn connect_polls_updates_in_order_and_stops_on_shutdown() {
    let (fake, base) = server().await;
    fake.updates.lock().unwrap().extend([
        json!({"update_id": 10, "message": {"message_id": 1, "text": "one",
            "chat": {"id": 1, "type": "private"}, "from": {"id": 1}}}),
        json!({"update_id": 11, "edited_message": {"message_id": 1, "text": "edit",
            "chat": {"id": 1, "type": "private"}, "from": {"id": 1}}}),
        json!({"update_id": 12, "message": {"message_id": 2, "text": "two",
            "chat": {"id": 1, "type": "private"}, "from": {"id": 1}}}),
    ]);
    let telegram = Arc::new(platform(&base));
    assert!(telegram.connect().await.unwrap());
    assert_eq!(
        telegram.bot(),
        Some(BotInfo {
            id: "777".into(),
            username: Some("hermes_bot".into())
        })
    );
    assert_eq!(
        fake.calls("deleteWebhook"),
        vec![json!({"drop_pending_updates": false})]
    );
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let telegram = telegram.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { telegram.listen(sender, shutdown).await })
    };
    assert_eq!(receiver.recv().await.unwrap().text, "one");
    assert_eq!(receiver.recv().await.unwrap().text, "two");
    // The next poll acknowledges everything delivered so far.
    loop {
        let polls = fake.calls("getUpdates");
        if polls
            .iter()
            .any(|poll| poll.get("offset") == Some(&json!(13)))
        {
            assert!(polls[0].get("offset").is_none());
            assert_eq!(polls[0]["allowed_updates"], json!(["message"]));
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    shutdown.cancel();
    listener.await.unwrap().unwrap();
}

#[tokio::test]
async fn poll_errors_back_off_and_a_bad_token_stops_listening() {
    let (fake, base) = server().await;
    fake.failures.lock().unwrap().extend([
        (
            "getUpdates".to_owned(),
            json!({"ok": false, "error_code": 409, "description": "Conflict: terminated by other getUpdates request"}),
        ),
        (
            "getUpdates".to_owned(),
            json!({"ok": false, "error_code": 401, "description": "Unauthorized"}),
        ),
    ]);
    let telegram = platform(&base);
    let (sender, _receiver) = mpsc::channel(8);
    let started = std::time::Instant::now();
    let error = telegram
        .listen(sender, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("rejected the bot token"),
        "{error:#}"
    );
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(!format!("{error:#}").contains("TEST:TOKEN"));
}

#[tokio::test]
async fn send_replies_into_the_topic_and_maps_errors() {
    let (fake, base) = server().await;
    let telegram = platform(&base);
    let sent = telegram
        .send("-100", "hello", Some("5"), Some(&json!({"thread_id": "9"})))
        .await;
    assert!(sent.success);
    assert_eq!(sent.message_id.as_deref(), Some("900"));
    assert_eq!(
        fake.calls("sendMessage")[0],
        json!({
            "chat_id": "-100", "text": "hello", "message_thread_id": 9,
            "reply_parameters": {"message_id": 5, "allow_sending_without_reply": true},
        })
    );

    fake.failures.lock().unwrap().push((
        "sendMessage".to_owned(),
        json!({"ok": false, "error_code": 429, "description": "Too Many Requests", "parameters": {"retry_after": 0}}),
    ));
    assert!(telegram.send("1", "retry", None, None).await.success);
    assert_eq!(fake.calls("sendMessage").len(), 3);

    fake.failures.lock().unwrap().push((
        "sendMessage".to_owned(),
        json!({"ok": false, "error_code": 403, "description": "Forbidden: bot was blocked by the user"}),
    ));
    let blocked = telegram.send("1", "x", None, None).await;
    assert!(!blocked.success);
    assert_eq!(blocked.error_kind, Some(SendErrorKind::Forbidden));
    assert!(!blocked.retryable);

    telegram.send_typing("1").await.unwrap();
    assert_eq!(
        fake.calls("sendChatAction"),
        vec![json!({"chat_id": "1", "action": "typing"})]
    );
}

#[test]
fn capabilities_measure_utf16_and_the_registry_builds_from_config() {
    let telegram = TelegramPlatform::new("T", None).unwrap();
    let capabilities = telegram.capabilities();
    assert_eq!(capabilities.max_message_length, Some(4096));
    assert_eq!(capabilities.length_unit.measure("😀"), 2);
    assert!(TelegramPlatform::new("  ", None).is_err());

    let registry = crate::registry::PlatformRegistry::with_builtin();
    let entry = registry.get("telegram").unwrap();
    assert_eq!(entry.authz, authz_names());
    let mut config = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config.extra.insert("token".into(), json!("T"));
    assert!(registry.create_adapter("telegram", &config).is_some());
}

// ----- Extended feature coverage: media, edits/streaming, reactions, interactions, mention gating -----

#[test]
fn media_messages_normalize_attachments_and_forum_general_topic() {
    let photo = message_event(&json!({
        "message_id": 10, "caption": "look",
        "chat": {"id": 1, "type": "private"},
        "from": {"id": 1},
        "photo": [
            {"file_id": "small", "file_size": 10, "mime_type": "image/jpeg"},
            {"file_id": "large", "file_size": 99, "mime_type": "image/jpeg"},
        ],
    }))
    .unwrap();
    assert_eq!(photo.message_type, MessageType::Photo);
    assert_eq!(photo.media.len(), 1);
    assert_eq!(photo.media[0].location, "telegram-file:large");
    assert_eq!(photo.media[0].file_name.as_deref(), Some("photo.jpg"));

    let voice = message_event(&json!({
        "message_id": 11,
        "chat": {"id": 1, "type": "private"},
        "from": {"id": 1},
        "voice": {"file_id": "v1", "duration": 3, "mime_type": "audio/ogg"},
    }))
    .unwrap();
    assert_eq!(voice.message_type, MessageType::Voice);
    assert_eq!(voice.text, "");
    assert_eq!(voice.media[0].location, "telegram-file:v1");

    let document = message_event(&json!({
        "message_id": 12, "caption": "report",
        "chat": {"id": 1, "type": "private"},
        "from": {"id": 1},
        "document": {"file_id": "d1", "file_name": "report.pdf", "mime_type": "application/pdf"},
    }))
    .unwrap();
    assert_eq!(document.message_type, MessageType::Document);
    assert_eq!(document.media[0].file_name.as_deref(), Some("report.pdf"));

    let audio = message_event(&json!({
        "message_id": 13,
        "chat": {"id": 1, "type": "private"},
        "from": {"id": 1},
        "audio": {"file_id": "a1", "mime_type": "audio/mpeg"},
    }))
    .unwrap();
    assert_eq!(audio.message_type, MessageType::Audio);

    let video = message_event(&json!({
        "message_id": 14,
        "chat": {"id": 1, "type": "private"},
        "from": {"id": 1},
        "video": {"file_id": "vid1", "mime_type": "video/mp4", "file_name": "clip.mp4"},
    }))
    .unwrap();
    assert_eq!(video.message_type, MessageType::Video);
    assert_eq!(video.media[0].file_name.as_deref(), Some("clip.mp4"));

    let general = message_event(&json!({
        "message_id": 15, "text": "hello",
        "chat": {"id": -100, "type": "supergroup", "is_forum": true, "title": "Forum"},
        "from": {"id": 1},
    }))
    .unwrap();
    assert_eq!(general.source.chat_type, ChatType::Forum);
    assert_eq!(general.source.thread_id.as_deref(), Some("1"));
    assert_eq!(general.source.parent_chat_id.as_deref(), Some("-100"));
}

#[test]
fn mention_detection_uses_entities_and_cleans_trigger_text() {
    let entity_message = json!({
        "text": "hey @hermes_bot and @otherbot in https://x.test/@hermes_bot",
        "entities": [
            {"type": "mention", "offset": 4, "length": 11},
            {"type": "mention", "offset": 20, "length": 9},
        ],
    });
    assert!(message_mentions_bot(
        &entity_message,
        Some("hermes_bot"),
        Some("777")
    ));

    let url_only = json!({"text": "https://x.test/@hermes_bot"});
    assert!(!message_mentions_bot(
        &url_only,
        Some("hermes_bot"),
        Some("777")
    ));

    let command = json!({
        "text": "/new@hermes_bot",
        "entities": [{"type": "bot_command", "offset": 0, "length": 15}],
    });
    assert!(message_mentions_bot(
        &command,
        Some("hermes_bot"),
        Some("777")
    ));
    assert_eq!(
        clean_trigger_text("/new@hermes_bot", Some("hermes_bot")),
        "/new"
    );
    assert_eq!(
        clean_trigger_text("  @hermes_bot   hello  ", Some("hermes_bot")),
        "hello"
    );

    let text_mention = json!({
        "text": "hi there",
        "entities": [{"type": "text_mention", "offset": 0, "length": 2, "user": {"id": 777}}],
    });
    assert!(message_mentions_bot(
        &text_mention,
        Some("hermes_bot"),
        Some("777")
    ));
}

#[tokio::test]
async fn inbound_media_downloads_and_caches_into_profile() {
    let (fake, base) = server().await;
    let profile = tempfile::tempdir().unwrap();
    let telegram = platform(&base)
        .with_profile(profile.path())
        .with_allow_private_urls(true);
    let mut event = message_event(&json!({
        "message_id": 20, "caption": "see",
        "chat": {"id": 1, "type": "private"},
        "from": {"id": 1},
        "photo": [{"file_id": "file-1", "file_size": 12, "mime_type": "image/jpeg"}],
    }))
    .unwrap();
    telegram.cache_event_media(&mut event).await;
    assert_eq!(fake.calls("getFile")[0]["file_id"], json!("file-1"));
    let cached = std::path::PathBuf::from(&event.media[0].location);
    assert!(cached.is_file(), "{}", cached.display());
    assert!(cached.starts_with(profile.path().join("cache/images")));
    assert_eq!(std::fs::read(&cached).unwrap(), b"\x89PNG\r\n\x1a\nimg");
    assert!(event.text.starts_with("see"));

    // Strict default blocks loopback URLs and leaves a user-visible notice.
    let strict = platform(&base).with_profile(profile.path());
    let mut blocked = message_event(&json!({
        "message_id": 21,
        "chat": {"id": 1, "type": "private"},
        "from": {"id": 1},
        "document": {"file_id": "file-1", "file_name": "secret.pdf"},
    }))
    .unwrap();
    strict.cache_event_media(&mut blocked).await;
    assert!(blocked.text.contains("[Telegram attachment notice]"));
    assert_eq!(blocked.media[0].location, "telegram-file:file-1");
}

#[tokio::test]
async fn outbound_media_uploads_multipart_and_enforces_policy() {
    let (fake, base) = server().await;
    let profile = tempfile::tempdir().unwrap();
    let secret = profile.path().join(".env");
    std::fs::write(&secret, b"API_KEY=secret").unwrap();
    let telegram = platform(&base)
        .with_profile(profile.path())
        .with_media_policy(MediaPolicy::from_profile(profile.path()));

    let blocked = telegram
        .send_media(
            "1",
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
    assert!(fake.calls("sendDocument").is_empty());

    let cache = profile.path().join("cache/images");
    std::fs::create_dir_all(&cache).unwrap();
    let image = cache.join("ok.png");
    std::fs::write(&image, b"png-upload-bytes").unwrap();
    let uploaded = telegram
        .send_media_with(
            "1",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: image.to_string_lossy().into_owned(),
                mime_type: Some("image/png".into()),
                file_name: Some("ok.png".into()),
            },
            Some("caption"),
            Some("5"),
            Some(&json!({"thread_id": "9"})),
        )
        .await;
    assert!(uploaded.success, "{:?}", uploaded.error);
    assert_eq!(uploaded.message_id.as_deref(), Some("900"));
    let raw = fake.raw_calls("sendPhoto");
    assert_eq!(raw.len(), 1);
    let body = String::from_utf8_lossy(&raw[0]);
    assert!(body.contains("png-upload-bytes"));
    assert!(body.contains("caption"));
    assert!(body.contains("message_thread_id"));
    assert!(body.contains("reply_to_message_id"));
}

#[tokio::test]
async fn edits_split_overflow_drafts_stream_and_reactions_work() {
    let (fake, base) = server().await;
    let telegram = platform(&base);

    let edited = telegram.edit_message("1", "42", "updated").await;
    assert!(edited.success);
    assert_eq!(
        fake.calls("editMessageText")[0],
        json!({"chat_id": "1", "message_id": 42, "text": "updated"})
    );

    let long = "a".repeat(MAX_MESSAGE_LENGTH + 10);
    let split = telegram.edit_message("1", "42", &long).await;
    assert!(split.success);
    assert_eq!(fake.calls("editMessageText").len(), 2);
    assert_eq!(fake.calls("sendMessage").len(), 1);

    let draft = telegram.send_draft("1", 7, "partial", None).await;
    assert!(draft.success);
    assert_eq!(
        fake.calls("sendMessageDraft")[0],
        json!({"chat_id": "1", "draft_id": 7, "text": "partial"})
    );

    assert!(telegram.react("1", "42", "👀").await.success);
    let reaction = fake.calls("setMessageReaction").pop().unwrap();
    assert_eq!(
        reaction["reaction"],
        json!([{"type": "emoji", "emoji": "👀"}])
    );
    assert!(telegram.remove_reaction("1", "42", "👀").await.success);
    let removed = fake.calls("setMessageReaction").pop().unwrap();
    assert_eq!(removed["reaction"], json!([]));
    assert!(telegram.delete_message("1", "42").await);

    let mut event = message_event(&json!({
        "message_id": 42, "text": "hi",
        "chat": {"id": 1, "type": "private"},
        "from": {"id": 1},
    }))
    .unwrap();
    telegram.on_processing_start(&event).await;
    assert_eq!(
        fake.calls("setMessageReaction").pop().unwrap()["reaction"],
        json!([{"type": "emoji", "emoji": "👀"}])
    );
    event.message_id = Some("42".into());
    telegram.on_processing_complete(&event, true).await;
    assert_eq!(
        fake.calls("setMessageReaction").pop().unwrap()["reaction"],
        json!([{"type": "emoji", "emoji": "👍"}])
    );
    telegram.on_processing_complete(&event, false).await;
    assert_eq!(
        fake.calls("setMessageReaction").pop().unwrap()["reaction"],
        json!([{"type": "emoji", "emoji": "👎"}])
    );
    assert!(telegram.capabilities().supports_draft_streaming);
}

#[tokio::test]
async fn inline_prompts_authorize_callbacks_and_record_decisions() {
    let (fake, base) = server().await;
    let telegram = Arc::new(platform(&base).with_allowed_users(["42".to_owned()]));
    assert!(telegram.connect().await.unwrap());

    let approval = telegram
        .send_exec_approval("42", "rm -rf /tmp/x", "sess-1", Some("dangerous"))
        .await;
    assert!(approval.success);
    let posted = fake.calls("sendMessage").pop().unwrap();
    let keyboard = posted["reply_markup"]["inline_keyboard"].clone();
    let buttons = keyboard.as_array().unwrap();
    assert_eq!(buttons.len(), 2);
    let data = buttons[0][0]["callback_data"].as_str().unwrap().to_owned();
    assert!(data.starts_with("ea:once:"));
    assert!(posted["text"].as_str().unwrap().contains("rm -rf /tmp/x"));

    let click = |id: &str, user: &str, data: &str| {
        json!({
            "update_id": 1,
            "callback_query": {
                "id": id,
                "from": {"id": user.parse::<i64>().unwrap(), "is_bot": false, "username": "owner"},
                "data": data,
                "message": {
                    "message_id": 900,
                    "text": "Approval required",
                    "chat": {"id": 42, "type": "private"},
                },
            }
        })
    };

    assert!(
        telegram
            .handle_callback_query(&click("q1", "42", &data))
            .await
    );
    let answer = fake.calls("answerCallbackQuery").pop().unwrap();
    assert_eq!(answer["callback_query_id"], json!("q1"));
    assert!(answer["text"].as_str().unwrap().contains("Approved once"));
    let edit = fake.calls("editMessageText").pop().unwrap();
    assert_eq!(edit["reply_markup"], json!({"inline_keyboard": []}));
    let decisions = telegram.interaction_decisions();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["choice"], json!("once"));
    assert_eq!(decisions[0]["session_key"], json!("sess-1"));

    // Double click refused.
    assert!(
        telegram
            .handle_callback_query(&click("q2", "42", &data))
            .await
    );
    let answer = fake.calls("answerCallbackQuery").pop().unwrap();
    assert!(
        answer["text"]
            .as_str()
            .unwrap()
            .contains("already been resolved")
    );
    assert_eq!(telegram.interaction_decisions().len(), 1);

    // Stranger refused before state mutation.
    let stranger = telegram
        .send_slash_confirm("42", "Confirm", "Run /reset?", "sess-2", "c1", None)
        .await;
    assert!(stranger.success);
    let posted = fake.calls("sendMessage").pop().unwrap();
    let data = posted["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(data, "sc:once:c1");
    assert!(
        telegram
            .handle_callback_query(&click("q3", "99", &data))
            .await
    );
    let answer = fake.calls("answerCallbackQuery").pop().unwrap();
    assert!(answer["text"].as_str().unwrap().contains("not authorized"));
    assert_eq!(telegram.interaction_decisions().len(), 1);
    assert!(
        telegram
            .handle_callback_query(&click("q4", "42", &data))
            .await
    );
    assert_eq!(telegram.interaction_decisions().len(), 2);
    assert_eq!(
        telegram.interaction_decisions()[1]["kind"],
        json!("slash_confirm")
    );

    // Clarify choice tap resolves a live gateway clarify entry as well as the local decision.
    let clarify_registry = Arc::new(crate::clarify::ClarifyRegistry::new());
    clarify_registry.register(
        "cl1",
        "sess-3",
        "Which environment?",
        Some(vec!["staging".to_owned(), "production".to_owned()]),
        false,
        None,
    );
    telegram.attach_clarify_registry(clarify_registry.clone());
    let clarify_waiter = {
        let registry = clarify_registry.clone();
        tokio::spawn(async move {
            registry
                .wait_for_response("cl1", Some(Duration::from_secs(2)), None)
                .await
        })
    };
    let clarify = telegram
        .send_clarify(
            "42",
            "Which environment?",
            &["staging".to_owned(), "production".to_owned()],
            "cl1",
            "sess-3",
            None,
        )
        .await;
    assert!(clarify.success);
    let posted = fake.calls("sendMessage").pop().unwrap();
    let data = posted["reply_markup"]["inline_keyboard"][1][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(data, "cl:cl1:1");
    assert!(
        telegram
            .handle_callback_query(&click("q5", "42", &data))
            .await
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), clarify_waiter)
            .await
            .unwrap()
            .unwrap()
            .as_deref(),
        Some("production")
    );
    assert!(clarify_registry.get_pending("cl1").is_none());
    let decisions = telegram.interaction_decisions();
    assert_eq!(decisions.len(), 3);
    assert_eq!(decisions[2]["kind"], json!("clarify"));
    assert_eq!(decisions[2]["choice"], json!("production"));
    assert_eq!(decisions[2]["index"], json!(1));

    // Stale callback answer reports false instead of panicking.
    fake.failures.lock().unwrap().push((
        "answerCallbackQuery".to_owned(),
        json!({"ok": false, "error_code": 400, "description": "Bad Request: query is too old and response timeout expired or query id is invalid"}),
    ));
    assert!(
        !telegram
            .answer_callback_query("old", Some("late"), false)
            .await
    );
}

#[tokio::test]
async fn group_mention_gating_filters_and_cleans_triggers() {
    let (fake, base) = server().await;
    let mut config = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config.extra.insert("require_mention".into(), json!(true));
    let telegram = Arc::new(platform(&base).with_config(config));
    assert!(telegram.connect().await.unwrap());
    fake.updates.lock().unwrap().extend([
        json!({"update_id": 1, "message": {
            "message_id": 1, "text": "chatter without mention",
            "chat": {"id": -100, "type": "supergroup", "title": "Team"},
            "from": {"id": 1, "is_bot": false, "username": "ann"},
        }}),
        json!({"update_id": 2, "message": {
            "message_id": 2, "text": "@hermes_bot hello group",
            "entities": [{"type": "mention", "offset": 0, "length": 11}],
            "chat": {"id": -100, "type": "supergroup", "title": "Team"},
            "from": {"id": 1, "is_bot": false, "username": "ann"},
        }}),
        json!({"update_id": 3, "message": {
            "message_id": 3, "text": "reply follow-up",
            "chat": {"id": -100, "type": "supergroup", "title": "Team"},
            "from": {"id": 1, "is_bot": false, "username": "ann"},
            "reply_to_message": {"message_id": 99, "from": {"id": 777, "is_bot": true, "username": "hermes_bot"}},
        }}),
    ]);
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let telegram = telegram.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { telegram.listen(sender, shutdown).await })
    };
    let first = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.text, "hello group");
    assert_eq!(first.source.chat_id, "-100");
    let second = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.text, "reply follow-up");
    assert!(receiver.try_recv().is_err());
    shutdown.cancel();
    listener.await.unwrap().unwrap();
}

#[test]
fn registry_entry_wires_profile_and_callbacks() {
    let registry = crate::registry::PlatformRegistry::with_builtin();
    let entry = registry.get("telegram").unwrap();
    assert_eq!(entry.authz, authz_names());
    let profile = tempfile::tempdir().unwrap();
    let mut config = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config.extra.insert("token".into(), json!("T"));
    config.extra.insert(
        "profile_root".into(),
        json!(profile.path().to_string_lossy()),
    );
    let adapter = registry.create_adapter("telegram", &config).unwrap();
    assert_eq!(adapter.id(), PlatformId::new("telegram"));
}

#[tokio::test]
async fn shared_approval_card_buttons_authorize_and_retire_live_waiters() {
    let (fake, base) = server().await;
    let telegram = Arc::new(platform(&base).with_allowed_users(["42".to_owned(), "7".to_owned()]));
    assert!(telegram.connect().await.unwrap());
    let registry = Arc::new(crate::approval::ApprovalRegistry::default());
    telegram.attach_approval_registry(registry.clone());
    let request_id = registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-shared",
        tool_name: "terminal",
        description: "rm -rf /tmp/x",
        allow_once: true,
        allow_session: true,
        allow_permanent: true,
        smart_denied: false,
        authority: crate::approval::ApprovalAuthority {
            requester_id: "42".to_owned(),
            requester_name: "Owner".to_owned(),
            chat_type: "dm".to_owned(),
            approvers: vec!["42".to_owned()],
            ..Default::default()
        },
        source: None,
    });
    let card = crate::approval::ApprovalCard {
        request_id: request_id.clone(),
        session_key: "sess-shared".to_owned(),
        command: "rm -rf /tmp/x".to_owned(),
        description: Some("dangerous".to_owned()),
        allow_once: true,
        allow_session: true,
        allow_permanent: true,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    let approval = telegram.send_approval_card("42", &card, None).await;
    assert!(approval.success);
    let posted = fake.calls("sendMessage").pop().unwrap();
    let data = posted["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(data.starts_with("ea:once:"));
    let click = |id: &str, user: &str, data: &str| {
        json!({
            "update_id": 1,
            "callback_query": {
                "id": id,
                "from": {"id": user.parse::<i64>().unwrap(), "is_bot": false, "username": format!("user{user}")},
                "data": data,
                "message": {
                    "message_id": 900,
                    "text": "Approval required",
                    "chat": {"id": 42, "type": "private"},
                },
            }
        })
    };
    // An allowed chat member still fails the approval's requester binding.
    assert!(
        telegram
            .handle_callback_query(&click("q1", "7", &data))
            .await
    );
    let answer = fake.calls("answerCallbackQuery").pop().unwrap();
    assert_eq!(
        answer["text"],
        json!("Only Owner can answer this approval.")
    );
    assert_eq!(answer["show_alert"], json!(true));
    assert!(registry.get_pending(&request_id).is_some());
    assert!(telegram.interaction_decisions().is_empty());

    // The requester resolves the live waiter and the card drops its keyboard.
    assert!(
        telegram
            .handle_callback_query(&click("q2", "42", &data))
            .await
    );
    let answer = fake.calls("answerCallbackQuery").pop().unwrap();
    assert!(answer["text"].as_str().unwrap().contains("Approved once"));
    assert!(registry.get_pending(&request_id).is_none());
    let edit = fake.calls("editMessageText").pop().unwrap();
    assert_eq!(edit["reply_markup"], json!({"inline_keyboard": []}));
    let decisions = telegram.interaction_decisions();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["session_key"], json!("sess-shared"));

    // Timeout/cancel retirement edits the stored card to a button-less notice.
    let second = registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-shared",
        tool_name: "terminal",
        description: "second command",
        allow_once: true,
        allow_session: true,
        allow_permanent: true,
        smart_denied: false,
        authority: crate::approval::ApprovalAuthority::default(),
        source: None,
    });
    let card = crate::approval::ApprovalCard {
        request_id: second.clone(),
        session_key: "sess-shared".to_owned(),
        command: "second command".to_owned(),
        description: None,
        allow_once: true,
        allow_session: true,
        allow_permanent: true,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    assert!(telegram.send_approval_card("42", &card, None).await.success);
    registry.settle_timeout(&second);
    telegram
        .retire_approval_card(&second, crate::approval::APPROVAL_CANCELLED_NOTICE)
        .await;
    let edit = fake.calls("editMessageText").pop().unwrap();
    assert!(
        edit["text"]
            .as_str()
            .unwrap()
            .contains(crate::approval::APPROVAL_CANCELLED_NOTICE)
    );
    assert_eq!(edit["reply_markup"], json!({"inline_keyboard": []}));
    assert!(registry.get_pending(&second).is_none());
}

#[tokio::test]
async fn markdown_v2_formatting_is_opt_in_by_content_and_can_be_disabled() {
    let (fake, base) = server().await;
    let telegram = platform(&base);
    let sent = telegram.send("1", "**bold** and `code`", None, None).await;
    assert!(sent.success);
    let body = fake.calls("sendMessage").pop().unwrap();
    assert_eq!(body["parse_mode"], json!("MarkdownV2"));
    assert_eq!(body["text"], json!("*bold* and `code`"));

    // Plain text keeps the legacy body without parse_mode.
    assert!(telegram.send("1", "plain text", None, None).await.success);
    let plain = fake.calls("sendMessage").pop().unwrap();
    assert!(plain.get("parse_mode").is_none());
    assert_eq!(plain["text"], json!("plain text"));

    let edited = telegram.edit_message("1", "42", "**updated**").await;
    assert!(edited.success);
    let edit = fake.calls("editMessageText").pop().unwrap();
    assert_eq!(edit["parse_mode"], json!("MarkdownV2"));
    assert_eq!(edit["text"], json!("*updated*"));

    assert!(
        telegram
            .send_draft("1", 7, "[docs](https://example.com)", None)
            .await
            .success
    );
    let draft = fake.calls("sendMessageDraft").pop().unwrap();
    assert_eq!(draft["parse_mode"], json!("MarkdownV2"));
    assert_eq!(draft["text"], json!("[docs](https://example.com)"));

    let mut extra = std::collections::BTreeMap::new();
    extra.insert("format_markdown".to_owned(), json!(false));
    let disabled = platform(&base).with_config(PlatformConfig {
        enabled: true,
        extra,
        ..PlatformConfig::default()
    });
    assert!(disabled.send("1", "**bold**", None, None).await.success);
    let body = fake.calls("sendMessage").pop().unwrap();
    assert!(body.get("parse_mode").is_none());
    assert_eq!(body["text"], json!("**bold**"));
}

// ----- Webhook mode, albums, document inlining, fallback IPs, watchdog -----

async fn wait_for<T>(mut probe: impl FnMut() -> Option<T>) -> T {
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(value) = probe() {
                return value;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn webhook_mode_registers_secret_and_serves_authenticated_updates() {
    let (fake, base) = server().await;
    let mut config = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config
        .extra
        .insert("webhook_url".into(), json!("https://bot.example/telegram"));
    config
        .extra
        .insert("webhook_secret".into(), json!("s3cret"));
    config
        .extra
        .insert("webhook_host".into(), json!("127.0.0.1"));
    config.extra.insert("webhook_port".into(), json!(0));
    let telegram = Arc::new(platform(&base).with_config(config));
    assert!(telegram.connect().await.unwrap());
    assert!(fake.calls("deleteWebhook").is_empty());
    let set = fake.calls("setWebhook");
    assert_eq!(set.len(), 1);
    assert_eq!(set[0]["url"], json!("https://bot.example/telegram"));
    assert_eq!(set[0]["secret_token"], json!("s3cret"));
    assert_eq!(set[0]["drop_pending_updates"], json!(false));
    assert!(
        set[0]["allowed_updates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item == "edited_message")
    );

    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let telegram = telegram.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { telegram.listen(sender, shutdown).await })
    };
    let addr = wait_for(|| telegram.webhook_addr()).await;
    let http = reqwest::Client::new();
    let root = format!("http://{addr}");
    let update = json!({
        "update_id": 1,
        "message": {
            "message_id": 10, "text": "webhook hello",
            "chat": {"id": 42, "type": "private"},
            "from": {"id": 42, "is_bot": false, "first_name": "Ann"},
        }
    });
    let raw = serde_json::to_vec(&update).unwrap();

    let missing = http
        .post(format!("{root}/telegram"))
        .header("content-type", "application/json")
        .body(raw.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), 401);
    let wrong = http
        .post(format!("{root}/telegram"))
        .header("content-type", "application/json")
        .header("x-telegram-bot-api-secret-token", "wrong")
        .body(raw.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(wrong.status(), 401);
    let invalid = http
        .post(format!("{root}/telegram"))
        .header("content-type", "application/json")
        .header("x-telegram-bot-api-secret-token", "s3cret")
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(invalid.status(), 400);
    let ok = http
        .post(format!("{root}/telegram"))
        .header("content-type", "application/json")
        .header("x-telegram-bot-api-secret-token", "s3cret")
        .body(raw)
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200);
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "webhook hello");
    assert_eq!(event.source.chat_id, "42");

    // Re-registering after connect never deletes the webhook; shutdown stops the server.
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), listener)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(telegram.webhook_addr().is_none());
}

#[tokio::test]
async fn album_items_merge_and_documents_inline_text() {
    let (fake, base) = server().await;
    let profile = tempfile::tempdir().unwrap();
    let mut config = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config
        .extra
        .insert("media_group_wait_seconds".into(), json!(0));
    let telegram = Arc::new(
        platform(&base)
            .with_profile(profile.path())
            .with_allow_private_urls(true)
            .with_config(config),
    );
    assert!(telegram.connect().await.unwrap());
    fake.updates.lock().unwrap().extend([
        json!({"update_id": 1, "message": {
            "message_id": 11, "caption": "one", "media_group_id": "grp-1",
            "chat": {"id": 1, "type": "private"}, "from": {"id": 1},
            "photo": [{"file_id": "file-1", "file_size": 12}],
        }}),
        json!({"update_id": 2, "message": {
            "message_id": 12, "caption": "two", "media_group_id": "grp-1",
            "chat": {"id": 1, "type": "private"}, "from": {"id": 1},
            "photo": [{"file_id": "file-1", "file_size": 12}],
        }}),
        json!({"update_id": 3, "message": {
            "message_id": 13, "caption": "read this",
            "chat": {"id": 1, "type": "private"}, "from": {"id": 1},
            "document": {"file_id": "doc-txt", "file_name": "note.txt", "mime_type": "text/plain"},
        }}),
    ]);
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let telegram = telegram.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { telegram.listen(sender, shutdown).await })
    };
    let first = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    let (album, document) = if first.media.len() == 2 {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(album.media.len(), 2);
    assert_eq!(album.text, "one\n\ntwo");
    assert_eq!(album.message_type, MessageType::Photo);
    assert!(
        document
            .text
            .starts_with("[Content of note.txt]:\nhello doc"),
        "{}",
        document.text
    );
    assert!(document.text.contains("read this"));
    shutdown.cancel();
    listener.await.unwrap().unwrap();
}

#[tokio::test]
async fn outbound_media_group_uploads_albums_and_falls_back_per_item() {
    let (fake, base) = server().await;
    let profile = tempfile::tempdir().unwrap();
    let images = profile.path().join("cache/images");
    std::fs::create_dir_all(&images).unwrap();
    let first = images.join("a.png");
    let second = images.join("b.png");
    std::fs::write(&first, b"png-a").unwrap();
    std::fs::write(&second, b"png-b").unwrap();
    let telegram = platform(&base)
        .with_profile(profile.path())
        .with_media_policy(MediaPolicy::from_profile(profile.path()));
    let attachments = vec![
        MediaAttachment {
            kind: MessageType::Photo,
            location: first.to_string_lossy().into_owned(),
            mime_type: Some("image/png".into()),
            file_name: Some("a.png".into()),
        },
        MediaAttachment {
            kind: MessageType::Photo,
            location: second.to_string_lossy().into_owned(),
            mime_type: Some("image/png".into()),
            file_name: Some("b.png".into()),
        },
    ];
    let result = telegram
        .send_media_group(
            "1",
            &attachments,
            Some("album caption"),
            Some("5"),
            Some(&json!({"thread_id": "9"})),
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    assert_eq!(result.message_id.as_deref(), Some("902"));
    assert_eq!(result.continuation_message_ids, vec!["901".to_owned()]);
    let raw = fake.raw_calls("sendMediaGroup");
    assert_eq!(raw.len(), 1);
    let body = String::from_utf8_lossy(&raw[0]);
    assert!(body.contains("album caption"));
    assert!(body.contains("attach://file0"));
    assert!(body.contains("attach://file1"));
    assert!(body.contains("message_thread_id"));

    // A refused media group falls back to individual sendPhoto uploads.
    fake.failures.lock().unwrap().push((
        "sendMediaGroup".to_owned(),
        json!({"ok": false, "error_code": 400, "description": "Bad Request: media group rejected"}),
    ));
    let fallback = telegram
        .send_media_group("1", &attachments, Some("fallback"), None, None)
        .await;
    assert!(fallback.success, "{:?}", fallback.error);
    assert_eq!(fake.calls("sendPhoto").len(), 2);
}

#[tokio::test]
async fn fallback_ips_route_to_loopback_with_hostname_kept() {
    let (fake, base) = server().await;
    let url = reqwest::Url::parse(&base).unwrap();
    let port = url.port().unwrap();
    let api_base = format!("http://api.telegram.org:{port}/bot");
    let telegram = TelegramPlatform::new("TEST:TOKEN", Some(&api_base))
        .unwrap()
        .with_allow_private_urls(true)
        .with_fallback_ips(["127.0.0.1".to_owned()]);
    let sent = telegram.send("1", "via fallback", None, None).await;
    assert!(sent.success, "{:?}", sent.error);
    assert_eq!(fake.calls("sendMessage").len(), 1);
    assert_eq!(fake.calls("sendMessage")[0]["text"], json!("via fallback"));
}

#[tokio::test]
async fn watchdog_pending_probe_restarts_polling_without_waiting_for_errors() {
    let (fake, base) = server().await;
    *fake.pending_updates.lock().unwrap() = 3;
    fake.updates
        .lock()
        .unwrap()
        .push(json!({"update_id": 10, "message": {
            "message_id": 1, "text": "one",
            "chat": {"id": 1, "type": "private"}, "from": {"id": 1},
        }}));
    let mut config = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config.extra.insert("polling_heartbeat_ms".into(), json!(5));
    config.extra.insert("polling_confirm_ms".into(), json!(5));
    let telegram = Arc::new(platform(&base).with_config(config));
    assert!(telegram.connect().await.unwrap());
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let telegram = telegram.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { telegram.listen(sender, shutdown).await })
    };
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "one");
    wait_for(|| {
        (fake.calls("getWebhookInfo").len() >= 2 && fake.calls("getUpdates").len() >= 2)
            .then_some(())
    })
    .await;
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), listener)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn direct_message_topic_routing_overrides_thread_and_general_topic_is_omitted() {
    let (fake, base) = server().await;
    let telegram = platform(&base);
    let sent = telegram
        .send(
            "-100",
            "dm topic",
            Some("5"),
            Some(&json!({"thread_id": "9", "direct_messages_topic_id": "20189"})),
        )
        .await;
    assert!(sent.success);
    let body = fake.calls("sendMessage").pop().unwrap();
    assert_eq!(body["direct_messages_topic_id"], json!(20189));
    assert!(body.get("message_thread_id").is_none());

    // A forum General topic (`thread_id == "1"`) must not be sent as message_thread_id.
    assert!(
        telegram
            .send("1", "general", None, Some(&json!({"thread_id": "1"})))
            .await
            .success
    );
    let body = fake.calls("sendMessage").pop().unwrap();
    assert!(body.get("message_thread_id").is_none());

    // Drafts use the same DM-topic routing ladder.
    assert!(
        telegram
            .send_draft(
                "-100",
                7,
                "draft",
                Some(&json!({"telegram_direct_messages_topic_id": 20197}))
            )
            .await
            .success
    );
    let draft = fake.calls("sendMessageDraft").pop().unwrap();
    assert_eq!(draft["direct_messages_topic_id"], json!(20197));
    assert!(draft.get("message_thread_id").is_none());
}

// ----- Telegram pickers, inline picker, vault code and command menu -----

fn picker_click(
    query_id: &str,
    chat_id: &str,
    user_id: &str,
    message_id: i64,
    data: &str,
) -> Value {
    json!({
        "update_id": 1,
        "callback_query": {
            "id": query_id,
            "from": {"id": user_id.parse::<i64>().unwrap(), "is_bot": false, "username": format!("user{user_id}")},
            "data": data,
            "message": {
                "message_id": message_id,
                "text": "picker",
                "chat": {"id": chat_id.parse::<i64>().unwrap(), "type": "private"},
            },
        }
    })
}

fn model_callback(
    calls: Arc<Mutex<Vec<(String, String, String)>>>,
    result: Result<String, String>,
) -> ModelSelectedCallback {
    Arc::new(move |chat, model, provider| {
        let calls = calls.clone();
        let result = result.clone();
        Box::pin(async move {
            calls.lock().unwrap().push((chat, model, provider));
            result
        })
    })
}

fn choice_callback(
    calls: Arc<Mutex<Vec<(String, String)>>>,
    result: Result<String, String>,
) -> ChoiceSelectedCallback {
    Arc::new(move |chat, value| {
        let calls = calls.clone();
        let result = result.clone();
        Box::pin(async move {
            calls.lock().unwrap().push((chat, value));
            result
        })
    })
}

fn keyboard_buttons(value: &Value) -> Vec<Value> {
    value["reply_markup"]["inline_keyboard"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|row| row.as_array().into_iter().flatten())
        .cloned()
        .collect()
}

#[tokio::test]
async fn model_picker_drills_down_paginates_switches_and_binds_message() {
    let (fake, base) = server().await;
    let telegram = Arc::new(platform(&base).with_allowed_users(["42".to_owned(), "7".to_owned()]));
    let mut provider_one_models: Vec<String> = (0..10)
        .map(|index| format!("provider_one/model-{index}"))
        .collect();
    provider_one_models.push("provider_one/tail".to_owned());
    let providers = vec![
        json!({
            "slug": "provider_one", "name": "Provider One",
            "models": provider_one_models, "total_models": 11, "is_current": true,
        }),
        json!({
            "slug": "bedrock", "name": "AWS Bedrock", "total_models": 50,
            "models": [
                "global.anthropic.claude-opus-4-5-20251101-v1:0",
                "global.anthropic.claude-sonnet-4-5-20250929-v1:0",
                "global.anthropic.claude-haiku-4-5-20251001-v1:0",
                "global.anthropic.claude-opus-4-1-20250805-v1:0",
            ],
        }),
    ];
    let calls = Arc::new(Mutex::new(Vec::new()));
    let callback = model_callback(
        calls.clone(),
        Ok("Switched to `provider_one/tail`".to_owned()),
    );
    let sent = telegram
        .send_model_picker(
            "42",
            &providers,
            "model_1",
            "provider_one",
            "sess-1",
            Some(callback),
            Some(&json!({"user_id": "42"})),
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    assert_eq!(sent.message_id.as_deref(), Some("900"));
    let posted = fake.calls("sendMessage").pop().unwrap();
    assert_eq!(posted["parse_mode"], json!("MarkdownV2"));
    let posted_text = posted["text"].as_str().unwrap();
    assert!(posted_text.contains("provider\\_one"), "{posted_text}");
    assert!(posted_text.contains("`model_1`"), "{posted_text}");
    let callbacks: Vec<String> = keyboard_buttons(&posted)
        .iter()
        .filter_map(|button| button["callback_data"].as_str().map(str::to_owned))
        .collect();
    assert!(callbacks.iter().any(|data| data == "mp:provider_one"));
    assert!(callbacks.iter().any(|data| data == "mp:bedrock"));
    assert!(callbacks.iter().any(|data| data == "mx"));

    // Requester binding: another allowed user cannot answer the opener's picker.
    assert!(
        telegram
            .handle_callback_query(&picker_click("q0", "42", "7", 900, "mp:bedrock"))
            .await
    );
    let refusal = fake.calls("answerCallbackQuery").pop().unwrap();
    assert_eq!(refusal["show_alert"], json!(true));
    assert!(
        refusal["text"]
            .as_str()
            .unwrap()
            .contains("Only the person who opened this picker")
    );
    assert!(calls.lock().unwrap().is_empty());

    // Provider drill-down shows distinguishable labels and the overflow note.
    assert!(
        telegram
            .handle_callback_query(&picker_click("q1", "42", "42", 900, "mp:bedrock"))
            .await
    );
    let answer = fake.calls("answerCallbackQuery").pop().unwrap();
    assert_eq!(answer["callback_query_id"], json!("q1"));
    let edit = fake.calls("editMessageText").pop().unwrap();
    assert_eq!(edit["parse_mode"], json!("MarkdownV2"));
    assert!(edit["text"].as_str().unwrap().contains("AWS Bedrock"));
    assert!(
        edit["text"]
            .as_str()
            .unwrap()
            .contains("\n_46 more available — type `/model"),
        "{}",
        edit["text"]
    );
    let rows = edit["reply_markup"]["inline_keyboard"].as_array().unwrap();
    let model_rows: Vec<&Value> = rows
        .iter()
        .filter(|row| {
            row[0]["callback_data"]
                .as_str()
                .is_some_and(|data| data.starts_with("mm:"))
        })
        .collect();
    let labels: Vec<String> = model_rows
        .iter()
        .map(|row| row[0]["text"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        labels,
        vec![
            "claude-opus-4-5-20251101-v1:0",
            "claude-sonnet-4-5-20250929-v1:0",
            "claude-haiku-4-5-20251001-v1:0",
            "claude-opus-4-1-20250805-v1:0",
        ]
    );
    assert!(
        model_rows
            .iter()
            .all(|row| row.as_array().unwrap().len() == 1)
    );
    let all_buttons = keyboard_buttons(&edit);
    assert!(
        all_buttons
            .iter()
            .any(|b| b["callback_data"] == json!("mb"))
    );
    assert!(
        all_buttons
            .iter()
            .any(|b| b["callback_data"] == json!("mx"))
    );

    // Back returns to the provider list; provider model page navigation works.
    assert!(
        telegram
            .handle_callback_query(&picker_click("q2", "42", "42", 900, "mb"))
            .await
    );
    let back = fake.calls("editMessageText").pop().unwrap();
    assert!(back["text"].as_str().unwrap().contains("provider\\_one"));
    assert!(
        telegram
            .handle_callback_query(&picker_click("q3", "42", "42", 900, "mp:provider_one"))
            .await
    );
    let page0 = fake.calls("editMessageText").pop().unwrap();
    let page0_buttons = keyboard_buttons(&page0);
    assert!(page0_buttons.iter().any(
        |b| b["callback_data"] == json!("mg:1") && b["text"].as_str().unwrap().contains("Next")
    ));
    assert_eq!(
        page0_buttons
            .iter()
            .filter(|b| b["callback_data"]
                .as_str()
                .is_some_and(|data| data.starts_with("mm:")))
            .count(),
        8
    );
    assert!(
        telegram
            .handle_callback_query(&picker_click("q4", "42", "42", 900, "mg:1"))
            .await
    );
    let page1 = fake.calls("editMessageText").pop().unwrap();
    let page1_buttons = keyboard_buttons(&page1);
    let page1_models: Vec<&str> = page1_buttons
        .iter()
        .filter_map(|b| b["callback_data"].as_str())
        .filter(|data| data.starts_with("mm:"))
        .collect();
    assert_eq!(page1_models, vec!["mm:8", "mm:9", "mm:10"]);

    // Invalid page / provider errors answer without consuming the picker state.
    assert!(
        telegram
            .handle_callback_query(&picker_click("q5", "42", "42", 900, "mg:bad"))
            .await
    );
    assert!(
        fake.calls("answerCallbackQuery").pop().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("Invalid page")
    );
    assert!(
        telegram
            .handle_callback_query(&picker_click("q6", "42", "42", 900, "mp:missing"))
            .await
    );
    assert!(
        fake.calls("answerCallbackQuery").pop().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("Provider not found")
    );

    // Tap the tail model: callback receives full ids, result edits buttonless, decision recorded.
    assert!(
        telegram
            .handle_callback_query(&picker_click("q7", "42", "42", 900, "mm:10"))
            .await
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[(
            "42".to_owned(),
            "provider_one/tail".to_owned(),
            "provider_one".to_owned()
        )]
    );
    let answer = fake.calls("answerCallbackQuery").pop().unwrap();
    assert!(answer["text"].as_str().unwrap().contains("Model switched"));
    let result_edit = fake.calls("editMessageText").pop().unwrap();
    assert!(result_edit["text"].as_str().unwrap().contains("Switched"));
    assert_eq!(result_edit["reply_markup"], json!({"inline_keyboard": []}));
    let decisions = telegram.interaction_decisions();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["kind"], json!("model_picker"));
    assert_eq!(decisions[0]["model_id"], json!("provider_one/tail"));
    assert_eq!(decisions[0]["provider"], json!("provider_one"));
    assert_eq!(decisions[0]["success"], json!(true));
    // Picker state was consumed: another tap is expired.
    assert!(
        telegram
            .handle_callback_query(&picker_click("q8", "42", "42", 900, "mm:0"))
            .await
    );
    assert!(
        fake.calls("answerCallbackQuery").pop().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("expired")
    );

    // Cancel and old-card binding: an older card cannot answer a newer picker.
    let first = telegram
        .send_model_picker(
            "42",
            &providers,
            "model_1",
            "provider_one",
            "sess-2",
            Some(model_callback(calls.clone(), Ok("ok".to_owned()))),
            Some(&json!({"user_id": "42"})),
        )
        .await;
    let second = telegram
        .send_model_picker(
            "42",
            &providers,
            "model_1",
            "provider_one",
            "sess-3",
            Some(model_callback(calls.clone(), Ok("ok".to_owned()))),
            Some(&json!({"user_id": "42"})),
        )
        .await;
    assert!(first.success && second.success);
    assert_ne!(first.message_id, second.message_id);
    let first_id = first.message_id.unwrap().parse::<i64>().unwrap();
    let second_id = second.message_id.unwrap().parse::<i64>().unwrap();
    assert!(
        telegram
            .handle_callback_query(&picker_click("old", "42", "42", first_id, "mx"))
            .await
    );
    assert!(
        fake.calls("answerCallbackQuery").pop().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("expired")
    );
    assert!(
        telegram
            .handle_callback_query(&picker_click("new", "42", "42", second_id, "mx"))
            .await
    );
    let cancelled = fake.calls("editMessageText").pop().unwrap();
    assert!(
        cancelled["text"]
            .as_str()
            .unwrap()
            .contains("Model selection cancelled")
    );
    // Failure result is reported as an error toast + decision.
    let failed = telegram
        .send_model_picker(
            "42",
            &providers,
            "model_1",
            "provider_one",
            "sess-4",
            Some(model_callback(calls, Err("boom".to_owned()))),
            Some(&json!({"user_id": "42"})),
        )
        .await;
    let failed_id = failed.message_id.unwrap().parse::<i64>().unwrap();
    assert!(
        telegram
            .handle_callback_query(&picker_click("fail", "42", "42", failed_id, "mp:bedrock"))
            .await
    );
    assert!(
        telegram
            .handle_callback_query(&picker_click("fail2", "42", "42", failed_id, "mm:0"))
            .await
    );
    assert!(
        fake.calls("answerCallbackQuery").pop().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("Switch failed")
    );
    assert_eq!(
        telegram.interaction_decisions().pop().unwrap()["success"],
        json!(false)
    );
}

#[tokio::test]
async fn model_picker_folds_provider_groups_and_preserves_cased_slugs() {
    let (fake, base) = server().await;
    let telegram = Arc::new(platform(&base).with_allowed_users(["42".to_owned()]));
    let providers = vec![
        json!({"slug": "Kimi-Coding", "name": "Kimi Coding", "models": ["k2"], "total_models": 1}),
        json!({"slug": "kimi-coding-cn", "name": "Kimi CN", "models": ["k2-cn"], "total_models": 1}),
        json!({"slug": "Axonhub", "name": "Axon", "models": ["a"], "total_models": 1}),
    ];
    let sent = telegram
        .send_model_picker(
            "42",
            &providers,
            "m",
            "Kimi-Coding",
            "s",
            Some(model_callback(
                Arc::new(Mutex::new(Vec::new())),
                Ok("ok".into()),
            )),
            None,
        )
        .await;
    assert!(sent.success);
    let posted = fake.calls("sendMessage").pop().unwrap();
    let buttons = keyboard_buttons(&posted);
    let group = buttons
        .iter()
        .find(|button| button["callback_data"] == json!("mpg:kimi"))
        .expect("kimi group button");
    assert!(group["text"].as_str().unwrap().contains("(2)"));
    assert!(
        buttons
            .iter()
            .any(|button| button["callback_data"] == json!("mp:Axonhub"))
    );
    let msg_id = sent.message_id.unwrap().parse::<i64>().unwrap();
    assert!(
        telegram
            .handle_callback_query(&picker_click("g1", "42", "42", msg_id, "mpg:kimi"))
            .await
    );
    let edit = fake.calls("editMessageText").pop().unwrap();
    let callbacks: Vec<String> = keyboard_buttons(&edit)
        .iter()
        .filter_map(|button| button["callback_data"].as_str().map(str::to_owned))
        .collect();
    assert!(callbacks.iter().any(|data| data == "mp:Kimi-Coding"));
    assert!(callbacks.iter().any(|data| data == "mp:kimi-coding-cn"));
    assert!(
        telegram
            .handle_callback_query(&picker_click("g2", "42", "42", msg_id, "mpg:missing"))
            .await
    );
    assert!(
        fake.calls("answerCallbackQuery").pop().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("Group not found")
    );
}

#[tokio::test]
async fn choice_picker_applies_selection_and_binds_message() {
    let (fake, base) = server().await;
    let telegram = Arc::new(platform(&base).with_allowed_users(["42".to_owned()]));
    let choices = vec![
        json!({"value": "high", "label": "High", "is_current": true}),
        json!({"value": "low", "label": "Low"}),
    ];
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sent = telegram
        .send_choice_picker(
            "42",
            "Reasoning effort",
            &choices,
            "sess-1",
            Some(choice_callback(calls.clone(), Ok("Applied high".into()))),
            Some(&json!({"user_id": "42"})),
        )
        .await;
    assert!(sent.success);
    let posted = fake.calls("sendMessage").pop().unwrap();
    let buttons = keyboard_buttons(&posted);
    assert_eq!(buttons[0]["text"], json!("✓ High"));
    assert_eq!(buttons[0]["callback_data"], json!("cp:0"));
    assert_eq!(buttons[1]["text"], json!("Low"));
    let first_id = sent.message_id.unwrap().parse::<i64>().unwrap();
    let second = telegram
        .send_choice_picker(
            "42",
            "Reasoning effort",
            &choices,
            "sess-2",
            Some(choice_callback(calls.clone(), Ok("Applied low".into()))),
            Some(&json!({"user_id": "42"})),
        )
        .await;
    let second_id = second.message_id.unwrap().parse::<i64>().unwrap();
    // Old card cannot consume the newer picker.
    assert!(
        telegram
            .handle_callback_query(&picker_click("old", "42", "42", first_id, "cp:0"))
            .await
    );
    assert!(calls.lock().unwrap().is_empty());
    // Invalid index keeps state.
    assert!(
        telegram
            .handle_callback_query(&picker_click("bad", "42", "42", second_id, "cp:9"))
            .await
    );
    assert!(
        fake.calls("answerCallbackQuery").pop().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("Invalid selection")
    );
    assert!(
        telegram
            .handle_callback_query(&picker_click("ok", "42", "42", second_id, "cp:1"))
            .await
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[("42".to_owned(), "low".to_owned())]
    );
    let edit = fake.calls("editMessageText").pop().unwrap();
    assert!(edit["text"].as_str().unwrap().contains("Applied low"));
    assert_eq!(edit["reply_markup"], json!({"inline_keyboard": []}));
    let decision = telegram.interaction_decisions().pop().unwrap();
    assert_eq!(decision["kind"], json!("choice_picker"));
    assert_eq!(decision["choice"], json!("low"));
    // Expired state + empty choices failure.
    assert!(
        telegram
            .handle_callback_query(&picker_click("gone", "42", "42", second_id, "cp:0"))
            .await
    );
    assert!(
        fake.calls("answerCallbackQuery").pop().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("expired")
    );
    let empty = telegram
        .send_choice_picker("42", "Title", &[], "sess", None, None)
        .await;
    assert!(!empty.success);
    assert_eq!(empty.error.as_deref(), Some("No choices"));
}

#[tokio::test]
async fn vault_code_author_reply_is_deleted_submitted_and_never_logged() {
    let (fake, base) = server().await;
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(1_000_000));
    let clock_fn = clock.clone();
    let telegram = Arc::new(
        platform(&base)
            .with_allowed_users(["111".to_owned(), "222".to_owned()])
            .with_vault_clock_ms(Arc::new(move || {
                clock_fn.load(std::sync::atomic::Ordering::SeqCst)
            })),
    );
    let submitted = Arc::new(Mutex::new(Vec::new()));
    let submit_calls = submitted.clone();
    let submit: VaultCodeSubmit = Arc::new(move |code: String| {
        submit_calls.lock().unwrap().push(code);
        true
    });
    let sent = telegram
        .send_vault_code_prompt(
            "111",
            "login.example.com",
            "Use the SMS code",
            "111",
            submit.clone(),
            30.0,
            None,
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let posted = fake.calls("sendMessage").pop().unwrap();
    assert_eq!(posted["parse_mode"], json!("HTML"));
    let text = posted["text"].as_str().unwrap();
    assert!(text.contains("login.example.com"));
    assert!(text.contains("Use the SMS code"));
    assert_eq!(posted["reply_markup"]["force_reply"], json!(true));
    assert_eq!(posted["reply_markup"]["selective"], json!(true));
    assert_eq!(
        posted["reply_markup"]["input_field_placeholder"],
        json!("One-time code")
    );
    let prompt_id = sent.message_id.unwrap().parse::<i64>().unwrap();

    let reply = json!({
        "message_id": 950, "text": " 954145 ",
        "chat": {"id": 111, "type": "private"},
        "from": {"id": 111, "is_bot": false, "first_name": "Ana"},
        "reply_to_message": {"message_id": prompt_id},
    });
    assert!(telegram.consume_vault_code_reply(&reply).await);
    assert_eq!(submitted.lock().unwrap().as_slice(), &["954145".to_owned()]);
    let delete = fake.calls("deleteMessage").pop().unwrap();
    assert_eq!(delete["message_id"], json!(950));
    let card_edit = fake.calls("editMessageText").pop().unwrap();
    assert!(
        card_edit["text"]
            .as_str()
            .unwrap()
            .contains("Code submitted")
    );
    assert_eq!(card_edit["reply_markup"], json!({"inline_keyboard": []}));
    // The code never appears in any API payload or decision log.
    for (_, body) in fake.calls.lock().unwrap().iter() {
        assert!(!body.to_string().contains("954145"));
    }
    assert!(telegram.interaction_decisions().is_empty());
    assert_eq!(telegram.live_vault_code_count(), 0);

    // A late reply to the ended card is still swallowed and deleted, never submitted.
    let late = json!({
        "message_id": 951, "text": "123456",
        "chat": {"id": 111, "type": "private"},
        "from": {"id": 111, "is_bot": false},
        "reply_to_message": {"message_id": prompt_id},
    });
    assert!(telegram.consume_vault_code_reply(&late).await);
    assert_eq!(submitted.lock().unwrap().len(), 1);
    assert_eq!(
        fake.calls("deleteMessage").pop().unwrap()["message_id"],
        json!(951)
    );
    let notice = fake.calls("sendMessage").pop().unwrap();
    assert!(
        notice["text"]
            .as_str()
            .unwrap()
            .contains("This code request has ended")
    );
    assert!(!notice.to_string().contains("123456"));

    // Other members / unauthorized senders / unrelated group chatter are not captured.
    let group_card = telegram
        .send_vault_code_prompt(
            "-100555",
            "login.example.com",
            "",
            "111",
            submit.clone(),
            30.0,
            None,
        )
        .await;
    assert!(group_card.success);
    let group_prompt_id = group_card.message_id.unwrap().parse::<i64>().unwrap();
    let group_posted = fake.calls("sendMessage").pop().unwrap();
    assert!(
        group_posted["text"]
            .as_str()
            .unwrap()
            .contains("tg://user?id=111")
    );
    let deletes_before = fake.calls("deleteMessage").len();
    let other = json!({
        "message_id": 960, "text": "111111",
        "chat": {"id": -100555, "type": "supergroup"},
        "from": {"id": 222, "is_bot": false},
        "reply_to_message": {"message_id": group_prompt_id},
    });
    assert!(!telegram.consume_vault_code_reply(&other).await);
    let unrelated = json!({
        "message_id": 961, "text": "hello",
        "chat": {"id": -100555, "type": "supergroup"},
        "from": {"id": 111, "is_bot": false},
    });
    assert!(!telegram.consume_vault_code_reply(&unrelated).await);
    let stranger = json!({
        "message_id": 962, "text": "222222",
        "chat": {"id": -100555, "type": "supergroup"},
        "from": {"id": 999, "is_bot": false},
        "reply_to_message": {"message_id": group_prompt_id},
    });
    assert!(!telegram.consume_vault_code_reply(&stranger).await);
    assert_eq!(fake.calls("deleteMessage").len(), deletes_before);
    let author_reply = json!({
        "message_id": 963, "text": "333333",
        "chat": {"id": -100555, "type": "supergroup"},
        "from": {"id": 111, "is_bot": false},
        "reply_to_message": {"message_id": group_prompt_id},
    });
    assert!(telegram.consume_vault_code_reply(&author_reply).await);
    assert_eq!(
        submitted.lock().unwrap().last().map(String::as_str),
        Some("333333")
    );
}

#[tokio::test]
async fn vault_code_cards_expire_independently_with_fake_clock_and_delete_failure_notice() {
    let (fake, base) = server().await;
    let clock = Arc::new(std::sync::atomic::AtomicU64::new(2_000_000));
    let clock_fn = clock.clone();
    let telegram = Arc::new(
        platform(&base)
            .with_allowed_users(["111".to_owned()])
            .with_vault_clock_ms(Arc::new(move || {
                clock_fn.load(std::sync::atomic::Ordering::SeqCst)
            })),
    );
    let submitted = Arc::new(Mutex::new(Vec::new()));
    let submit_calls = submitted.clone();
    let submit: VaultCodeSubmit = Arc::new(move |code: String| {
        submit_calls.lock().unwrap().push(code);
        true
    });
    let first = telegram
        .send_vault_code_prompt("111", "a.example", "", "111", submit.clone(), 0.2, None)
        .await;
    let second = telegram
        .send_vault_code_prompt("111", "b.example", "", "111", submit.clone(), 30.0, None)
        .await;
    let first_id = first.message_id.unwrap().parse::<i64>().unwrap();
    let second_id = second.message_id.unwrap().parse::<i64>().unwrap();
    assert_eq!(telegram.live_vault_code_count(), 2);
    clock.store(2_000_500, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(telegram.retire_expired_vault_cards().await, 1);
    assert_eq!(telegram.live_vault_code_count(), 1);
    let expired_edit = fake.calls("editMessageText").pop().unwrap();
    assert!(expired_edit["text"].as_str().unwrap().contains("ended"));
    // The newer card survived; private-chat text not replying to a card answers the newest live card.
    let code_reply = json!({
        "message_id": 970, "text": "777777",
        "chat": {"id": 111, "type": "private"},
        "from": {"id": 111, "is_bot": false},
        "reply_to_message": {"message_id": 555},
    });
    assert!(telegram.consume_vault_code_reply(&code_reply).await);
    assert_eq!(submitted.lock().unwrap().as_slice(), &["777777".to_owned()]);
    // A late reply to the expired first card is still deleted and not submitted again.
    let late_first = json!({
        "message_id": 971, "text": "888888",
        "chat": {"id": 111, "type": "private"},
        "from": {"id": 111, "is_bot": false},
        "reply_to_message": {"message_id": first_id},
    });
    assert!(telegram.consume_vault_code_reply(&late_first).await);
    assert_eq!(submitted.lock().unwrap().len(), 1);

    // Delete failure sends the explicit delete-failed notice without echoing the code.
    fake.failures.lock().unwrap().push((
        "deleteMessage".to_owned(),
        json!({"ok": false, "error_code": 403, "description": "Forbidden"}),
    ));
    let third = telegram
        .send_vault_code_prompt("111", "c.example", "", "111", submit, 30.0, None)
        .await;
    let third_id = third.message_id.unwrap().parse::<i64>().unwrap();
    let third_reply = json!({
        "message_id": 972, "text": "999999",
        "chat": {"id": 111, "type": "private"},
        "from": {"id": 111, "is_bot": false},
        "reply_to_message": {"message_id": third_id},
    });
    assert!(telegram.consume_vault_code_reply(&third_reply).await);
    let mut notices = fake.calls("sendMessage");
    let notice = notices.pop().unwrap();
    assert!(
        notice["text"]
            .as_str()
            .unwrap()
            .contains("Couldn't delete your reply")
    );
    assert!(!notice.to_string().contains("999999"));
    let _ = second_id;
}

#[tokio::test]
async fn inline_queries_answer_articles_paginate_and_deny_unauthorized_senders() {
    let (fake, base) = server().await;
    let catalog: Vec<InlineCommand> = std::iter::once(InlineCommand {
        name: "plan".into(),
        description: "Plan mode".into(),
    })
    .chain((0..60).map(|index| InlineCommand {
        name: format!("cmd{index:03}"),
        description: format!("command {index}"),
    }))
    .collect();
    let telegram = Arc::new(
        platform(&base)
            .with_allowed_users(["42".to_owned()])
            .with_inline_catalog(catalog),
    );
    let (sender, _receiver) = mpsc::channel(1);
    let dispatch = |update: Value| {
        let telegram = telegram.clone();
        let sender = sender.clone();
        async move {
            let mut albums = AlbumBuffer::new();
            telegram
                .dispatch_update(&update, &mut albums, 0, &sender)
                .await
        }
    };
    assert!(
        dispatch(json!({
            "update_id": 1,
            "inline_query": {
                "id": "iq1", "query": "plan migrate auth to OIDC", "offset": "",
                "from": {"id": 42, "username": "tester"},
            }
        }))
        .await
    );
    let first = fake.calls("answerInlineQuery").pop().unwrap();
    assert_eq!(first["inline_query_id"], json!("iq1"));
    assert_eq!(first["is_personal"], json!(true));
    assert_eq!(first["cache_time"], json!(10));
    let results = first["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0]["title"], json!("/plan"));
    assert_eq!(
        results[0]["input_message_content"]["message_text"],
        json!("/plan migrate auth to OIDC")
    );
    assert_eq!(first["next_offset"], json!(""));

    // Negative offset serves the first page; valid offset paginates.
    assert!(
        dispatch(json!({
            "update_id": 2,
            "inline_query": {
                "id": "iq2", "query": "cmd", "offset": "-3",
                "from": {"id": 42},
            }
        }))
        .await
    );
    let negative = fake.calls("answerInlineQuery").pop().unwrap();
    let results = negative["results"].as_array().unwrap();
    assert_eq!(results.len(), 50);
    assert_eq!(results[0]["title"], json!("/cmd000"));
    assert_eq!(negative["next_offset"], json!("50"));
    assert!(
        dispatch(json!({
            "update_id": 3,
            "inline_query": {
                "id": "iq3", "query": "cmd", "offset": "50",
                "from": {"id": 42},
            }
        }))
        .await
    );
    let second_page = fake.calls("answerInlineQuery").pop().unwrap();
    assert_eq!(second_page["results"].as_array().unwrap().len(), 10);
    assert_eq!(second_page["next_offset"], json!(""));

    // Unauthorized and missing-user queries get an empty answer without leaking results.
    assert!(
        dispatch(json!({
            "update_id": 4,
            "inline_query": {
                "id": "iq4", "query": "plan", "offset": "",
                "from": {"id": 99},
            }
        }))
        .await
    );
    let denied = fake.calls("answerInlineQuery").pop().unwrap();
    assert_eq!(denied["results"], json!([]));
    assert!(denied.get("next_offset").is_none());
    assert!(
        dispatch(json!({
            "update_id": 5,
            "inline_query": {"id": "iq5", "query": "plan", "offset": ""}
        }))
        .await
    );
    assert_eq!(
        fake.calls("answerInlineQuery").pop().unwrap()["results"],
        json!([])
    );

    // Answer failures are swallowed (best-effort inline handling never breaks dispatch).
    fake.failures.lock().unwrap().push((
        "answerInlineQuery".to_owned(),
        json!({"ok": false, "error_code": 400, "description": "Bad Request"}),
    ));
    assert!(
        dispatch(json!({
            "update_id": 6,
            "inline_query": {
                "id": "iq6", "query": "plan", "offset": "",
                "from": {"id": 42},
            }
        }))
        .await
    );
}

#[tokio::test]
async fn command_menu_registers_scopes_prioritizes_forums_and_reports_failures() {
    let (fake, base) = server().await;
    let mut config = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config.extra.insert(
        "command_menu".into(),
        json!({
            "max_commands": 3,
            "priority_mode": "prepend",
            "priority": ["dynamic_skill"],
            "commands": [
                {"command": "help", "description": "Show help \u{2014} all commands"},
                {"command": "new", "description": "Start a new session"},
                {"command": "dynamic_skill", "description": "Dynamic skill command", "source": "dynamic"},
                {"command": "extra", "description": "Extra"}
            ]
        }),
    );
    let telegram = Arc::new(platform(&base).with_config(config));
    assert!(telegram.connect().await.unwrap());
    let registrations = fake.calls("setMyCommands");
    assert_eq!(registrations.len(), 3);
    let scopes: Vec<&str> = registrations
        .iter()
        .map(|body| body["scope"]["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        scopes,
        vec!["default", "all_private_chats", "all_group_chats"]
    );
    let commands = registrations[0]["commands"].as_array().unwrap();
    assert_eq!(commands.len(), 3);
    assert_eq!(commands[0]["command"], json!("dynamic_skill"));
    assert_eq!(commands[1]["command"], json!("help"));
    assert_eq!(
        commands[1]["description"],
        json!("Show help - all commands")
    );

    // Lazy forum registration is race-safe and chat-scoped; a second call is a no-op.
    let (left, right) = tokio::join!(
        telegram.ensure_forum_commands("-100777"),
        telegram.ensure_forum_commands("-100777")
    );
    assert!(left ^ right, "exactly one caller registers the forum");
    let chat_calls: Vec<Value> = fake
        .calls("setMyCommands")
        .into_iter()
        .filter(|body| body["scope"]["type"] == json!("chat"))
        .collect();
    assert_eq!(chat_calls.len(), 1);
    assert_eq!(chat_calls[0]["scope"]["chat_id"], json!(-100777));
    assert!(!telegram.ensure_forum_commands("-100777").await);

    // Forum inbound dispatch triggers lazy chat-scoped registration for a new chat.
    let (sender, _receiver) = mpsc::channel(1);
    let mut albums = AlbumBuffer::new();
    assert!(
        telegram
            .dispatch_update(
                &json!({
                    "update_id": 10,
                    "message": {
                        "message_id": 20, "text": "hello forum",
                        "chat": {"id": -100888, "type": "supergroup", "is_forum": true, "title": "Forum"},
                        "from": {"id": 5, "is_bot": false, "first_name": "Ann"},
                    }
                }),
                &mut albums,
                0,
                &sender,
            )
            .await
    );
    assert!(
        fake.calls("setMyCommands")
            .iter()
            .any(|body| body["scope"] == json!({"type": "chat", "chat_id": -100888}))
    );

    // Scope failures are counted and non-fatal; a direct set_command_menu returns a summary.
    fake.failures.lock().unwrap().push((
        "setMyCommands".to_owned(),
        json!({"ok": false, "error_code": 400, "description": "Bad Request"}),
    ));
    let summary = telegram
        .set_command_menu(&[
            ("help".to_owned(), "Show help".to_owned()),
            ("My-Command".to_owned(), "Do a thing".to_owned()),
        ])
        .await;
    assert_eq!(summary.total, 2);
    assert_eq!(summary.registered, 2);
    assert_eq!(summary.failed, 1);
    assert!(!summary.fingerprint.is_empty());
    assert!(
        telegram
            .set_command_menu(&[("help".to_owned(), "Show help".to_owned())])
            .await
            .registered
            >= 1
    );
    assert!(!telegram.ensure_forum_commands("not-a-chat").await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_event_handler_receives_authorized_edits_and_reactions() {
    let (_fake, base) = server().await;
    let seen: Arc<Mutex<Vec<(PlatformEvent, SessionSource)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = seen.clone();
    let telegram = Arc::new(
        platform(&base)
            .with_allowed_users(["42".to_owned()])
            .with_platform_event_handler(move |event, source| {
                captured.lock().unwrap().push((event, source));
            }),
    );
    let (sender, mut receiver) = mpsc::channel(4);
    let mut albums = AlbumBuffer::new();

    let edited = json!({
        "update_id": 1,
        "edited_message": {
            "message_id": 8,
            "chat": {"id": -100, "type": "supergroup", "is_forum": true, "title": "Forum"},
            "from": {"id": 42, "username": "ann"},
            "message_thread_id": 9,
            "is_topic_message": true,
            "edit_date": 1767225600,
            "text": "changed"
        }
    });
    assert!(
        telegram
            .dispatch_update(&edited, &mut albums, 0, &sender)
            .await
    );
    let reaction = json!({
        "update_id": 2,
        "message_reaction": {
            "chat": {"id": 42, "type": "private"},
            "message_id": 10,
            "user": {"id": 42, "username": "ann"},
            "new_reaction": [{"type": "emoji", "emoji": "👍"}]
        }
    });
    assert!(
        telegram
            .dispatch_update(&reaction, &mut albums, 0, &sender)
            .await
    );
    // An unauthorized actor's event is acknowledged without invoking the handler.
    let unauthorized = json!({
        "update_id": 3,
        "edited_message": {
            "message_id": 9,
            "chat": {"id": 42, "type": "private"},
            "from": {"id": 99, "username": "mallory"},
            "text": "forged"
        }
    });
    assert!(
        telegram
            .dispatch_update(&unauthorized, &mut albums, 0, &sender)
            .await
    );
    // Ordinary messages are untouched and never reach the platform-event handler.
    let normal = json!({
        "update_id": 4,
        "message": {
            "message_id": 11, "text": "hello",
            "chat": {"id": 42, "type": "private"},
            "from": {"id": 42, "is_bot": false, "first_name": "Ann"}
        }
    });
    assert!(
        telegram
            .dispatch_update(&normal, &mut albums, 0, &sender)
            .await
    );
    assert_eq!(receiver.recv().await.unwrap().text, "hello");

    let events = seen.lock().unwrap().clone();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0].0.event_type, "message_edited");
    assert_eq!(events[0].0.to_value()["payload"]["thread_id"], json!("9"));
    assert_eq!(events[0].1.chat_id, "-100");
    assert_eq!(events[1].0.event_type, "reaction");
    assert_eq!(events[1].0.payload["emojis"][0], json!("👍"));
    assert_eq!(events[1].1.chat_id, "42");

    // Polling advertises edited_message/message_reaction only when a handler is installed.
    let (fake_events, base_events) = server().await;
    let event_platform =
        Arc::new(platform(&base_events).with_platform_event_handler(|_event, _source| {}));
    assert!(event_platform.connect().await.unwrap());
    let (tx, _rx) = mpsc::channel(1);
    let shutdown = CancellationToken::new();
    let listener = tokio::spawn({
        let event_platform = event_platform.clone();
        let shutdown = shutdown.clone();
        async move { event_platform.listen(tx, shutdown).await }
    });
    let polls = wait_for(|| {
        let calls = fake_events.calls("getUpdates");
        (!calls.is_empty()).then_some(calls)
    })
    .await;
    let allowed = polls[0]["allowed_updates"].as_array().unwrap();
    assert!(allowed.iter().any(|item| item == "edited_message"));
    assert!(allowed.iter().any(|item| item == "message_reaction"));
    assert!(!allowed.iter().any(|item| item == "callback_query"));
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), listener).await;
    assert!(!fake_events.calls("getUpdates").is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn platform_event_boundary_hook_receives_envelope_value() {
    let (_fake, base) = server().await;
    let seen: Arc<Mutex<Vec<(Value, SessionSource)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&seen);
    let telegram = platform(&base).with_allowed_users(["42".to_owned()]);
    Platform::attach_platform_event_handler(
        &telegram,
        Arc::new(move |event, source| {
            captured.lock().unwrap().push((event, source));
        }),
    );
    let (sender, _receiver) = mpsc::channel(4);
    let mut albums = AlbumBuffer::new();
    let edited = json!({
        "update_id": 1,
        "edited_message": {
            "message_id": 8,
            "chat": {"id": 42, "type": "private"},
            "from": {"id": 42, "username": "ann"},
            "edit_date": 1767225600,
            "text": "changed"
        }
    });
    assert!(
        telegram
            .dispatch_update(&edited, &mut albums, 0, &sender)
            .await
    );
    let events = seen.lock().unwrap().clone();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].0["platform"], "telegram");
    assert_eq!(events[0].0["event_type"], "message_edited");
    assert_eq!(events[0].0["payload"]["text"], "changed");
    assert_eq!(events[0].0["payload"]["message_id"], "8");
    assert_eq!(events[0].1.chat_id, "42");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pairing_store_authorizes_callback_queries() {
    let (_fake, base) = server().await;
    let directory = tempfile::tempdir().unwrap();
    let store = crate::pairing::PairingStore::open(directory.path(), None).unwrap();
    let code = store
        .generate_code("telegram", "42", "Ann")
        .unwrap()
        .unwrap();
    assert!(store.approve_code("telegram", &code).unwrap().is_some());

    let mut config = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config.extra.insert("callbacks".into(), json!(true));
    let telegram = Arc::new(
        platform(&base)
            .with_profile(directory.path())
            .with_pairing_store(store)
            .with_config(config),
    );
    let query = parse_callback_query(&json!({
        "callback_query": {
            "id": "cb1", "data": "ea:once:prompt1",
            "from": {"id": 42, "username": "ann"},
            "message": {"message_id": 5, "chat": {"id": 42, "type": "private"}}
        }
    }))
    .unwrap();
    assert!(telegram.callback_authorized(&query));
    let stranger = parse_callback_query(&json!({
        "callback_query": {
            "id": "cb2", "data": "ea:once:prompt1",
            "from": {"id": 99, "username": "mallory"},
            "message": {"message_id": 5, "chat": {"id": 99, "type": "private"}}
        }
    }))
    .unwrap();
    assert!(!telegram.callback_authorized(&stranger));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dm_topic_lanes_create_persist_reload_rename_and_force_replace() {
    let (fake, base) = server().await;
    let directory = tempfile::tempdir().unwrap();
    let mut config = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config.extra.insert(
        "dm_topics".into(),
        json!([{"chat_id": 42, "topics": [{"name": "Debug"}]}]),
    );
    let telegram = platform(&base)
        .with_profile(directory.path())
        .with_config(config.clone());
    assert_eq!(telegram.setup_dm_topics().await, vec!["777".to_owned()]);
    let create = fake.calls("createForumTopic");
    assert_eq!(create.len(), 1);
    assert_eq!(create[0]["chat_id"], json!(42));
    assert_eq!(create[0]["name"], json!("Debug"));
    let seed = fake.calls("sendMessage");
    assert_eq!(seed.len(), 1);
    assert_eq!(seed[0]["chat_id"], json!(42));
    assert_eq!(seed[0]["message_thread_id"], json!(777));
    assert_eq!(seed[0]["text"], json!("📌 Debug"));
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(dm_topics_path(directory.path())).unwrap())
            .unwrap();
    assert_eq!(stored[0]["topics"][0]["thread_id"], json!(777));
    assert_eq!(stored[0]["topics"][0]["name"], json!("Debug"));
    // Cached/persisted lane resolves without another API call.
    assert_eq!(
        telegram
            .ensure_dm_topic("42", "Debug", false)
            .await
            .as_deref(),
        Some("777")
    );
    assert_eq!(
        telegram.dm_topic_thread_id("42", "Debug").as_deref(),
        Some("777")
    );
    assert_eq!(fake.calls("createForumTopic").len(), 1);

    // A fresh platform over the same profile merges the persisted thread_id without creating.
    let reopened = platform(&base)
        .with_profile(directory.path())
        .with_config(config.clone());
    assert_eq!(reopened.setup_dm_topics().await, vec!["777".to_owned()]);
    assert_eq!(fake.calls("createForumTopic").len(), 1);

    assert!(reopened.rename_dm_topic("42", "777", "Renamed").await);
    let edit = fake.calls("editForumTopic");
    assert_eq!(edit.len(), 1);
    assert_eq!(edit[0]["chat_id"], json!(42));
    assert_eq!(edit[0]["message_thread_id"], json!(777));
    assert_eq!(edit[0]["name"], json!("Renamed"));
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(dm_topics_path(directory.path())).unwrap())
            .unwrap();
    assert_eq!(stored[0]["topics"][0]["name"], json!("Renamed"));
    assert_eq!(
        reopened
            .ensure_dm_topic("42", "Renamed", false)
            .await
            .as_deref(),
        Some("777")
    );

    // Force-create replaces the persisted thread id; duplicate/not-forum failures are swallowed.
    *fake.next_topic_id.lock().unwrap() = 888;
    assert_eq!(
        reopened
            .ensure_dm_topic("42", "Debug", true)
            .await
            .as_deref(),
        Some("888")
    );
    assert_eq!(fake.calls("createForumTopic").len(), 2);
    let stored: Value =
        serde_json::from_str(&std::fs::read_to_string(dm_topics_path(directory.path())).unwrap())
            .unwrap();
    let topics = stored[0]["topics"].as_array().unwrap();
    assert!(
        topics
            .iter()
            .any(|topic| topic["name"] == json!("Debug") && topic["thread_id"] == json!(888)),
        "{stored}"
    );
    assert!(
        topics
            .iter()
            .any(|topic| topic["name"] == json!("Renamed") && topic["thread_id"] == json!(777)),
        "{stored}"
    );

    fake.failures.lock().unwrap().push((
        "createForumTopic".to_owned(),
        json!({"ok": false, "error_code": 400, "description": "Bad Request: not a forum"}),
    ));
    assert_eq!(reopened.ensure_dm_topic("42", "Broken", false).await, None);
    assert_eq!(
        reopened
            .ensure_dm_topic("not-a-chat", "Broken", false)
            .await,
        None
    );
    assert_eq!(reopened.ensure_dm_topic("42", "   ", false).await, None);
    assert!(!reopened.rename_dm_topic("42", "bad", "Name").await);
}

#[test]
fn cli_command_catalog_projects_into_menu_and_inline_catalog() {
    let mut config = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config.extra.insert(
        "command_menu".into(),
        json!({"commands": [{"command": "help", "description": "Configured help"}]}),
    );
    let mut merged = menu::merge_menu_candidates(
        menu::menu_override(vec![
            ("help".to_owned(), "CLI help".to_owned()),
            ("plan".to_owned(), "CLI plan".to_owned()),
            ("model".to_owned(), "CLI model".to_owned()),
        ]),
        menu::configured_candidates(&config.extra),
    );
    assert_eq!(merged.len(), 3);
    assert_eq!(merged[0].name, "help");
    assert_eq!(merged[0].description, "Configured help");
    assert_eq!(merged[1].name, "plan");
    merged.push(menu::MenuCandidate {
        name: "dynamic_skill".to_owned(),
        description: "A skill".to_owned(),
        source: menu::MenuSource::Dynamic,
    });
    let (commands, hidden) = menu::build_menu_commands(
        &merged,
        &CommandMenuConfig {
            max_commands: 10,
            priority_mode: PriorityMode::Prepend,
            priority: vec!["dynamic_skill".to_owned()],
        },
    );
    let names: Vec<&str> = commands
        .iter()
        .map(|command| command.command.as_str())
        .collect();
    assert!(names.contains(&"help"), "{names:?}");
    assert!(names.contains(&"plan"), "{names:?}");
    assert!(names.contains(&"model"), "{names:?}");
    assert_eq!(hidden, 0);

    // Global registry projection round-trips and dedupes names.
    set_process_command_catalog(vec![
        ("/plan".to_owned(), " Plan ".to_owned()),
        ("plan".to_owned(), "duplicate".to_owned()),
        ("".to_owned(), "empty".to_owned()),
    ]);
    let catalog = process_command_catalog();
    assert_eq!(catalog, vec![("plan".to_owned(), "Plan".to_owned())]);
    set_process_command_catalog(Vec::<(String, String)>::new());
}

#[tokio::test]
async fn channel_prompts_resolve_for_dm_topics_and_inherit_parent_chat() {
    let (_fake, base) = server().await;
    let mut config = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config.extra.insert(
        "channel_prompts".into(),
        json!({
            "42": "DM prompt",
            "777": "Topic prompt",
        }),
    );
    let telegram = Arc::new(platform(&base).with_config(config));
    let (sender, mut receiver) = mpsc::channel(8);
    let mut albums = AlbumBuffer::new();
    assert!(
        telegram
            .dispatch_update(
                &json!({
                    "update_id": 1,
                    "message": {
                        "message_id": 1, "date": 1_700_000_000, "text": "plain dm",
                        "chat": {"id": 42, "type": "private"},
                        "from": {"id": 42, "is_bot": false, "username": "ann"},
                    }
                }),
                &mut albums,
                0,
                &sender
            )
            .await
    );
    let plain = receiver.recv().await.unwrap();
    assert_eq!(plain.channel_prompt.as_deref(), Some("DM prompt"));

    assert!(
        telegram
            .dispatch_update(
                &json!({
                    "update_id": 2,
                    "message": {
                        "message_id": 2, "date": 1_700_000_001, "text": "topic dm",
                        "message_thread_id": 777, "is_topic_message": true,
                        "chat": {"id": 42, "type": "private"},
                        "from": {"id": 42, "is_bot": false, "username": "ann"},
                    }
                }),
                &mut albums,
                0,
                &sender
            )
            .await
    );
    let topic = receiver.recv().await.unwrap();
    assert_eq!(topic.source.thread_id.as_deref(), Some("777"));
    assert_eq!(topic.channel_prompt.as_deref(), Some("Topic prompt"));

    assert!(
        telegram
            .dispatch_update(
                &json!({
                    "update_id": 3,
                    "message": {
                        "message_id": 3, "date": 1_700_000_002, "text": "inherited dm topic",
                        "message_thread_id": 888, "is_topic_message": true,
                        "chat": {"id": 42, "type": "private"},
                        "from": {"id": 42, "is_bot": false, "username": "ann"},
                    }
                }),
                &mut albums,
                0,
                &sender
            )
            .await
    );
    let inherited = receiver.recv().await.unwrap();
    assert_eq!(
        inherited.channel_prompt.as_deref(),
        Some("DM prompt"),
        "topic without its own entry inherits the parent chat prompt"
    );
}

#[tokio::test]
async fn live_config_refreshes_telegram_gates_and_channel_prompts() {
    let (fake, base) = server().await;
    let _ = &fake;
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.yaml");
    let write = |body: &str| std::fs::write(&config_path, body).unwrap();
    let initial_extra = BTreeMap::from([
        ("allowed_chats".to_owned(), json!(["-100"])),
        ("channel_prompts".to_owned(), json!({"-100": "Old mode"})),
    ]);
    write(
        "platforms:\n  telegram:\n    enabled: true\n    allowed_chats: ['-100']\n    channel_prompts:\n      '-100': 'Old mode'\n",
    );
    let telegram = Arc::new(
        platform(&base)
            .with_profile(directory.path())
            .with_config(PlatformConfig {
                enabled: true,
                extra: initial_extra,
                ..PlatformConfig::default()
            })
            .with_live_config_watch(),
    );
    let (sender, mut receiver) = mpsc::channel(8);
    let message = |id: i64, chat: i64, text: &str| {
        json!({
            "update_id": id,
            "message": {
                "message_id": id, "date": 1_700_000_000, "text": text,
                "chat": {"id": chat, "type": "group"},
                "from": {"id": 42, "is_bot": false, "username": "ann"},
            }
        })
    };
    let mut albums = AlbumBuffer::new();
    assert!(
        telegram
            .dispatch_update(&message(1, -100, "first"), &mut albums, 0, &sender)
            .await
    );
    let first = receiver.recv().await.unwrap();
    assert_eq!(first.channel_prompt.as_deref(), Some("Old mode"));

    // Edit config: only -200 is allowed now and carries a new prompt.
    write(
        "platforms:\n  telegram:\n    enabled: true\n    allowed_chats: ['-200']\n    channel_prompts:\n      '-200': 'New mode'\n",
    );
    // Disallowed chat is dropped; allowed chat is delivered with the refreshed prompt.
    assert!(
        telegram
            .dispatch_update(&message(2, -100, "dropped"), &mut albums, 0, &sender)
            .await
    );
    assert!(
        telegram
            .dispatch_update(&message(3, -200, "second"), &mut albums, 0, &sender)
            .await
    );
    let second = receiver.recv().await.unwrap();
    assert_eq!(second.text, "second");
    assert_eq!(second.channel_prompt.as_deref(), Some("New mode"));

    // Malformed edit keeps the last good gates and prompt.
    write("platforms:\n  telegram: [broken\n");
    assert!(
        telegram
            .dispatch_update(&message(4, -200, "third"), &mut albums, 0, &sender)
            .await
    );
    let third = receiver.recv().await.unwrap();
    assert_eq!(third.text, "third");
    assert_eq!(third.channel_prompt.as_deref(), Some("New mode"));

    // Removing the keys clears the old allowlist and prompt.
    write("platforms:\n  telegram:\n    enabled: true\n");
    assert!(
        telegram
            .dispatch_update(&message(5, -300, "fourth"), &mut albums, 0, &sender)
            .await
    );
    let fourth = receiver.recv().await.unwrap();
    assert_eq!(fourth.text, "fourth");
    assert_eq!(fourth.channel_prompt, None);
}

#[test]
fn live_config_refreshes_telegram_callback_authorization() {
    let directory = tempfile::tempdir().unwrap();
    let config_path = directory.path().join("config.yaml");
    let write = |body: &str| std::fs::write(&config_path, body).unwrap();
    write("platforms:\n  telegram:\n    enabled: true\n    allowed_users: ['42']\n");
    let initial_extra = BTreeMap::from([("allowed_users".to_owned(), json!(["42"]))]);
    let telegram = platform("http://127.0.0.1:1")
        .with_profile(directory.path())
        .with_config(PlatformConfig {
            enabled: true,
            extra: initial_extra,
            ..PlatformConfig::default()
        })
        .with_live_config_watch();
    let query = |id: &str, user: i64| {
        parse_callback_query(&json!({
            "callback_query": {
                "id": id, "data": "ea:once:p1",
                "from": {"id": user, "username": format!("u{user}")},
                "message": {"message_id": 5, "chat": {"id": user, "type": "private"}}
            }
        }))
        .unwrap()
    };
    assert!(telegram.callback_authorized(&query("q1", 42)));
    assert!(!telegram.callback_authorized(&query("q2", 99)));

    write("platforms:\n  telegram:\n    enabled: true\n    allowed_users: ['99']\n");
    assert!(!telegram.callback_authorized(&query("q3", 42)));
    assert!(telegram.callback_authorized(&query("q4", 99)));
}

#[tokio::test]
async fn model_picker_expensive_warning_requires_confirmation() {
    let (fake, base) = server().await;
    let warning: ModelWarningCallback = Arc::new(|_provider: String, model: String| {
        Box::pin(async move {
            (model.contains("pro")).then(|| ModelWarning {
                title: "Expensive Model Warning".to_owned(),
                message: format!("{model} costs a lot"),
            })
        }) as ModelWarningFuture
    });
    type ModelWarningFuture =
        std::pin::Pin<Box<dyn std::future::Future<Output = Option<ModelWarning>> + Send>>;
    let telegram = Arc::new(
        platform(&base)
            .with_allowed_users(["42".to_owned()])
            .with_model_warning(warning),
    );
    let calls = Arc::new(Mutex::new(Vec::new()));
    let callback = model_callback(calls.clone(), Ok("Switched to `pro`".to_owned()));
    let providers = vec![json!({
        "slug": "provider",
        "name": "Provider",
        "models": ["cheap", "pro"],
        "total_models": 2,
    })];
    let sent = telegram
        .send_model_picker(
            "42",
            &providers,
            "cheap",
            "provider",
            "sess-warn",
            Some(callback),
            Some(&json!({"user_id": "42"})),
        )
        .await;
    assert!(sent.success);
    assert!(
        telegram
            .handle_callback_query(&picker_click("q1", "42", "42", 900, "mp:provider"))
            .await
    );
    // Selecting the expensive model renders a confirmation card instead of switching.
    assert!(
        telegram
            .handle_callback_query(&picker_click("q2", "42", "42", 900, "mm:1"))
            .await
    );
    assert!(calls.lock().unwrap().is_empty());
    let answer = fake.calls("answerCallbackQuery").pop().unwrap();
    assert_eq!(answer["text"], json!("Confirm model selection"));
    let warning_edit = fake.calls("editMessageText").pop().unwrap();
    let warning_text = warning_edit["text"].as_str().unwrap();
    assert!(
        warning_text.contains("Expensive Model Warning"),
        "{warning_text}"
    );
    assert!(warning_text.contains("pro costs a lot"), "{warning_text}");
    let buttons = keyboard_buttons(&warning_edit);
    assert!(buttons.iter().any(|b| b["callback_data"] == json!("mc:1")));
    assert!(buttons.iter().any(|b| b["callback_data"] == json!("mb")));
    assert!(buttons.iter().any(|b| b["callback_data"] == json!("mx")));
    assert!(
        telegram
            .model_picker_state
            .lock()
            .unwrap()
            .contains_key("42")
    );

    // Confirming switches the model and consumes the picker.
    assert!(
        telegram
            .handle_callback_query(&picker_click("q3", "42", "42", 900, "mc:1"))
            .await
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[("42".to_owned(), "pro".to_owned(), "provider".to_owned())]
    );
    assert!(
        fake.calls("editMessageText").pop().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("Switched")
    );
    let decision = telegram.interaction_decisions().pop().unwrap();
    assert_eq!(decision["kind"], json!("model_picker"));
    assert_eq!(decision["model_id"], json!("pro"));
    assert_eq!(decision["success"], json!(true));
}

#[tokio::test]
async fn slash_confirm_callback_resolves_live_registry_and_sends_follow_up() {
    let (fake, base) = server().await;
    let telegram = Arc::new(platform(&base).with_allowed_users(["42".to_owned(), "99".to_owned()]));
    let registry = Arc::new(crate::slash_confirm::SlashConfirmRegistry::new());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = seen.clone();
    let handler: crate::slash_confirm::SlashConfirmHandler = Arc::new(move |choice| {
        let seen = seen_clone.clone();
        Box::pin(async move {
            seen.lock().unwrap().push(choice);
            Ok(Some("Reloaded MCP servers".to_owned()))
        })
    });
    registry.register("sess-2", "c1", "/reload mcp", handler, None);
    telegram.attach_slash_confirm_registry(registry.clone());
    let sent = telegram
        .send_slash_confirm("42", "Confirm", "Run /reload mcp?", "sess-2", "c1", None)
        .await;
    assert!(sent.success);
    let click = |id: &str, user: &str, data: &str| {
        json!({
            "update_id": 1,
            "callback_query": {
                "id": id,
                "from": {"id": user.parse::<i64>().unwrap(), "is_bot": false, "username": "owner"},
                "data": data,
                "message": {
                    "message_id": 900,
                    "text": "Confirm",
                    "chat": {"id": 42, "type": "private"},
                },
            }
        })
    };
    assert!(
        telegram
            .handle_callback_query(&click("q1", "42", "sc:once:c1"))
            .await
    );
    assert_eq!(*seen.lock().unwrap(), vec!["once".to_owned()]);
    assert!(registry.get_pending("sess-2").is_none());
    let follow_up = fake.calls("sendMessage").pop().unwrap();
    assert_eq!(follow_up["chat_id"], json!("42"));
    assert!(
        follow_up["text"]
            .as_str()
            .unwrap()
            .contains("Reloaded MCP servers"),
        "{follow_up}"
    );
    // Duplicate click is refused locally and never runs the handler twice.
    assert!(
        telegram
            .handle_callback_query(&click("q2", "42", "sc:always:c1"))
            .await
    );
    assert_eq!(seen.lock().unwrap().len(), 1);

    // Authority refusal leaves both the local prompt and pending registry entry unresolved.
    let mut authority = crate::approval::ApprovalAuthority {
        requester_id: "42".to_owned(),
        requester_name: "Ann".to_owned(),
        ..crate::approval::ApprovalAuthority::default()
    };
    authority.approvers = vec!["42".to_owned()];
    let seen_refusal = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = seen_refusal.clone();
    registry.register(
        "sess-3",
        "c2",
        "/reload mcp",
        Arc::new(move |choice| {
            let seen = seen_clone.clone();
            Box::pin(async move {
                seen.lock().unwrap().push(choice);
                Ok(Some("done".to_owned()))
            })
        }),
        Some(authority),
    );
    assert!(
        telegram
            .send_slash_confirm("42", "Confirm", "Run /reload mcp?", "sess-3", "c2", None)
            .await
            .success
    );
    assert!(
        telegram
            .handle_callback_query(&click("q3", "99", "sc:once:c2"))
            .await
    );
    let refusal = fake.calls("answerCallbackQuery").pop().unwrap();
    assert_eq!(refusal["show_alert"], json!(true));
    assert!(
        refusal["text"].as_str().unwrap().contains("Ann"),
        "{refusal}"
    );
    assert!(seen_refusal.lock().unwrap().is_empty());
    assert!(registry.get_pending("sess-3").is_some());
    assert!(
        telegram
            .handle_callback_query(&click("q4", "42", "sc:always:c2"))
            .await
    );
    assert_eq!(*seen_refusal.lock().unwrap(), vec!["always".to_owned()]);
    assert!(registry.get_pending("sess-3").is_none());
}
