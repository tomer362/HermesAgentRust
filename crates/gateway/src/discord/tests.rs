use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::Utf8Bytes;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;

use super::*;

#[derive(Clone, Debug)]
struct RecordedCall {
    method: String,
    path: String,
    body: Value,
    authorized: bool,
}

#[derive(Default)]
struct FakeApi {
    calls: Mutex<Vec<RecordedCall>>,
    failures: Mutex<Vec<(String, u16, Value)>>,
    gateway_url: Mutex<Option<String>>,
}

impl FakeApi {
    fn calls(&self, method: &str, path_suffix: &str) -> Vec<RecordedCall> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.method == method && call.path.ends_with(path_suffix))
            .cloned()
            .collect()
    }

    fn fail(&self, key: &str, status: u16, body: Value) {
        self.failures
            .lock()
            .unwrap()
            .push((key.to_owned(), status, body));
    }
}

async fn api(
    State(fake): State<Arc<FakeApi>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri
        .path()
        .trim_start_matches("/api/v10/")
        .trim_start_matches('/')
        .to_owned();
    let authorized = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some("Bot TEST:TOKEN");
    let parsed: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    let method_text = method.as_str().to_owned();
    fake.calls.lock().unwrap().push(RecordedCall {
        method: method_text.clone(),
        path: path.clone(),
        body: parsed.clone(),
        authorized,
    });
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"message": "401: Unauthorized", "code": 0})),
        )
            .into_response();
    }
    let key = format!("{method_text} {path}");
    {
        let mut failures = fake.failures.lock().unwrap();
        if let Some(index) = failures
            .iter()
            .position(|(pattern, _, _)| key == *pattern || key.ends_with(pattern))
        {
            let (_, status, body) = failures.remove(index);
            return (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response();
        }
    }
    if method_text == "GET" && path == "users/@me" {
        return axum::Json(json!({
            "id": "1100", "username": "hermes_bot", "bot": true,
        }))
        .into_response();
    }
    if method_text == "GET" && path == "gateway/bot" {
        let url = fake.gateway_url.lock().unwrap().clone();
        return match url {
            Some(url) => axum::Json(json!({"url": url, "shards": 1})).into_response(),
            None => (
                StatusCode::NOT_FOUND,
                axum::Json(json!({"message": "404: Not Found", "code": 0})),
            )
                .into_response(),
        };
    }
    if method_text == "POST" && path.ends_with("/typing") {
        return StatusCode::NO_CONTENT.into_response();
    }
    if method_text == "POST" && path.ends_with("/messages") {
        let channel = path
            .strip_prefix("channels/")
            .and_then(|rest| rest.strip_suffix("/messages"))
            .unwrap_or("0");
        return axum::Json(json!({
            "id": "900",
            "channel_id": channel,
            "content": parsed.get("content").cloned().unwrap_or(Value::Null),
        }))
        .into_response();
    }
    if method_text == "GET" && path.starts_with("channels/") {
        let channel = path.strip_prefix("channels/").unwrap_or("0");
        return axum::Json(json!({
            "id": channel,
            "type": 0,
            "name": "general",
            "guild_id": "1200",
        }))
        .into_response();
    }
    (
        StatusCode::NOT_FOUND,
        axum::Json(json!({"message": "404: Not Found", "code": 0})),
    )
        .into_response()
}

async fn api_server() -> (Arc<FakeApi>, String) {
    let fake = Arc::new(FakeApi::default());
    let app = Router::new().fallback(api).with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (fake, format!("http://{address}/api/v10"))
}

#[derive(Clone, Debug)]
enum WsCommand {
    Dispatch(Value),
    Close(u16),
}

struct FakeWs {
    calls: Mutex<Vec<Value>>,
    commands: broadcast::Sender<WsCommand>,
    connections: AtomicUsize,
}

impl FakeWs {
    fn ops(&self, op: u64) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.get("op").and_then(Value::as_u64) == Some(op))
            .cloned()
            .collect()
    }
}

async fn handle_gateway(stream: tokio::net::TcpStream, fake: Arc<FakeWs>, url: String) {
    let Ok(ws) = accept_async(stream).await else {
        return;
    };
    let (mut sink, mut stream) = ws.split();
    let hello = json!({"op": 10, "d": {"heartbeat_interval": 10}, "s": null, "t": null});
    if sink.send(Message::text(hello.to_string())).await.is_err() {
        return;
    }
    let mut commands = fake.commands.subscribe();
    let mut sequence = 0_u64;
    let mut identified = false;
    loop {
        tokio::select! {
            frame = stream.next() => match frame {
                Some(Ok(Message::Text(text))) => {
                    let Ok(payload) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    match payload.get("op").and_then(Value::as_u64).unwrap_or(0) {
                        2 | 6 => {
                            let op = payload.get("op").and_then(Value::as_u64).unwrap_or(0);
                            fake.calls.lock().unwrap().push(payload);
                            sequence += 1;
                            identified = true;
                            let frame = if op == 2 {
                                json!({
                                    "op": 0, "t": "READY", "s": sequence,
                                    "d": {
                                        "user": {"id": "1100", "username": "hermes_bot"},
                                        "session_id": "sess-1",
                                        "resume_gateway_url": url,
                                    },
                                })
                            } else {
                                json!({"op": 0, "t": "RESUMED", "s": sequence, "d": {}})
                            };
                            if sink.send(Message::text(frame.to_string())).await.is_err() {
                                break;
                            }
                        }
                        1 => {
                            let ack = json!({"op": 11, "d": null, "s": null, "t": null});
                            if sink.send(Message::text(ack.to_string())).await.is_err() {
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                Some(Ok(Message::Close(_))) | None => break,
                Some(Ok(_)) => {}
                Some(Err(_)) => break,
            },
            command = commands.recv() => match command {
                Ok(WsCommand::Dispatch(payload)) => {
                    if !identified {
                        continue;
                    }
                    sequence += 1;
                    let frame = json!({
                        "op": 0, "t": "MESSAGE_CREATE", "s": sequence, "d": payload,
                    });
                    if sink.send(Message::text(frame.to_string())).await.is_err() {
                        break;
                    }
                }
                Ok(WsCommand::Close(code)) => {
                    let _ = sink
                        .send(Message::Close(Some(CloseFrame {
                            code: CloseCode::from(code),
                            reason: Utf8Bytes::from_static(""),
                        })))
                        .await;
                    break;
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => break,
            },
        }
    }
    let _ = sink.close().await;
}

async fn ws_server() -> (Arc<FakeWs>, String) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let url = format!("ws://{address}/gw");
    let (commands, _) = broadcast::channel(64);
    let fake = Arc::new(FakeWs {
        calls: Mutex::new(Vec::new()),
        commands,
        connections: AtomicUsize::new(0),
    });
    let server_fake = fake.clone();
    let server_url = url.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            server_fake.connections.fetch_add(1, Ordering::SeqCst);
            let fake = server_fake.clone();
            let url = server_url.clone();
            tokio::spawn(async move { handle_gateway(stream, fake, url).await });
        }
    });
    (fake, url)
}

fn enable() -> PlatformConfig {
    PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    }
}

fn platform(base: &str) -> DiscordPlatform {
    DiscordPlatform::new("TEST:TOKEN", Some(base)).unwrap()
}

fn platform_with_bot(base: &str) -> DiscordPlatform {
    let platform = platform(base);
    *platform.bot.lock().unwrap() = Some(BotInfo {
        id: "1100".into(),
        username: Some("hermes_bot".into()),
    });
    platform
}

#[test]
fn messages_normalize_dms_guilds_threads_and_replies() {
    let dm = message_event(&json!({
        "id": "10", "channel_id": "500", "content": "hello", "type": 0,
        "timestamp": "2024-01-01T00:00:00+00:00",
        "author": {"id": "200", "username": "ann", "global_name": "Ann Lee", "bot": false},
    }))
    .unwrap();
    assert_eq!(dm.text, "hello");
    assert_eq!(dm.message_id.as_deref(), Some("10"));
    assert_eq!(dm.source.chat_id, "500");
    assert_eq!(dm.source.chat_type, ChatType::Dm);
    assert_eq!(dm.source.chat_name.as_deref(), Some("ann"));
    assert_eq!(dm.source.user_id.as_deref(), Some("200"));
    assert_eq!(dm.source.user_name.as_deref(), Some("Ann Lee"));
    assert_eq!(dm.source.scope_id, None);
    assert!(dm.source.thread_id.is_none());
    assert!(!dm.source.is_bot);
    assert_eq!(dm.timestamp, Some(1_704_067_200.0));

    let guild = message_event(&json!({
        "id": "11", "channel_id": "600", "guild_id": "700", "content": "ping", "type": 19,
        "channel_name": "general", "guild_name": "Team",
        "message_reference": {"message_id": "9"},
        "referenced_message": {"content": "earlier"},
        "author": {"id": "201", "username": "bo", "bot": false},
        "member": {"nick": "Bo"},
    }))
    .unwrap();
    assert_eq!(guild.source.chat_type, ChatType::Group);
    assert_eq!(guild.source.scope_id.as_deref(), Some("700"));
    assert_eq!(guild.source.chat_name.as_deref(), Some("Team / #general"));
    assert_eq!(guild.source.user_name.as_deref(), Some("Bo"));
    assert_eq!(guild.reply_to_message_id.as_deref(), Some("9"));
    assert_eq!(guild.reply_to_text.as_deref(), Some("earlier"));

    let thread = message_event(&json!({
        "id": "12", "channel_id": "601", "guild_id": "700", "content": "in thread",
        "channel_type": 11, "parent_id": "600", "channel_name": "topic",
        "author": {"id": "201", "username": "bo"},
    }))
    .unwrap();
    assert_eq!(thread.source.chat_type, ChatType::Thread);
    assert_eq!(thread.source.chat_id, "601");
    assert_eq!(thread.source.thread_id.as_deref(), Some("601"));
    assert_eq!(thread.source.parent_chat_id.as_deref(), Some("600"));
    assert!(!thread.source.is_bot);

    let bot = message_event(&json!({
        "id": "13", "channel_id": "500", "content": "beep", "type": 0,
        "author": {"id": "999", "username": "otherbot", "bot": true},
    }))
    .unwrap();
    assert!(bot.source.is_bot);
    let webhook = message_event(&json!({
        "id": "14", "channel_id": "500", "content": "hook", "type": 0,
        "webhook_id": "1234",
        "author": {"id": "1234", "username": "hook"},
    }))
    .unwrap();
    assert!(webhook.source.is_bot);

    assert!(
        message_event(&json!({
            "id": "15", "channel_id": "500", "type": 0,
            "author": {"id": "1", "username": "x"},
        }))
        .is_none()
    );
    assert!(
        message_event(&json!({
            "id": "16", "channel_id": "500", "content": "system", "type": 7,
            "author": {"id": "1", "username": "x"},
        }))
        .is_none()
    );
}

#[test]
fn platform_filters_mentions_channels_bots_and_duplicates() {
    let platform = platform_with_bot("http://127.0.0.1:1");
    let guild_message = |id: &str, channel: &str, content: &str| {
        json!({
            "id": id, "channel_id": channel, "guild_id": "700", "content": content,
            "type": 0, "author": {"id": "200", "username": "ann", "bot": false},
        })
    };
    assert!(
        platform
            .event_from_payload(&guild_message("1", "600", "unmentioned"))
            .is_none()
    );
    let mentioned = platform
        .event_from_payload(&guild_message("2", "600", "<@1100> hello"))
        .unwrap();
    assert_eq!(mentioned.text, "hello");
    let nickname = platform
        .event_from_payload(&guild_message("3", "600", "<@!1100> /new"))
        .unwrap();
    assert_eq!(nickname.text, "/new");
    assert_eq!(nickname.message_type, MessageType::Command);
    assert!(
        platform
            .event_from_payload(&guild_message("4", "600", "<@1100>"))
            .is_none()
    );
    // Replayed dispatch ids are suppressed.
    assert!(
        platform
            .event_from_payload(&guild_message("2", "600", "<@1100> hello"))
            .is_none()
    );
    // DMs never need a mention.
    let dm = platform
        .event_from_payload(&json!({
            "id": "5", "channel_id": "501", "content": "hi", "type": 0,
            "author": {"id": "200", "username": "ann", "bot": false},
        }))
        .unwrap();
    assert_eq!(dm.source.chat_type, ChatType::Dm);
    assert_eq!(dm.text, "hi");
    // Automated authors are dropped (DISCORD_ALLOW_BOTS is not ported).
    assert!(
        platform
            .event_from_payload(&json!({
                "id": "6", "channel_id": "501", "content": "beep", "type": 0,
                "author": {"id": "999", "username": "bot", "bot": true},
            }))
            .is_none()
    );
    // Own messages are dropped.
    assert!(
        platform
            .event_from_payload(&json!({
                "id": "7", "channel_id": "501", "content": "self", "type": 0,
                "author": {"id": "1100", "username": "hermes_bot"},
            }))
            .is_none()
    );

    let mut extra = BTreeMap::new();
    extra.insert("require_mention".into(), json!(false));
    let open = platform_with_bot("http://127.0.0.1:1")
        .with_config(DiscordConfig::from_extra(&extra, &|_| None));
    assert!(
        open.event_from_payload(&guild_message("8", "600", "free"))
            .is_some()
    );

    let mut extra = BTreeMap::new();
    extra.insert("free_response_channels".into(), json!("600"));
    let free = platform_with_bot("http://127.0.0.1:1")
        .with_config(DiscordConfig::from_extra(&extra, &|_| None));
    assert!(
        free.event_from_payload(&guild_message("9", "600", "free"))
            .is_some()
    );
    assert!(
        free.event_from_payload(&guild_message("10", "601", "quiet"))
            .is_none()
    );

    let mut extra = BTreeMap::new();
    extra.insert("allowed_channels".into(), json!("601"));
    let allowed = platform_with_bot("http://127.0.0.1:1")
        .with_config(DiscordConfig::from_extra(&extra, &|_| None));
    assert!(
        allowed
            .event_from_payload(&guild_message("11", "600", "<@1100> nope"))
            .is_none()
    );
    assert!(
        allowed
            .event_from_payload(&guild_message("12", "601", "<@1100> yes"))
            .is_some()
    );

    let mut extra = BTreeMap::new();
    extra.insert("ignored_channels".into(), json!("600"));
    let ignored = platform_with_bot("http://127.0.0.1:1")
        .with_config(DiscordConfig::from_extra(&extra, &|_| None));
    assert!(
        ignored
            .event_from_payload(&guild_message("13", "600", "<@1100> nope"))
            .is_none()
    );
}

#[test]
fn attachments_media_and_mentions_are_normalized() {
    let event = message_event(&json!({
        "id": "20", "channel_id": "500", "content": "see", "type": 0,
        "author": {"id": "200", "username": "ann"},
        "attachments": [{
            "id": "1", "filename": "pic.png", "content_type": "image/png",
            "url": "https://cdn.example/pic.png",
        }],
    }))
    .unwrap();
    assert_eq!(event.message_type, MessageType::Photo);
    assert_eq!(event.media.len(), 1);
    assert_eq!(event.media[0].location, "https://cdn.example/pic.png");
    assert_eq!(event.media[0].file_name.as_deref(), Some("pic.png"));
    assert_eq!(event.media[0].mime_type.as_deref(), Some("image/png"));

    let platform = platform_with_bot("http://127.0.0.1:1");
    let stripped = platform
        .event_from_payload(&json!({
            "id": "21", "channel_id": "500", "content": "<@1100>  look ",
            "mentions": [{"id": "1100", "username": "hermes_bot"}],
            "author": {"id": "200", "username": "ann"},
        }))
        .unwrap();
    assert_eq!(stripped.text, "look");
}

#[test]
fn table_formatting_and_config_parsing_match_upstream() {
    let text = "Results:\n\n| Name | Score |\n|------|-------|\n| Alice | 95   |\n| Bob   | 80   |\n\nDone.";
    let formatted = format_message(text);
    assert!(formatted.contains("**Alice**"));
    assert!(formatted.contains("• Score: 95"));
    assert!(formatted.contains("**Bob**"));
    assert!(!formatted.contains("|---"));
    assert!(formatted.starts_with("Results:"));
    assert!(formatted.trim_end().ends_with("Done."));
    // Fenced tables are left alone.
    let fenced = "```\n| a | b |\n|---|---|\n| 1 | 2 |\n```";
    assert_eq!(format_message(fenced), fenced);

    let env: HashMap<&str, &str> = [
        ("DISCORD_REQUIRE_MENTION", "false"),
        ("DISCORD_FREE_RESPONSE_CHANNELS", "[\"10\",\"20\"]"),
        ("DISCORD_REPLY_TO_MODE", "off"),
        ("DISCORD_ALLOW_MENTION_EVERYONE", "yes"),
    ]
    .into_iter()
    .collect();
    let mut extra = BTreeMap::new();
    extra.insert("require_mention".into(), json!(true));
    extra.insert("reply_to_mode".into(), json!("all"));
    let config = DiscordConfig::from_extra(&extra, &|name| env.get(name).map(|v| (*v).to_owned()));
    assert!(!config.require_mention);
    assert_eq!(config.free_response_channels, vec!["10", "20"]);
    assert_eq!(config.reply_to_mode, ReplyToMode::Off);
    assert!(config.allowed_mentions.everyone);
    assert!(!config.allowed_mentions.roles);
    assert!(config.allowed_mentions.users);
    assert!(config.allowed_mentions.replied_user);
}

#[tokio::test]
async fn connect_uses_the_token_and_send_typing_chat_info_work_against_rest() {
    let (fake, base) = api_server().await;
    let (ws_fake, ws_url) = ws_server().await;
    *fake.gateway_url.lock().unwrap() = Some(ws_url.clone());
    let platform = Arc::new(platform(&base));

    assert!(platform.connect().await.unwrap());
    assert_eq!(
        platform.bot(),
        Some(BotInfo {
            id: "1100".into(),
            username: Some("hermes_bot".into()),
        })
    );
    assert!(fake.calls("GET", "users/@me")[0].authorized);
    assert_eq!(fake.calls("GET", "gateway/bot").len(), 1);

    let sent = platform.send("12345", "hello", Some("999"), None).await;
    assert!(sent.success);
    assert_eq!(sent.message_id.as_deref(), Some("900"));
    let calls = fake.calls("POST", "/messages");
    let body = &calls.last().unwrap().body;
    assert_eq!(body["content"], json!("hello"));
    assert_eq!(body["message_reference"]["message_id"], json!("999"));
    assert_eq!(
        body["message_reference"]["fail_if_not_exists"],
        json!(false)
    );
    assert_eq!(body["allowed_mentions"]["parse"], json!(["users"]));
    assert_eq!(body["allowed_mentions"]["replied_user"], json!(true));

    // metadata.thread_id wins over chat_id.
    assert!(
        platform
            .send(
                "12345",
                "in thread",
                None,
                Some(&json!({"thread_id": "777"}))
            )
            .await
            .success
    );
    let thread_call = fake.calls("POST", "/messages").pop().unwrap();
    assert_eq!(thread_call.path, "channels/777/messages");

    // reply_to_mode off suppresses the reply reference.
    let mut extra = BTreeMap::new();
    extra.insert("reply_to_mode".into(), json!("off"));
    let quiet = platform_with_bot(&base).with_config(DiscordConfig::from_extra(&extra, &|_| None));
    assert!(
        quiet
            .send("12345", "quiet", Some("999"), None)
            .await
            .success
    );
    let quiet_call = fake.calls("POST", "/messages").pop().unwrap();
    assert!(quiet_call.body.get("message_reference").is_none());

    // 429s are retried after retry_after; a rejected reply anchor is retried without it.
    fake.fail(
        "POST channels/12345/messages",
        429,
        json!({"message": "You are being rate limited.", "retry_after": 0}),
    );
    let before = fake.calls("POST", "/messages").len();
    let retried = platform.send("12345", "retry me", None, None).await;
    assert!(retried.success);
    assert_eq!(fake.calls("POST", "/messages").len(), before + 2);

    fake.fail(
        "POST channels/12345/messages",
        404,
        json!({"message": "Unknown Message", "code": 10008}),
    );
    let before = fake.calls("POST", "/messages").len();
    let anchored = platform
        .send("12345", "missing anchor", Some("404"), None)
        .await;
    assert!(anchored.success);
    let attempts = &fake.calls("POST", "/messages")[before..];
    assert_eq!(attempts.len(), 2);
    assert!(attempts[0].body.get("message_reference").is_some());
    assert!(attempts[1].body.get("message_reference").is_none());

    fake.fail(
        "POST channels/12345/messages",
        403,
        json!({"message": "Missing Access", "code": 50001}),
    );
    let blocked = platform.send("12345", "no access", None, None).await;
    assert!(!blocked.success);
    assert_eq!(blocked.error_kind, Some(SendErrorKind::Forbidden));
    assert!(!blocked.retryable);

    fake.fail(
        "POST channels/12345/messages",
        400,
        json!({
            "message": "Invalid Form Body", "code": 50035,
            "errors": {"content": {"_errors": [{"message": "Must be 2000 or fewer in length."}]}},
        }),
    );
    let too_long = platform.send("12345", "x", None, None).await;
    assert_eq!(too_long.error_kind, Some(SendErrorKind::TooLong));

    platform.send_typing("12345").await.unwrap();
    let typing = fake.calls("POST", "/typing").pop().unwrap();
    assert_eq!(typing.path, "channels/12345/typing");
    assert_eq!(typing.body, Value::Null);

    let info = platform.chat_info("12345").await;
    assert_eq!(info["name"], json!("#general"));
    assert_eq!(info["type"], json!("channel"));
    assert_eq!(info["guild_id"], json!("1200"));

    // Long direct sends are split to the 2000-character cap.
    let long = "word ".repeat(500);
    let before = fake.calls("POST", "/messages").len();
    let split = platform.send("12345", long.trim(), None, None).await;
    assert!(split.success);
    let chunks = &fake.calls("POST", "/messages")[before..];
    assert!(chunks.len() >= 2);
    assert!(
        chunks.iter().all(
            |call| call.body["content"].as_str().unwrap().chars().count() <= MAX_MESSAGE_LENGTH
        )
    );

    let cap = platform.capabilities();
    assert_eq!(cap.max_message_length, Some(MAX_MESSAGE_LENGTH));
    assert!(cap.supports_typing);
    assert!(cap.supports_threads);
    assert_eq!(cap.length_unit, LengthUnit::Chars);
    assert_eq!(ws_fake.connections.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn connect_rejects_a_bad_token_without_leaking_it() {
    let (fake, base) = api_server().await;
    fake.fail(
        "GET users/@me",
        401,
        json!({"message": "401: Unauthorized", "code": 0}),
    );
    let error = platform(&base).connect().await.unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("rejected the bot token"), "{text}");
    assert!(!text.contains("TEST:TOKEN"), "{text}");
}

async fn wait_for<F: Fn() -> bool>(condition: F) {
    for _ in 0..200 {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("condition was not met in time");
}

#[tokio::test]
async fn gateway_listens_dispatches_dedups_and_resumes_after_reconnect() {
    let (fake_ws, ws_url) = ws_server().await;
    let platform = Arc::new(
        platform("http://127.0.0.1:1")
            .with_gateway_url(&ws_url)
            .with_reconnect_backoff(Duration::from_millis(10), Duration::from_millis(50)),
    );
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(sender, shutdown).await })
    };
    wait_for(|| !fake_ws.ops(2).is_empty() && platform.bot().is_some()).await;
    let identify = fake_ws.ops(2).pop().unwrap();
    assert_eq!(identify["d"]["token"], json!("TEST:TOKEN"));
    assert_eq!(identify["d"]["intents"], json!(GATEWAY_INTENTS));
    assert_eq!(platform.bot().unwrap().id, "1100");

    let message = |id: &str, text: &str| {
        json!({
            "id": id, "channel_id": "500", "content": text, "type": 0,
            "author": {"id": "200", "username": "ann", "bot": false},
            "timestamp": "2024-01-01T00:00:00+00:00",
        })
    };
    fake_ws
        .commands
        .send(WsCommand::Dispatch(message("1", "hello")))
        .unwrap();
    let first = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.text, "hello");
    assert_eq!(first.message_id.as_deref(), Some("1"));
    assert_eq!(first.source.chat_type, ChatType::Dm);

    // The same message id replayed by the gateway is suppressed.
    fake_ws
        .commands
        .send(WsCommand::Dispatch(json!({
            "id": "1", "channel_id": "500", "content": "hello again", "type": 0,
            "author": {"id": "200", "username": "ann", "bot": false},
        })))
        .unwrap();
    fake_ws
        .commands
        .send(WsCommand::Dispatch(message("2", "second")))
        .unwrap();
    let second = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.text, "second");
    assert_eq!(second.message_id.as_deref(), Some("2"));

    // A gateway disconnect reconnects with RESUME carrying the session id and sequence.
    fake_ws.commands.send(WsCommand::Close(4000)).unwrap();
    wait_for(|| fake_ws.connections.load(Ordering::SeqCst) >= 2).await;
    wait_for(|| !fake_ws.ops(6).is_empty()).await;
    let resume = fake_ws.ops(6).pop().unwrap();
    assert_eq!(resume["d"]["token"], json!("TEST:TOKEN"));
    assert_eq!(resume["d"]["session_id"], json!("sess-1"));
    assert!(resume["d"]["seq"].as_u64().unwrap() >= 1);

    fake_ws
        .commands
        .send(WsCommand::Dispatch(message("3", "after reconnect")))
        .unwrap();
    let third = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(third.text, "after reconnect");

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), listener)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn a_bad_token_ws_close_is_fatal() {
    let fake = Arc::new(FakeWs {
        calls: Mutex::new(Vec::new()),
        commands: broadcast::channel(8).0,
        connections: AtomicUsize::new(0),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        if let Ok((stream, _)) = listener.accept().await
            && let Ok(ws) = accept_async(stream).await
        {
            let (mut sink, mut stream) = ws.split();
            let _ = sink
                .send(Message::text(
                    json!({"op": 10, "d": {"heartbeat_interval": 1000}}).to_string(),
                ))
                .await;
            let _ = stream.next().await;
            let _ = sink
                .send(Message::Close(Some(CloseFrame {
                    code: CloseCode::from(4004),
                    reason: Utf8Bytes::from_static("Authentication failed."),
                })))
                .await;
        }
    });
    let url = format!("ws://{address}/gw");
    let platform = platform("http://127.0.0.1:1")
        .with_gateway_url(&url)
        .with_reconnect_backoff(Duration::from_millis(10), Duration::from_millis(20));
    let (sender, _receiver) = mpsc::channel(8);
    let error = platform
        .listen(sender, CancellationToken::new())
        .await
        .unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("rejected the bot token"), "{text}");
    assert!(!text.contains("TEST:TOKEN"), "{text}");
    assert_eq!(fake.connections.load(Ordering::SeqCst), 0);
}

#[test]
fn registry_settings_and_authz_wire_discord() {
    let registry = crate::registry::PlatformRegistry::with_builtin();
    let entry = registry.get("discord").unwrap();
    assert_eq!(entry.authz, authz_names());
    assert_eq!(entry.required_env, vec!["DISCORD_BOT_TOKEN"]);
    assert!(DiscordPlatform::new("  ", None).is_err());

    let mut config = enable();
    config.extra.insert("token".into(), json!("TEST:TOKEN"));
    let adapter = registry.create_adapter("discord", &config).unwrap();
    assert_eq!(adapter.id(), PlatformId::new("discord"));

    // Serving selects discord from its platform block or DISCORD_BOT_TOKEN.
    let settings = crate::settings::GatewaySettings::from_config(
        &json!({
            "discord": {"require_mention": false, "free_response_channels": "10,20"},
            "platforms": {"discord": {"token": "T"}},
        }),
        &|_| None,
    );
    let discord = settings.platform("discord").unwrap();
    assert_eq!(discord.extra["require_mention"], json!(false));
    assert_eq!(discord.extra["free_response_channels"], json!("10,20"));
    let selected = crate::serve::messaging_platforms(&registry, &settings, &|name| {
        (name == "DISCORD_BOT_TOKEN").then(|| "T".to_owned())
    });
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].0.id().as_str(), "discord");
    let required = vec!["DISCORD_BOT_TOKEN".to_owned()];
    assert!(crate::serve::platform_enabled(None, &required, &|name| {
        (name == "DISCORD_BOT_TOKEN").then(|| "T".to_owned())
    },));

    // Generic authz + pairing apply to discord sources with its env names.
    let env: HashMap<&str, &str> = [("DISCORD_ALLOWED_USERS", "1")].into_iter().collect();
    let env = |name: &str| env.get(name).map(|value| (*value).to_owned());
    let names = authz_names();
    let mut source = SessionSource::new(PlatformId::new("discord"), "500");
    source.user_id = Some("1".into());
    assert!(crate::authz::is_authorized(&source, &names, None, &env));
    source.user_id = Some("2".into());
    assert!(!crate::authz::is_authorized(&source, &names, None, &env));

    let dir = tempfile::tempdir().unwrap();
    let store = crate::pairing::PairingStore::open(dir.path(), None).unwrap();
    let code = store.generate_code("discord", "2", "ann").unwrap().unwrap();
    store.approve_code("discord", &code).unwrap().unwrap();
    assert!(crate::authz::is_authorized(
        &source,
        &names,
        Some(&store),
        &env
    ));
    assert_eq!(
        crate::authz::unauthorized_dm_behavior(
            &crate::settings::GatewaySettings::default(),
            "discord",
            &names,
            &env,
        ),
        crate::settings::DmBehavior::Ignore
    );
}
