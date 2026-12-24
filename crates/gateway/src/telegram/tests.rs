use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::routing::{get, post};
use tokio::sync::mpsc;

use super::*;

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, Value)>>,
    raw: Mutex<Vec<(String, Vec<u8>)>>,
    updates: Mutex<Vec<Value>>,
    /// Canned failures for the next calls of a method.
    failures: Mutex<Vec<(String, Value)>>,
}

impl Fake {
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
        "getFile" => json!({
            "file_id": "file-1",
            "file_path": "photos/file_1.jpg",
            "file_size": 12
        }),
        "sendMessage" | "sendPhoto" | "sendDocument" | "sendAudio" | "sendVoice" | "sendVideo"
        | "sendSticker" => json!({"message_id": 900}),
        "editMessageText" => json!({"message_id": 900}),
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
    (
        [("content-type", "image/jpeg")],
        b"\x89PNG\r\n\x1a\nimg".to_vec(),
    )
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
