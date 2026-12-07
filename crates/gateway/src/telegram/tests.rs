use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::routing::post;
use tokio::sync::mpsc;

use super::*;

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, Value)>>,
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
}

async fn api(
    State(fake): State<Arc<Fake>>,
    Path((bot, method)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Json<Value> {
    assert_eq!(bot, "botTEST:TOKEN");
    fake.calls
        .lock()
        .unwrap()
        .push((method.clone(), body.clone()));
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
        "sendMessage" => json!({"message_id": 900}),
        _ => json!(true),
    };
    Json(json!({"ok": true, "result": result}))
}

async fn server() -> (Arc<Fake>, String) {
    let fake = Arc::new(Fake::default());
    let app = axum::Router::new()
        .route("/{bot}/{method}", post(api))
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
