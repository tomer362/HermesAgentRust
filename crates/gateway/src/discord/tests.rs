use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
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
    raw: Vec<u8>,
}

#[derive(Default)]
struct FakeApi {
    calls: Mutex<Vec<RecordedCall>>,
    failures: Mutex<Vec<(String, u16, Value)>>,
    gateway_url: Mutex<Option<String>>,
    commands: Mutex<Vec<Value>>,
    next_command: AtomicUsize,
    guild_members: Mutex<Vec<Value>>,
    history: Mutex<HashMap<String, Vec<Value>>>,
    archived_threads: Mutex<HashMap<String, Vec<Value>>>,
    private_archived_threads: Mutex<HashMap<String, Vec<Value>>>,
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
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let multipart = content_type.starts_with("multipart/form-data");
    let parsed: Value = if body.is_empty() || multipart {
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
        raw: body.to_vec(),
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
    if method_text == "GET" && path == "users/@me/guilds" {
        return axum::Json(json!([{"id": "1200", "name": "Team"}])).into_response();
    }
    if method_text == "GET" && path.starts_with("guilds/") && path.ends_with("/members") {
        let members = fake.guild_members.lock().unwrap().clone();
        return axum::Json(Value::Array(members)).into_response();
    }
    if method_text == "GET" && path.starts_with("channels/") && path.contains("/threads/archived/")
    {
        let channel = path
            .strip_prefix("channels/")
            .and_then(|rest| rest.split('/').next())
            .unwrap_or("0");
        let threads = if path.ends_with("/threads/archived/private") {
            fake.private_archived_threads
                .lock()
                .unwrap()
                .get(channel)
                .cloned()
                .unwrap_or_default()
        } else {
            fake.archived_threads
                .lock()
                .unwrap()
                .get(channel)
                .cloned()
                .unwrap_or_default()
        };
        return axum::Json(json!({"threads": threads, "members": [], "has_more": false}))
            .into_response();
    }
    if method_text == "GET" && path.starts_with("channels/") && path.contains("/messages") {
        let channel = path
            .strip_prefix("channels/")
            .and_then(|rest| rest.split('/').next())
            .unwrap_or("0");
        let query = uri.query().unwrap_or("");
        let params: HashMap<&str, &str> = query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .collect();
        let id_num = |message: &Value| -> u64 {
            message
                .get("id")
                .and_then(|id| match id {
                    Value::String(text) => text.parse().ok(),
                    Value::Number(number) => number.as_u64(),
                    _ => None,
                })
                .unwrap_or(0)
        };
        let mut messages = fake
            .history
            .lock()
            .unwrap()
            .get(channel)
            .cloned()
            .unwrap_or_default();
        if let Some(after) = params
            .get("after")
            .and_then(|value| value.parse::<u64>().ok())
        {
            messages.retain(|message| id_num(message) > after);
        }
        if let Some(before) = params
            .get("before")
            .and_then(|value| value.parse::<u64>().ok())
        {
            messages.retain(|message| id_num(message) < before);
        }
        messages.sort_by_key(|message| std::cmp::Reverse(id_num(message)));
        if let Some(limit) = params
            .get("limit")
            .and_then(|value| value.parse::<usize>().ok())
        {
            messages.truncate(limit);
        }
        return axum::Json(Value::Array(messages)).into_response();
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
    if path.starts_with("applications/1100/commands") {
        if method_text == "GET" && path == "applications/1100/commands" {
            let commands = fake.commands.lock().unwrap().clone();
            return axum::Json(Value::Array(commands)).into_response();
        }
        if method_text == "POST" && path == "applications/1100/commands" {
            let n = fake.next_command.fetch_add(1, Ordering::SeqCst) + 1;
            let mut stored = parsed.clone();
            if let Some(object) = stored.as_object_mut() {
                object.insert("id".to_owned(), json!(format!("cmd{n}")));
            }
            fake.commands.lock().unwrap().push(stored.clone());
            return axum::Json(stored).into_response();
        }
        if path.starts_with("applications/1100/commands/") {
            let id = path.rsplit('/').next().unwrap_or("cmd").to_owned();
            if method_text == "DELETE" {
                fake.commands.lock().unwrap().retain(|command| {
                    command.get("id").and_then(Value::as_str) != Some(id.as_str())
                });
                return StatusCode::NO_CONTENT.into_response();
            }
            if method_text == "PATCH" {
                let mut stored = parsed.clone();
                if let Some(object) = stored.as_object_mut() {
                    object.insert("id".to_owned(), json!(id));
                }
                let mut commands = fake.commands.lock().unwrap();
                if let Some(slot) = commands
                    .iter_mut()
                    .find(|command| command.get("id").and_then(Value::as_str) == Some(id.as_str()))
                {
                    *slot = stored.clone();
                } else {
                    commands.push(stored.clone());
                }
                return axum::Json(stored).into_response();
            }
        }
    }
    if method_text == "POST" && path.starts_with("channels/") && path.ends_with("/threads") {
        let parts: Vec<&str> = path.split('/').collect();
        if parts.len() == 3 {
            let forum = parts[1];
            if multipart {
                return axum::Json(json!({
                    "id": "forum-thread-1",
                    "parent_id": forum,
                    "message": {
                        "id": "starter-1",
                        "channel_id": forum,
                        "attachments": [{"id": "att1", "filename": "file.png"}],
                    },
                }))
                .into_response();
            }
            return axum::Json(json!({
                "id": "forum-thread-1",
                "parent_id": forum,
                "message": {
                    "id": "starter-1",
                    "channel_id": forum,
                    "content": parsed.pointer("/message/content").cloned().unwrap_or(Value::Null),
                },
            }))
            .into_response();
        }
        let channel = parts.get(1).copied().unwrap_or("0");
        let message = parts.get(3).copied().unwrap_or("0");
        return axum::Json(json!({
            "id": "thread-900",
            "parent_id": channel,
            "name": parsed.get("name").cloned().unwrap_or(json!("thread")),
            "message_id": message,
        }))
        .into_response();
    }
    if method_text == "PATCH" && path.starts_with("channels/") && !path.contains("/messages/") {
        let thread = path.strip_prefix("channels/").unwrap_or("0");
        return axum::Json(json!({
            "id": thread,
            "name": parsed.get("name").cloned().unwrap_or(json!("thread")),
        }))
        .into_response();
    }
    if method_text == "GET" && path.starts_with("files/") {
        return (
            StatusCode::OK,
            [("content-type", "image/png")],
            b"\x89PNG\r\n\x1a\npngbytes".to_vec(),
        )
            .into_response();
    }
    if method_text == "POST" && path.ends_with("/messages") {
        let channel = path
            .strip_prefix("channels/")
            .and_then(|rest| rest.strip_suffix("/messages"))
            .unwrap_or("0");
        if multipart {
            return axum::Json(json!({
                "id": "901",
                "channel_id": channel,
                "attachments": [{"id": "att1", "filename": "upload.png"}],
            }))
            .into_response();
        }
        return axum::Json(json!({
            "id": "900",
            "channel_id": channel,
            "content": parsed.get("content").cloned().unwrap_or(Value::Null),
        }))
        .into_response();
    }
    if method_text == "PATCH" && path.starts_with("channels/") && path.contains("/messages/") {
        let message_id = path.rsplit('/').next().unwrap_or("900");
        return axum::Json(json!({
            "id": message_id,
            "content": parsed.get("content").cloned().unwrap_or(Value::Null),
        }))
        .into_response();
    }
    if (method_text == "PUT" || method_text == "DELETE") && path.contains("/reactions/") {
        return StatusCode::NO_CONTENT.into_response();
    }
    if method_text == "DELETE" && path.starts_with("channels/") && path.contains("/messages/") {
        return StatusCode::NO_CONTENT.into_response();
    }
    if method_text == "PATCH"
        && path.starts_with("webhooks/")
        && path.ends_with("/messages/@original")
    {
        return axum::Json(json!({
            "id": "original",
            "content": parsed.get("content").cloned().unwrap_or(Value::Null),
            "components": parsed.get("components").cloned().unwrap_or(json!([])),
        }))
        .into_response();
    }
    if method_text == "POST" && path.starts_with("interactions/") && path.ends_with("/callback") {
        return axum::Json(json!({})).into_response();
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
    ignore_heartbeats: AtomicBool,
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
                        1 if !fake.ignore_heartbeats.load(Ordering::SeqCst) => {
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
        ignore_heartbeats: AtomicBool::new(false),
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

fn unique_lock_dir() -> std::path::PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let serial = NEXT.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "hermes-discord-lock-test-{}-{serial}",
        std::process::id()
    ))
}

fn platform(base: &str) -> DiscordPlatform {
    DiscordPlatform::new("TEST:TOKEN", Some(base))
        .unwrap()
        .with_lock_dir(unique_lock_dir())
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
fn live_config_watcher_refreshes_discord_gates_and_channel_prompts() {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.yaml");
    let write = |body: &str| std::fs::write(&config_path, body).unwrap();
    let initial_extra = BTreeMap::from([
        ("allowed_channels".to_owned(), json!(["600", "900"])),
        (
            "channel_prompts".to_owned(),
            json!({"600": "Research mode", "700": "Root prompt"}),
        ),
        ("allowed_users".to_owned(), json!(["alice", "42"])),
        ("allowed_roles".to_owned(), json!(["2"])),
        ("allow_bots".to_owned(), json!("none")),
    ]);
    write(
        "platforms:\n  discord:\n    enabled: true\n    allowed_channels: ['600', '900']\n    channel_prompts:\n      '600': 'Research mode'\n      '700': 'Root prompt'\n    allowed_users: ['alice', '42']\n    allowed_roles: ['2']\n    allow_bots: none\n",
    );
    let platform = platform_with_bot("http://127.0.0.1:1")
        .with_config(DiscordConfig::from_extra(&initial_extra, &|_| None))
        .with_platform_extra(initial_extra)
        .with_profile(dir.path())
        .with_live_config_watch()
        .with_allowed_users(["111".to_owned(), "42".to_owned()]);
    platform
        .username_to_id
        .lock()
        .unwrap()
        .insert("alice".to_owned(), "111".to_owned());
    let message = |id: &str, channel: &str, content: &str| {
        json!({
            "id": id, "channel_id": channel, "guild_id": "700", "content": content,
            "type": 0, "author": {"id": "200", "username": "ann", "bot": false},
        })
    };
    let first = platform
        .event_from_payload(&message("m1", "600", "<@1100> hello"))
        .unwrap();
    assert_eq!(first.channel_prompt.as_deref(), Some("Research mode"));
    // Thread messages inherit the parent channel prompt when the thread has no entry.
    let thread = platform
        .event_from_payload(&json!({
            "id": "t1", "channel_id": "900", "guild_id": "700", "content": "<@1100> thread",
            "type": 0, "channel_type": 11, "parent_id": "700", "channel_name": "topic",
            "author": {"id": "200", "username": "ann", "bot": false},
        }))
        .unwrap();
    assert_eq!(thread.channel_prompt.as_deref(), Some("Root prompt"));

    // Edit config: new allowed channel/prompt, free-response (no mention), open bots, and a new
    // allowlist. The next event picks all of this up without a reconnect.
    write(
        "platforms:\n  discord:\n    enabled: true\n    require_mention: false\n    allowed_channels: ['601']\n    channel_prompts:\n      '601': 'New mode'\n    allowed_users: ['bob']\n    allowed_roles: ['9']\n    allow_bots: all\n",
    );
    assert!(
        platform
            .event_from_payload(&message("m2", "600", "<@1100> old channel"))
            .is_none()
    );
    let updated = platform
        .event_from_payload(&message("m3", "601", "free without mention"))
        .unwrap();
    assert_eq!(updated.text, "free without mention");
    assert_eq!(updated.channel_prompt.as_deref(), Some("New mode"));
    let bot_message = platform
        .event_from_payload(&json!({
            "id": "m4", "channel_id": "601", "guild_id": "700", "content": "bot loop",
            "type": 0, "author": {"id": "999", "username": "other-bot", "bot": true},
        }))
        .unwrap();
    assert_eq!(bot_message.channel_prompt.as_deref(), Some("New mode"));
    let users = platform.allowed_users_snapshot();
    assert_eq!(users, HashSet::from(["bob".to_owned()]));
    assert_eq!(
        *platform.configured_allowed_users.lock().unwrap(),
        HashSet::from(["bob".to_owned()])
    );
    assert_eq!(
        *platform.allowed_roles.lock().unwrap(),
        HashSet::from(["9".to_owned()])
    );

    // A malformed edit keeps the last good gates; the next valid edit applies.
    write("platforms: [not valid yaml\n");
    let kept = platform
        .event_from_payload(&message("m5", "601", "still works"))
        .unwrap();
    assert_eq!(kept.channel_prompt.as_deref(), Some("New mode"));
    write(
        "platforms:\n  discord:\n    enabled: true\n    require_mention: false\n    allowed_channels: ['602']\n    channel_prompts:\n      '602': 'Third mode'\n    allowed_users: ['7']\n    allowed_roles: ['3']\n",
    );
    let third = platform
        .event_from_payload(&message("m6", "602", "recovered"))
        .unwrap();
    assert_eq!(third.channel_prompt.as_deref(), Some("Third mode"));
    assert!(
        platform
            .event_from_payload(&message("m7", "601", "old channel again"))
            .is_none()
    );
    assert_eq!(
        platform.allowed_users_snapshot(),
        HashSet::from(["7".to_owned()])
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
        ignore_heartbeats: AtomicBool::new(false),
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

// ----- Extended feature coverage: authz, drafts/edits, reactions, media, interactions -----

#[test]
fn component_and_slash_authorization_helpers_match_upstream_rules() {
    let user = json!({"user": {"id": "11111"}, "guild_id": "1", "channel_id": "555"});
    let allow_all = |name: &str| (name == "DISCORD_ALLOW_ALL_USERS").then(|| "true".to_owned());
    assert!(component_check_auth(
        &user,
        &HashSet::new(),
        &HashSet::new(),
        false,
        &allow_all,
        None,
    ));
    let user_snapshot: HashSet<String> = ["11111".to_owned()].into_iter().collect();
    assert!(component_check_auth(
        &user,
        &user_snapshot,
        &HashSet::new(),
        false,
        &|_| None,
        None,
    ));
    assert!(!component_check_auth(
        &user,
        &user_snapshot,
        &HashSet::new(),
        false,
        &|_| None,
        Some(&|_| Some(false)),
    ));
    // Role allowlist: member roles match, missing role data fails closed.
    let member = json!({
        "member": {"user": {"id": "99999"}, "roles": ["42"]},
        "guild_id": "1", "channel_id": "555",
    });
    let roles: HashSet<String> = ["42".to_owned()].into_iter().collect();
    assert!(component_check_auth(
        &member,
        &HashSet::new(),
        &roles,
        false,
        &|_| None,
        None,
    ));
    let no_roles = json!({
        "user": {"id": "99999"}, "guild_id": "1", "channel_id": "555",
    });
    assert!(!component_check_auth(
        &no_roles,
        &HashSet::new(),
        &roles,
        false,
        &|_| None,
        None,
    ));
    // Pairing-approved user passes without allowlists.
    assert!(component_check_auth(
        &user,
        &HashSet::new(),
        &HashSet::new(),
        true,
        &|_| None,
        None,
    ));

    // Slash: channel allow/ignore beat user allowlists; missing user fails closed.
    let allowed_channels: HashSet<String> = ["555".to_owned()].into_iter().collect();
    let ignored: HashSet<String> = HashSet::new();
    assert!(
        slash_authorization(
            &user,
            &user_snapshot,
            &HashSet::new(),
            &allowed_channels,
            &ignored,
            false,
            &|_| None,
            None,
        )
        .is_ok()
    );
    let other_channel = json!({
        "user": {"id": "11111"}, "guild_id": "1", "channel_id": "777",
    });
    assert_eq!(
        slash_authorization(
            &other_channel,
            &user_snapshot,
            &HashSet::new(),
            &allowed_channels,
            &ignored,
            false,
            &|_| None,
            None,
        )
        .unwrap_err(),
        "channel not in DISCORD_ALLOWED_CHANNELS"
    );
    let ignored_channels: HashSet<String> = ["555".to_owned()].into_iter().collect();
    assert_eq!(
        slash_authorization(
            &user,
            &user_snapshot,
            &HashSet::new(),
            &HashSet::new(),
            &ignored_channels,
            false,
            &|_| None,
            None,
        )
        .unwrap_err(),
        "channel in DISCORD_IGNORED_CHANNELS"
    );
    let missing_user = json!({"guild_id": "1", "channel_id": "555"});
    assert!(
        slash_authorization(
            &missing_user,
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            &HashSet::new(),
            false,
            &allow_all,
            None,
        )
        .is_err()
    );
}

#[tokio::test]
async fn streaming_drafts_edit_in_place_seal_final_and_split_overflow_edits() {
    let (fake, base) = api_server().await;
    let platform = platform_with_bot(&base);
    let posts_before = fake.calls("POST", "/messages").len();
    let first = platform.send_draft("500", 1, "Hello", None).await;
    assert!(first.success);
    assert_eq!(first.message_id.as_deref(), Some("900"));
    let posts_after_first = fake.calls("POST", "/messages").len();
    assert_eq!(posts_after_first, posts_before + 1);

    let second = platform.send_draft("500", 1, "Hello world", None).await;
    assert!(second.success);
    let patches = fake.calls("PATCH", "/messages/900");
    assert_eq!(patches.last().unwrap().body["content"], "Hello world");
    // Final send commits into the draft message instead of posting a duplicate.
    let final_result = platform.send("500", "Hello world, done", None, None).await;
    assert!(final_result.success);
    assert_eq!(final_result.message_id.as_deref(), Some("900"));
    assert_eq!(fake.calls("POST", "/messages").len(), posts_after_first);
    assert_eq!(
        fake.calls("PATCH", "/messages/900").last().unwrap().body["content"],
        "Hello world, done"
    );

    // Overflow final edit edits chunk 1 and posts continuations.
    let long = "word ".repeat(700);
    let before_patches = fake.calls("PATCH", "/messages/900").len();
    let before_posts = fake.calls("POST", "/messages").len();
    let split = platform.edit_message("500", "900", long.trim()).await;
    assert!(split.success, "{:?}", split.error);
    assert!(!split.continuation_message_ids.is_empty());
    assert_eq!(
        fake.calls("PATCH", "/messages/900").len(),
        before_patches + 1
    );
    assert!(fake.calls("POST", "/messages").len() > before_posts);
    let patched = fake.calls("PATCH", "/messages/900").last().unwrap().body["content"]
        .as_str()
        .unwrap()
        .chars()
        .count();
    assert!(patched <= MAX_MESSAGE_LENGTH);

    // Streaming previews truncate at the cap and deduplicate saturated repeats.
    let huge = "z".repeat(MAX_MESSAGE_LENGTH + 500);
    let draft = platform.send_draft("501", 2, &huge, None).await;
    assert!(draft.success);
    let draft_id = draft.message_id.unwrap();
    let before = fake.calls("PATCH", &format!("/messages/{draft_id}")).len();
    let huge2 = "z".repeat(MAX_MESSAGE_LENGTH + 800);
    assert!(platform.send_draft("501", 2, &huge2, None).await.success);
    let after = fake.calls("PATCH", &format!("/messages/{draft_id}")).len();
    assert!(after >= before);
    // Second identical saturated preview is a no-op.
    let before = after;
    assert!(platform.send_draft("501", 2, &huge2, None).await.success);
    assert_eq!(
        fake.calls("PATCH", &format!("/messages/{draft_id}")).len(),
        before
    );
}

#[tokio::test]
async fn reactions_processing_lifecycle_and_disabled_flag() {
    let (fake, base) = api_server().await;
    let platform = platform_with_bot(&base);
    assert!(platform.react("500", "42", "🔥").await.success);
    let call = fake
        .calls("PUT", "/reactions/%F0%9F%94%A5/@me")
        .pop()
        .unwrap();
    assert_eq!(
        call.path,
        "channels/500/messages/42/reactions/%F0%9F%94%A5/@me"
    );
    assert!(platform.remove_reaction("500", "42", "🔥").await.success);
    assert_eq!(fake.calls("DELETE", "/reactions/%F0%9F%94%A5/@me").len(), 1);

    assert!(platform.processing_started("500", "42").await);
    assert!(platform.processing_completed("500", "42", true).await);
    assert!(platform.processing_completed("500", "42", false).await);
    assert_eq!(fake.calls("PUT", "/reactions/%F0%9F%91%80/@me").len(), 1);
    assert_eq!(fake.calls("DELETE", "/reactions/%F0%9F%91%80/@me").len(), 2);
    assert_eq!(fake.calls("PUT", "/reactions/%E2%9C%85/@me").len(), 1);
    assert_eq!(fake.calls("PUT", "/reactions/%E2%9D%8C/@me").len(), 1);

    let disabled = platform_with_bot(&base).with_config(DiscordConfig::from_extra(
        &BTreeMap::from([("reactions".to_owned(), json!(false))]),
        &|_| None,
    ));
    let before = fake.calls("PUT", "/reactions/").len();
    let result = disabled.react("500", "42", "🔥").await;
    assert!(!result.success);
    assert_eq!(fake.calls("PUT", "/reactions/").len(), before);
}

#[tokio::test]
async fn media_upload_enforces_policy_and_inbound_cache_blocks_ssrf() {
    let (fake, base) = api_server().await;
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path();
    let secret = profile.join(".env");
    std::fs::write(&secret, "KEY=value").unwrap();
    let platform = platform_with_bot(&base)
        .with_profile(profile)
        .with_media_policy(MediaPolicy::from_config("", profile));
    let before = fake.calls("POST", "/messages").len();
    let blocked = platform
        .send_media(
            "500",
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
    assert_eq!(fake.calls("POST", "/messages").len(), before);

    let cache = profile.join("cache/images");
    std::fs::create_dir_all(&cache).unwrap();
    let image = cache.join("ok.png");
    std::fs::write(&image, b"png-upload-bytes").unwrap();
    let uploaded = platform
        .send_media(
            "500",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: image.to_string_lossy().into_owned(),
                mime_type: Some("image/png".into()),
                file_name: Some("ok.png".into()),
            },
            Some("caption"),
        )
        .await;
    assert!(uploaded.success, "{:?}", uploaded.error);
    assert_eq!(uploaded.message_id.as_deref(), Some("901"));
    let multipart = fake.calls("POST", "/messages").pop().unwrap();
    assert!(multipart.authorized);
    assert!(
        multipart
            .raw
            .windows(16)
            .any(|window| window == b"png-upload-bytes")
    );

    // Inbound download caches into the trusted media cache with the bearer token.
    let mut event = MessageEvent::text(
        SessionSource::new(PlatformId::new("discord"), "500"),
        "look",
    );
    event.media.push(MediaAttachment {
        kind: MessageType::Photo,
        location: format!("{base}/files/pic.png"),
        mime_type: Some("image/png".into()),
        file_name: Some("pic.png".into()),
    });
    let loopback = platform_with_bot(&base)
        .with_profile(profile)
        .with_allow_private_urls(true);
    loopback.cache_event_media(&mut event).await;
    let cached = std::path::Path::new(&event.media[0].location);
    assert!(cached.is_file(), "{}", cached.display());
    assert!(cached.starts_with(profile.join("cache").join("images")));
    assert_eq!(std::fs::read(cached).unwrap(), b"\x89PNG\r\n\x1a\npngbytes");

    // Default strict policy blocks metadata/loopback URLs before network.
    let mut denied = MessageEvent::text(
        SessionSource::new(PlatformId::new("discord"), "500"),
        "look",
    );
    denied.media.push(MediaAttachment {
        kind: MessageType::Photo,
        location: "http://169.254.169.254/latest/meta-data/".into(),
        mime_type: None,
        file_name: None,
    });
    platform.cache_event_media(&mut denied).await;
    assert!(denied.text.contains("[Discord attachment notice]"));
    assert_eq!(
        denied.media[0].location,
        "http://169.254.169.254/latest/meta-data/"
    );
}

#[tokio::test]
async fn interaction_envelopes_authorize_slash_and_components_record_decisions() {
    let (fake, base) = api_server().await;
    let platform = Arc::new(platform_with_bot(&base).with_allowed_users(["42".to_owned()]));
    let (sender, mut receiver) = mpsc::channel(8);

    let command = json!({
        "id": "i1", "type": 2, "token": "tok1",
        "data": {"name": "status", "options": [{"type": 3, "name": "verbose", "value": "yes"}]},
        "channel_id": "500", "guild_id": "700",
        "channel": {"id": "500", "name": "general", "type": 0},
        "member": {"user": {"id": "42", "username": "owner"}, "roles": []},
    });
    assert!(platform.handle_interaction(&command, &sender).await);
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "/status yes");
    assert_eq!(event.message_type, MessageType::Command);
    assert_eq!(event.source.chat_id, "500");
    assert_eq!(event.source.user_id.as_deref(), Some("42"));
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(5));

    // Unauthorized slash: ephemeral denial callback, no event.
    let mut denied_command = command.clone();
    denied_command["id"] = json!("i2");
    denied_command["member"]["user"]["id"] = json!("99");
    assert!(platform.handle_interaction(&denied_command, &sender).await);
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(4));
    assert_eq!(callback.body["data"]["flags"], json!(64));
    assert!(receiver.try_recv().is_err());

    // Approval card + authorized button click.
    let approval = platform
        .send_exec_approval("500", "rm -rf /tmp/x", "sess-1", Some("dangerous"))
        .await;
    assert!(approval.success);
    let approval_msg = approval.message_id.unwrap();
    let posted = fake.calls("POST", "/messages").pop().unwrap();
    assert!(
        posted.body["content"]
            .as_str()
            .unwrap()
            .contains("rm -rf /tmp/x")
    );
    let buttons = posted.body["components"][0]["components"]
        .as_array()
        .unwrap();
    assert_eq!(buttons.len(), 4);
    assert_eq!(buttons[0]["custom_id"], "hermes_approve_once");

    let click = json!({
        "id": "i3", "type": 3, "token": "tok3",
        "data": {"custom_id": "hermes_approve_once"},
        "channel_id": "500", "guild_id": "700",
        "member": {"user": {"id": "42", "username": "owner"}, "roles": []},
        "message": {"id": approval_msg, "content": "Approval required"},
    });
    assert!(platform.handle_interaction(&click, &sender).await);
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(7));
    assert!(
        callback.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Approved once")
    );
    assert_eq!(callback.body["data"]["components"], json!([]));
    let decisions = platform.interaction_decisions();
    assert_eq!(decisions.len(), 1);
    assert_eq!(decisions[0]["choice"], "once");
    assert_eq!(decisions[0]["session_key"], "sess-1");

    // Double click and unauthorized click are refused without new decisions.
    assert!(platform.handle_interaction(&click, &sender).await);
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(4));
    let mut stranger = click.clone();
    stranger["id"] = json!("i4");
    stranger["data"]["custom_id"] = json!("hermes_deny");
    stranger["member"]["user"]["id"] = json!("99");
    assert!(platform.handle_interaction(&stranger, &sender).await);
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(4));
    assert!(
        callback.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("not authorized")
    );
    assert_eq!(platform.interaction_decisions().len(), 1);

    // Clarify card and choice click resolves a live gateway clarify entry.
    let clarify_registry = Arc::new(crate::clarify::ClarifyRegistry::new());
    clarify_registry.register(
        "cid1",
        "sess-2",
        "Which environment?",
        Some(vec!["staging".to_owned(), "production".to_owned()]),
        false,
        None,
    );
    platform.attach_clarify_registry(clarify_registry.clone());
    let clarify_waiter = {
        let registry = clarify_registry.clone();
        tokio::spawn(async move {
            registry
                .wait_for_response("cid1", Some(Duration::from_secs(2)), None)
                .await
        })
    };
    let clarify = platform
        .send_clarify(
            "500",
            "Which environment?",
            &["staging".to_owned(), "production".to_owned()],
            "cid1",
            "sess-2",
            None,
        )
        .await;
    assert!(clarify.success);
    let clarify_msg = clarify.message_id.unwrap();
    let posted = fake.calls("POST", "/messages").pop().unwrap();
    let choice = posted.body["components"][0]["components"][0]["custom_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(choice, "hermes_clarify_choice_0");
    let clarify_click = json!({
        "id": "i5", "type": 3, "token": "tok5",
        "data": {"custom_id": choice},
        "channel_id": "500", "guild_id": "700",
        "member": {"user": {"id": "42"}, "roles": []},
        "message": {"id": clarify_msg},
    });
    assert!(platform.handle_interaction(&clarify_click, &sender).await);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), clarify_waiter)
            .await
            .unwrap()
            .unwrap()
            .as_deref(),
        Some("staging")
    );
    assert!(clarify_registry.get_pending("cid1").is_none());
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(7));
    let decisions = platform.interaction_decisions();
    assert_eq!(decisions.len(), 2);
    assert_eq!(decisions[1]["kind"], "clarify");
    assert_eq!(decisions[1]["clarify_id"], "cid1");

    // Thread participation bypasses require_mention until thread_require_mention is enabled.
    let thread_message = |id: &str| {
        json!({
            "id": id, "channel_id": "601", "guild_id": "700", "parent_id": "600",
            "channel_type": 11, "content": "follow up", "type": 0,
            "author": {"id": "200", "username": "ann"},
        })
    };
    assert!(platform.event_from_payload(&thread_message("t1")).is_none());
    assert!(
        platform
            .send(
                "601",
                "thread reply",
                None,
                Some(&json!({"thread_id": "601"}))
            )
            .await
            .success
    );
    assert!(platform.event_from_payload(&thread_message("t2")).is_some());
    let strict_threads = platform_with_bot(&base).with_config(DiscordConfig::from_extra(
        &BTreeMap::from([("thread_require_mention".to_owned(), json!(true))]),
        &|_| None,
    ));
    assert!(
        strict_threads
            .send(
                "601",
                "thread reply",
                None,
                Some(&json!({"thread_id": "601"}))
            )
            .await
            .success
    );
    assert!(
        strict_threads
            .event_from_payload(&thread_message("t3"))
            .is_none()
    );
}

#[tokio::test]
async fn shared_approval_buttons_authorize_resolve_and_retire_card() {
    let (fake, base) = api_server().await;
    let platform =
        Arc::new(platform_with_bot(&base).with_allowed_users(["42".to_owned(), "7".to_owned()]));
    let (sender, _receiver) = mpsc::channel(8);
    let registry = Arc::new(crate::approval::ApprovalRegistry::default());
    platform.attach_approval_registry(registry.clone());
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
    let approval = platform.send_approval_card("500", &card, None).await;
    assert!(approval.success);
    let message_id = approval.message_id.unwrap();
    let posted = fake.calls("POST", "/messages").pop().unwrap();
    let buttons = posted.body["components"][0]["components"]
        .as_array()
        .unwrap();
    let custom_id = buttons[0]["custom_id"].as_str().unwrap().to_owned();
    let click = |id: &str, user: &str, username: &str| {
        json!({
            "id": id, "type": 3, "token": id,
            "data": {"custom_id": custom_id},
            "channel_id": "500", "guild_id": "700",
            "member": {"user": {"id": user, "username": username}, "roles": []},
            "message": {"id": message_id, "content": "Approval required"},
        })
    };
    // Allowed member but not the requester: refused without resolving.
    assert!(
        platform
            .handle_interaction(&click("i1", "7", "bob"), &sender)
            .await
    );
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(4));
    assert_eq!(
        callback.body["data"]["content"],
        json!("Only Owner can answer this approval.")
    );
    assert!(registry.get_pending(&request_id).is_some());
    assert!(platform.interaction_decisions().is_empty());

    assert!(
        platform
            .handle_interaction(&click("i2", "42", "owner"), &sender)
            .await
    );
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(7));
    assert!(
        callback.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Approved once")
    );
    assert_eq!(callback.body["data"]["components"], json!([]));
    assert!(registry.get_pending(&request_id).is_none());
    assert_eq!(
        platform.interaction_decisions()[0]["session_key"],
        json!("sess-shared")
    );

    // Timeout/cancel retirement PATCHes the original card without components.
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
    let second_message = platform
        .send_approval_card("500", &card, None)
        .await
        .message_id
        .unwrap();
    registry.settle_timeout(&second);
    platform
        .retire_approval_card(&second, crate::approval::APPROVAL_CANCELLED_NOTICE)
        .await;
    let patches: Vec<_> = fake
        .calls("PATCH", &format!("/messages/{second_message}"))
        .into_iter()
        .collect();
    assert_eq!(patches.len(), 1);
    assert_eq!(patches[0].body["components"], json!([]));
    assert!(
        patches[0].body["content"]
            .as_str()
            .unwrap()
            .contains(crate::approval::APPROVAL_CANCELLED_NOTICE)
    );
}

#[test]
fn allow_bots_modes_gate_bot_authors_and_register_authz_env() {
    let names = authz_names();
    assert_eq!(names.allow_bots_env.as_deref(), Some("DISCORD_ALLOW_BOTS"));
    let mut extra = std::collections::BTreeMap::new();
    extra.insert("allow_bots".into(), json!("mentions"));
    let parsed = DiscordConfig::from_extra(&extra, &|_| None);
    assert_eq!(parsed.allow_bots, AllowBots::Mentions);
    let env = |name: &str| (name == "DISCORD_ALLOW_BOTS").then(|| "all".to_owned());
    assert_eq!(
        DiscordConfig::from_extra(&std::collections::BTreeMap::new(), &env).allow_bots,
        AllowBots::All
    );

    let base = "http://127.0.0.1:1";
    let bot_message = |content: &str| {
        json!({
            "id": "77", "channel_id": "500", "content": content, "type": 0,
            "author": {"id": "300", "username": "peer", "bot": true},
            "timestamp": "2024-01-01T00:00:00+00:00",
        })
    };
    let config = |mode: &str| {
        let mut extra = std::collections::BTreeMap::new();
        extra.insert("allow_bots".into(), json!(mode));
        extra.insert("require_mention".into(), json!(false));
        DiscordConfig::from_extra(&extra, &|_| None)
    };
    let default = platform_with_bot(base);
    assert!(default.event_from_payload(&bot_message("hello")).is_none());

    let mentions = platform_with_bot(base).with_config(config("mentions"));
    assert!(mentions.event_from_payload(&bot_message("hello")).is_none());
    let mut payload = bot_message("<@1100> hello");
    payload["id"] = json!("78");
    let event = mentions.event_from_payload(&payload).unwrap();
    assert_eq!(event.text, "hello");
    assert!(event.source.is_bot);

    let all = platform_with_bot(base).with_config(config("all"));
    let event = all.event_from_payload(&bot_message("hello")).unwrap();
    assert_eq!(event.text, "hello");
    assert!(event.source.is_bot);
}

#[tokio::test]
async fn auto_thread_creation_uses_mention_message_and_supports_rename() {
    let (fake, base) = api_server().await;
    let mut extra = std::collections::BTreeMap::new();
    extra.insert("auto_thread".into(), json!(true));
    extra.insert("require_mention".into(), json!(false));
    let platform =
        platform_with_bot(&base).with_config(DiscordConfig::from_extra(&extra, &|_| None));
    assert_eq!(
        DiscordPlatform::derive_thread_name("  <@1100> <@&9> help **with**   <#5> thread  "),
        "help **with** thread"
    );
    assert_eq!(DiscordPlatform::derive_thread_name(""), "New thread");
    assert_eq!(
        DiscordPlatform::derive_thread_name(&"x".repeat(100))
            .chars()
            .count(),
        80
    );

    let message = json!({
        "id": "77", "channel_id": "500", "content": "<@1100> investigate flaky test", "type": 0,
        "author": {"id": "200", "username": "ann", "bot": false},
        "guild_id": "1200", "timestamp": "2024-01-01T00:00:00+00:00",
    });
    let mut event = platform.event_from_payload(&message).unwrap();
    assert_eq!(event.source.chat_type, ChatType::Group);
    platform.maybe_auto_thread(&message, &mut event).await;
    assert_eq!(event.source.chat_type, ChatType::Thread);
    assert_eq!(event.source.chat_id, "thread-900");
    assert_eq!(event.source.thread_id.as_deref(), Some("thread-900"));
    assert_eq!(event.source.parent_chat_id.as_deref(), Some("500"));
    let create = fake.calls("POST", "/threads").pop().unwrap();
    assert_eq!(create.path, "channels/500/messages/77/threads");
    assert_eq!(create.body["name"], json!("investigate flaky test"));
    assert_eq!(create.body["auto_archive_duration"], json!(1440));

    let renamed = platform
        .rename_thread("thread-900", "Launch planning")
        .await;
    assert!(renamed.success);
    let patch = fake.calls("PATCH", "channels/thread-900").pop().unwrap();
    assert_eq!(patch.body["name"], json!("Launch planning"));
}

#[tokio::test]
async fn no_thread_channels_and_free_response_auto_thread_gate_auto_threading() {
    let env = |name: &str| match name {
        "DISCORD_NO_THREAD_CHANNELS" => Some("900,901".to_owned()),
        "DISCORD_FREE_RESPONSE_AUTO_THREAD" => Some("true".to_owned()),
        _ => None,
    };
    let parsed = DiscordConfig::from_extra(&BTreeMap::new(), &env);
    assert_eq!(parsed.no_thread_channels, vec!["900", "901"]);
    assert!(parsed.free_response_auto_thread);
    let extra = BTreeMap::from([
        ("no_thread_channels".to_owned(), json!("500")),
        ("free_response_channels".to_owned(), json!(["501", "502"])),
        ("auto_thread".to_owned(), json!(true)),
    ]);
    let config = DiscordConfig::from_extra(&extra, &|_| None);
    assert_eq!(config.no_thread_channels, vec!["500"]);
    assert!(!config.free_response_auto_thread);

    let (fake, base) = api_server().await;
    let platform = platform_with_bot(&base).with_config(config);
    let mention = "<@1100> investigate";
    let message = |id: &str, channel: &str| {
        json!({
            "id": id, "channel_id": channel, "content": mention, "type": 0,
            "author": {"id": "200", "username": "ann", "bot": false},
            "guild_id": "1200", "timestamp": "2024-01-01T00:00:00+00:00",
        })
    };

    // A no-thread channel keeps the inline group reply.
    let no_thread = message("80", "500");
    let mut event = platform.event_from_payload(&no_thread).unwrap();
    platform.maybe_auto_thread(&no_thread, &mut event).await;
    assert_eq!(event.source.chat_type, ChatType::Group);
    assert!(fake.calls("POST", "/threads").is_empty());

    // Free-response channels do not auto-thread unless opted in.
    let free = message("81", "501");
    let mut event = platform.event_from_payload(&free).unwrap();
    platform.maybe_auto_thread(&free, &mut event).await;
    assert_eq!(event.source.chat_type, ChatType::Group);
    assert!(fake.calls("POST", "/threads").is_empty());

    // Other channels still auto-thread.
    let inline = message("82", "503");
    let mut event = platform.event_from_payload(&inline).unwrap();
    platform.maybe_auto_thread(&inline, &mut event).await;
    assert_eq!(event.source.chat_type, ChatType::Thread);
    assert_eq!(fake.calls("POST", "/threads").len(), 1);

    // Opting free-response channels in lets them auto-thread too.
    let mut opted = extra.clone();
    opted.insert("free_response_auto_thread".into(), json!(true));
    let platform =
        platform_with_bot(&base).with_config(DiscordConfig::from_extra(&opted, &|_| None));
    let free = message("83", "502");
    let mut event = platform.event_from_payload(&free).unwrap();
    platform.maybe_auto_thread(&free, &mut event).await;
    assert_eq!(event.source.chat_type, ChatType::Thread);
}

#[tokio::test]
async fn command_registry_sync_mutates_only_changed_commands() {
    let (fake, base) = api_server().await;
    let platform = platform_with_bot(&base);
    fake.commands.lock().unwrap().extend([
        json!({"id": "1", "type": 1, "name": "obsolete", "description": "old"}),
        json!({"id": "2", "type": 1, "name": "same", "description": "unchanged"}),
        json!({"id": "3", "type": 1, "name": "edit", "description": "old"}),
    ]);
    let desired = vec![
        json!({"type": 1, "name": "same", "description": "unchanged"}),
        json!({"type": 1, "name": "edit", "description": "new"}),
        json!({"type": 1, "name": "fresh", "description": "brand new"}),
    ];
    let summary = platform.sync_slash_commands(&desired).await.unwrap();
    assert_eq!(summary.deleted, 1);
    assert_eq!(summary.unchanged, 1);
    assert_eq!(summary.updated, 1);
    assert_eq!(summary.created, 1);
    assert_eq!(summary.recreated, 0);
    assert_eq!(summary.total, 3);
    let recorded = fake.calls.lock().unwrap().clone();
    let mutation_positions: Vec<(usize, &str, String)> = recorded
        .iter()
        .enumerate()
        .filter(|(_, call)| {
            call.path.starts_with("applications/1100/commands")
                && !(call.method == "GET" && call.path == "applications/1100/commands")
        })
        .map(|(index, call)| (index, call.method.as_str(), call.path.clone()))
        .collect();
    assert_eq!(mutation_positions[0].1, "DELETE", "{mutation_positions:?}");
    assert_eq!(mutation_positions[0].2, "applications/1100/commands/1");
    assert!(
        mutation_positions
            .iter()
            .any(|(_, method, path)| *method == "PATCH" && path == "applications/1100/commands/3")
    );
    assert!(
        mutation_positions
            .iter()
            .any(|(_, method, path)| *method == "POST" && path == "applications/1100/commands")
    );
    let commands = fake.commands.lock().unwrap().clone();
    assert_eq!(commands.len(), 3);
    assert!(
        commands
            .iter()
            .all(|command| command["name"] != json!("obsolete"))
    );
}

// ----- Extension depth: recovery ledger, forum posting, liveness, debounce, usernames -----

fn current_snowflake(offset_ms: i64) -> String {
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + offset_ms;
    let delta = (ms - 1_420_070_400_000).max(0) as u64;
    (delta << 22).to_string()
}

fn recent_timestamp() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
}

#[test]
fn config_parses_liveness_backfill_history_and_debounce_knobs() {
    let extra = BTreeMap::from([
        (
            "missed_message_backfill".to_owned(),
            json!({
                "enabled": true,
                "channels": ["111"],
                "window_seconds": 60,
                "limit": 5,
                "max_dispatches": 2,
                "max_attempts": 4,
            }),
        ),
        ("history_backfill".to_owned(), json!(false)),
        ("history_backfill_limit".to_owned(), json!(7)),
        (
            "websocket_liveness_interval_seconds".to_owned(),
            json!("15s"),
        ),
        (
            "websocket_liveness_failure_threshold".to_owned(),
            json!(2.5),
        ),
        ("websocket_max_latency_seconds".to_owned(), json!(0)),
        ("text_batch_delay_seconds".to_owned(), json!(0)),
        ("text_batch_split_delay_seconds".to_owned(), json!("1.5")),
    ]);
    let parsed = DiscordConfig::from_extra(&extra, &|_| None);
    assert!(parsed.missed_backfill.enabled);
    assert_eq!(
        parsed.missed_backfill.channels,
        Some(vec!["111".to_owned()])
    );
    assert_eq!(parsed.missed_backfill.window_seconds, 60.0);
    assert_eq!(parsed.missed_backfill.limit, 5);
    assert_eq!(parsed.missed_backfill.max_dispatches, 2);
    assert_eq!(parsed.missed_backfill.max_attempts, 4);
    assert!(!parsed.history_backfill);
    assert_eq!(parsed.history_backfill_limit, 7);
    // Unusable liveness values disable that knob instead of silently keeping a default.
    assert_eq!(parsed.liveness.interval_seconds, 0.0);
    assert_eq!(parsed.liveness.failure_threshold, 0);
    assert_eq!(parsed.liveness.max_latency_seconds, 0.0);
    assert_eq!(parsed.liveness.heartbeat_ack_max_age_seconds, 60.0);
    assert_eq!(parsed.text_batch_delay_seconds, 0.0);
    assert_eq!(parsed.text_batch_split_delay_seconds, 1.5);

    // Explicit empty nested channels list disables scanning; a blank string falls back to env.
    let explicit = BTreeMap::from([(
        "missed_message_backfill".to_owned(),
        json!({"enabled": true, "channels": []}),
    )]);
    assert_eq!(
        MissedBackfillConfig::from_extra(&explicit, &|_| None).channels,
        Some(Vec::new())
    );
    let blank = BTreeMap::from([(
        "missed_message_backfill".to_owned(),
        json!({"enabled": true, "channels": ""}),
    )]);
    let env =
        |name: &str| (name == "DISCORD_MISSED_MESSAGE_BACKFILL_CHANNELS").then(|| "555".to_owned());
    assert_eq!(
        MissedBackfillConfig::from_extra(&blank, &env).channels,
        Some(vec!["555".to_owned()])
    );
    // Liveness env fallbacks and config precedence (config extra wins over env).
    let env = |name: &str| match name {
        "HERMES_DISCORD_LIVENESS_INTERVAL_SECONDS" => Some("9".to_owned()),
        "DISCORD_HISTORY_BACKFILL" => Some("false".to_owned()),
        _ => None,
    };
    let env_parsed = DiscordConfig::from_extra(&BTreeMap::new(), &env);
    assert_eq!(env_parsed.liveness.interval_seconds, 9.0);
    assert!(!env_parsed.history_backfill);
    let extra_override =
        BTreeMap::from([("websocket_liveness_interval_seconds".to_owned(), json!(3))]);
    assert_eq!(
        DiscordConfig::from_extra(&extra_override, &env)
            .liveness
            .interval_seconds,
        3.0
    );
}

#[test]
fn bot_tag_debounce_admits_unmentioned_continuations_with_injected_clock() {
    let extra = BTreeMap::from([
        ("allow_bots".to_owned(), json!("mentions")),
        ("require_mention".to_owned(), json!(true)),
    ]);
    let platform = platform_with_bot("http://127.0.0.1:1")
        .with_config(DiscordConfig::from_extra(&extra, &|_| None));
    let now = std::time::Instant::now();
    let bot_message = |id: &str, content: &str| {
        json!({
            "id": id, "channel_id": "500", "guild_id": "700", "content": content,
            "type": 0, "author": {"id": "300", "username": "peer", "bot": true},
            "timestamp": "2024-01-01T00:00:00+00:00",
        })
    };
    let tagged = platform
        .event_from_payload_inner(&bot_message("1", "<@1100> handoff"), now, true)
        .unwrap();
    assert_eq!(tagged.text, "handoff");
    let continuation = platform
        .event_from_payload_inner(
            &bot_message("2", "first continuation chunk"),
            now + Duration::from_millis(1500),
            true,
        )
        .expect("unmentioned continuation inside the tag window is admitted");
    assert_eq!(continuation.text, "first continuation chunk");
    // A chunk after the re-armed window (2s after the continuation at +1.5s) is dropped.
    assert!(
        platform
            .event_from_payload_inner(
                &bot_message("3", "too late"),
                now + Duration::from_millis(1500) + Duration::from_secs(3),
                true,
            )
            .is_none()
    );
    // Human messages and non-mention bot messages still obey the normal mention gate.
    let human = json!({
        "id": "4", "channel_id": "500", "guild_id": "700", "content": "hello",
        "type": 0, "author": {"id": "200", "username": "ann", "bot": false},
    });
    assert!(
        platform
            .event_from_payload_inner(&human, now, true)
            .is_none()
    );
    assert!(
        platform
            .event_from_payload_inner(
                &bot_message("5", "unrelated bot post"),
                now + Duration::from_millis(10),
                true,
            )
            .is_none()
    );
}

#[tokio::test]
async fn username_allowlist_resolves_only_account_usernames() {
    let (fake, base) = api_server().await;
    fake.guild_members.lock().unwrap().extend([
        json!({"user": {"id": "111", "username": "Alice", "global_name": "Mallory", "bot": false}, "nick": "Mallory"}),
        json!({"user": {"id": "222", "username": "mallory", "global_name": "alice", "bot": false}, "nick": "alice"}),
    ]);
    let platform = platform_with_bot(&base).with_allowed_users([
        "alice".to_owned(),
        "*".to_owned(),
        "999".to_owned(),
    ]);
    let resolved = platform.resolve_allowed_usernames().await;
    assert_eq!(resolved.len(), 2);
    let snapshot = platform.allowed_users_snapshot();
    assert!(snapshot.contains("111"));
    assert!(snapshot.contains("*"));
    assert!(snapshot.contains("999"));
    assert!(!snapshot.contains("222"));
    assert!(!snapshot.contains("alice"));
    assert_eq!(
        platform
            .username_to_id_snapshot()
            .get("alice")
            .map(String::as_str),
        Some("111")
    );
    let members = fake.calls("GET", "/members");
    assert_eq!(members.len(), 1);
    assert!(members[0].path.contains("guilds/1200/members"));

    // A member who copies the allowlisted name into a nickname/global name is not resolved.
    let impostor_only = platform_with_bot(&base).with_allowed_users(["alice".to_owned()]);
    fake.guild_members.lock().unwrap().clear();
    fake.guild_members.lock().unwrap().push(json!({
        "user": {"id": "333", "username": "mallory", "global_name": "alice"},
        "nick": "alice",
    }));
    assert!(impostor_only.resolve_allowed_usernames().await.is_empty());
    assert!(impostor_only.allowed_users_snapshot().is_empty());
}

#[tokio::test]
async fn forum_channels_create_thread_posts_with_followups_and_files() {
    let (fake, base) = api_server().await;
    let platform = platform_with_bot(&base);
    platform.cache_channel(
        &json!({"id": "900", "type": 15, "name": "reports", "guild_id": "1200"}),
        Some("1200"),
        Some("Team"),
    );
    assert!(platform.is_forum_channel("900"));

    let long = format!("Nightly report\n{}", "chunk ".repeat(500));
    let sent = platform.send("900", &long, None, None).await;
    assert!(sent.success, "{:?}", sent.error);
    assert_eq!(sent.message_id.as_deref(), Some("starter-1"));
    assert!(!sent.continuation_message_ids.is_empty());
    let thread_posts = fake.calls("POST", "/threads");
    assert_eq!(thread_posts.len(), 1);
    assert_eq!(thread_posts[0].path, "channels/900/threads");
    assert_eq!(thread_posts[0].body["name"], json!("Nightly report"));
    assert_eq!(thread_posts[0].body["type"], json!(11));
    let starter = thread_posts[0].body["message"]["content"].as_str().unwrap();
    assert!(starter.starts_with("Nightly report"));
    let followups = fake.calls("POST", "/messages");
    assert!(!followups.is_empty());
    assert!(
        followups
            .iter()
            .all(|call| call.path == "channels/forum-thread-1/messages")
    );

    // A file-bearing media send creates a multipart forum thread whose starter carries the file.
    let temp = tempfile::tempdir().unwrap();
    let image = temp.path().join("chart.png");
    std::fs::write(&image, b"\x89PNG\r\n\x1a\nfilebytes").unwrap();
    let uploaded = platform
        .send_media_with(
            "900",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: image.to_string_lossy().into_owned(),
                mime_type: Some("image/png".into()),
                file_name: Some("chart.png".into()),
            },
            Some("Chart"),
            None,
            None,
        )
        .await;
    assert!(uploaded.success, "{:?}", uploaded.error);
    assert_eq!(uploaded.message_id.as_deref(), Some("starter-1"));
    let thread_posts = fake.calls("POST", "/threads");
    assert_eq!(thread_posts.len(), 2);
    assert!(
        thread_posts[1]
            .raw
            .windows(b"payload_json".len())
            .any(|window| window == b"payload_json")
    );
    assert!(
        thread_posts[1]
            .raw
            .windows(b"chart.png".len())
            .any(|window| window == b"chart.png")
    );
}

#[tokio::test]
async fn missed_message_backfill_dispatches_through_ledger_once_and_skips_answered() {
    let (fake, base) = api_server().await;
    let profile = tempfile::tempdir().unwrap();
    let extra = BTreeMap::from([
        (
            "missed_message_backfill".to_owned(),
            json!({
                "enabled": true,
                "channels": ["123"],
                "window_seconds": 3600,
                "limit": 10,
                "max_dispatches": 10,
                "max_attempts": 3,
            }),
        ),
        ("require_mention".to_owned(), json!(true)),
    ]);
    let config = DiscordConfig::from_extra(&extra, &|_| None);
    let platform = platform_with_bot(&base)
        .with_profile(profile.path())
        .with_config(config);

    let first_id = current_snowflake(0);
    let second_id = current_snowflake(1);
    let bot_reply_id = current_snowflake(2);
    let candidate = json!({
        "id": first_id, "channel_id": "123", "guild_id": "700",
        "content": "<@1100> recover me", "type": 0,
        "author": {"id": "200", "username": "ann", "bot": false},
        "timestamp": recent_timestamp(),
    });
    let answered = json!({
        "id": second_id, "channel_id": "123", "guild_id": "700",
        "content": "<@1100> already answered", "type": 0,
        "author": {"id": "201", "username": "bob", "bot": false},
        "timestamp": recent_timestamp(),
    });
    let bot_reply = json!({
        "id": bot_reply_id, "channel_id": "123", "guild_id": "700",
        "content": "Done — handled it.", "type": 19,
        "author": {"id": "1100", "username": "hermes_bot", "bot": true},
        "message_reference": {"message_id": second_id},
        "timestamp": recent_timestamp(),
    });
    fake.history
        .lock()
        .unwrap()
        .insert("123".to_owned(), vec![candidate, answered, bot_reply]);

    let (sender, mut receiver) = mpsc::channel(8);
    assert_eq!(platform.run_missed_message_backfill(&sender).await, 1);
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .expect("recovered event");
    assert_eq!(event.text, "recover me");
    assert_eq!(event.message_id.as_deref(), Some(first_id.as_str()));
    assert!(receiver.try_recv().is_err());

    let store = hermes_sqlite::SqliteDiscordRecovery::open(profile.path());
    assert!(platform.recovery_path().unwrap().is_file());
    platform.on_processing_start(&event).await;
    platform.on_processing_complete(&event, true).await;
    assert!(store.is_complete(&first_id).unwrap());
    // A successful anchored send also completes and advances the channel cursor.
    platform
        .send("123", "done", Some(first_id.as_str()), None)
        .await;
    assert!(store.is_complete(&first_id).unwrap());

    // Re-scanning dispatches nothing: the answered/complete rows are skipped.
    assert_eq!(platform.run_missed_message_backfill(&sender).await, 0);
    assert!(receiver.try_recv().is_err());
    let connection = rusqlite::Connection::open(platform.recovery_path().unwrap()).unwrap();
    let scans: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM discord_recovery_scans WHERE status = 'success'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(scans, 2);
    let scanned: i64 = connection
        .query_row(
            "SELECT scanned FROM discord_recovery_scans ORDER BY started_at DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(scanned >= 1);
}

#[tokio::test]
async fn explicit_empty_backfill_channels_skips_scan_without_history_calls() {
    let (fake, base) = api_server().await;
    let profile = tempfile::tempdir().unwrap();
    let extra = BTreeMap::from([(
        "missed_message_backfill".to_owned(),
        json!({"enabled": true, "channels": []}),
    )]);
    let platform = platform_with_bot(&base)
        .with_profile(profile.path())
        .with_config(DiscordConfig::from_extra(&extra, &|_| None));
    let (sender, _receiver) = mpsc::channel(4);
    assert_eq!(platform.run_missed_message_backfill(&sender).await, 0);
    assert!(fake.calls("GET", "/messages").is_empty());
    let store = hermes_sqlite::SqliteDiscordRecovery::open(profile.path());
    let connection = rusqlite::Connection::open(store.path()).unwrap();
    let status: String = connection
        .query_row("SELECT status FROM discord_recovery_scans", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(status, "skipped");
}

#[tokio::test]
async fn live_history_backfill_prepends_context_and_tags_unverified_senders() {
    let (fake, base) = api_server().await;
    let profile = tempfile::tempdir().unwrap();
    let extra = BTreeMap::from([("require_mention".to_owned(), json!(true))]);
    let platform = platform_with_bot(&base)
        .with_profile(profile.path())
        .with_config(DiscordConfig::from_extra(&extra, &|_| None))
        .with_allowed_users(["200".to_owned()]);
    fake.history.lock().unwrap().insert(
        "123".to_owned(),
        vec![json!({
            "id": "60", "channel_id": "123", "guild_id": "700",
            "content": "earlier chatter", "type": 0,
            "author": {"id": "201", "username": "alice", "bot": false},
        })],
    );
    let raw = json!({
        "id": "200", "channel_id": "123", "guild_id": "700",
        "content": "<@1100> what did they say", "type": 0,
        "author": {"id": "200", "username": "ann", "bot": false},
        "timestamp": recent_timestamp(),
    });
    let mut event = platform.event_from_payload(&raw).unwrap();
    platform.maybe_live_history_backfill(&raw, &mut event).await;
    assert!(
        event
            .text
            .starts_with("[Messages prefixed with [unverified]"),
        "{}",
        event.text
    );
    assert!(
        event
            .text
            .contains("[Recent channel messages]\n[unverified] [alice] earlier chatter"),
        "{}",
        event.text
    );
    assert!(event.text.ends_with("what did they say"));
    // The history request narrowed before the triggering message id.
    let history_calls = fake.calls("GET", "/messages");
    assert_eq!(history_calls.len(), 1);
    assert!(history_calls[0].path.starts_with("channels/123/messages"));
}

#[tokio::test]
async fn liveness_watchdog_forces_reconnect_when_heartbeat_acks_stop() {
    let (fake_ws, ws_url) = ws_server().await;
    fake_ws.ignore_heartbeats.store(true, Ordering::SeqCst);
    let extra = BTreeMap::from([
        (
            "websocket_liveness_interval_seconds".to_owned(),
            json!(0.05),
        ),
        ("websocket_liveness_failure_threshold".to_owned(), json!(1)),
        (
            "websocket_heartbeat_ack_max_age_seconds".to_owned(),
            json!(60),
        ),
        ("websocket_max_latency_seconds".to_owned(), json!(60)),
        ("websocket_event_max_silence_seconds".to_owned(), json!(0)),
    ]);
    let platform = Arc::new(
        platform("http://127.0.0.1:1")
            .with_gateway_url(&ws_url)
            .with_reconnect_backoff(Duration::from_millis(10), Duration::from_millis(50))
            .with_config(DiscordConfig::from_extra(&extra, &|_| None)),
    );
    let (sender, _receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(sender, shutdown).await })
    };
    wait_for(|| fake_ws.connections.load(Ordering::SeqCst) >= 2).await;
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), listener).await;
    assert!(fake_ws.connections.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn discord_bot_token_lock_releases_on_disconnect_and_auth_failure() {
    let (fake, base) = api_server().await;
    let lock_dir = tempfile::tempdir().unwrap();
    let adapter = platform(&base).with_lock_dir(lock_dir.path());
    assert!(adapter.connect().await.unwrap());
    let lock_path = crate::platform_lock::scoped_lock_path(
        lock_dir.path(),
        crate::platform_lock::DISCORD_BOT_TOKEN_SCOPE,
        "TEST:TOKEN",
    );
    assert!(lock_path.is_file());
    adapter.disconnect().await.unwrap();
    assert!(!lock_path.exists());

    // Auth failure releases the acquired lock so a later retry can proceed.
    fake.fail(
        "GET users/@me",
        401,
        json!({"message": "401: Unauthorized", "code": 0}),
    );
    let failing = platform(&base).with_lock_dir(lock_dir.path());
    assert!(failing.connect().await.is_err());
    assert!(!lock_path.exists());

    #[cfg(unix)]
    {
        let live_pid = 1u32;
        if hermes_config::gateway_pid::is_alive(live_pid) {
            let foreign = json!({
                "pid": live_pid,
                "start_time": hermes_config::gateway_pid::process_start_time(live_pid),
                "scope": "discord-bot-token",
                "identity_hash": crate::platform_lock::scope_hash("TEST:TOKEN"),
            });
            std::fs::write(&lock_path, foreign.to_string()).unwrap();
            let users_before = fake.calls("GET", "users/@me").len();
            let blocked = platform(&base).with_lock_dir(lock_dir.path());
            let error = blocked.connect().await.unwrap_err().to_string();
            assert!(error.contains("already in use"), "{error}");
            assert_eq!(fake.calls("GET", "users/@me").len(), users_before);
        }
    }
}

#[tokio::test]
async fn interaction_auth_refresh_and_live_callback_apply_to_slash_and_components() {
    let (fake, base) = api_server().await;
    let refreshes = Arc::new(AtomicUsize::new(0));
    let allow_snapshot = Arc::new(AtomicBool::new(true));
    let allow_live = Arc::new(AtomicBool::new(true));
    let refreshes_for_cb = refreshes.clone();
    let snapshot_for_cb = allow_snapshot.clone();
    let live_for_cb = allow_live.clone();
    let adapter = platform_with_bot(&base)
        .with_authorization_refresh(move || {
            refreshes_for_cb.fetch_add(1, Ordering::SeqCst);
            if snapshot_for_cb.load(Ordering::SeqCst) {
                (HashSet::from(["42".to_owned()]), HashSet::new())
            } else {
                (HashSet::new(), HashSet::new())
            }
        })
        .with_live_auth(move |user| {
            assert_eq!(user, "42");
            Some(live_for_cb.load(Ordering::SeqCst))
        });
    let (sender, mut receiver) = mpsc::channel(8);
    let command = |id: &str| {
        json!({
            "id": id, "type": 2, "token": format!("tok-{id}"),
            "data": {"name": "status"},
            "channel_id": "500", "guild_id": "700",
            "channel": {"id": "500", "name": "general", "type": 0},
            "member": {"user": {"id": "42", "username": "owner"}, "roles": []},
        })
    };
    assert!(adapter.handle_interaction(&command("i1"), &sender).await);
    assert!(receiver.try_recv().is_ok());
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);

    // Live callback revocation overrides the refreshed snapshot.
    allow_live.store(false, Ordering::SeqCst);
    assert!(adapter.handle_interaction(&command("i2"), &sender).await);
    assert_eq!(refreshes.load(Ordering::SeqCst), 2);
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(4));
    assert!(receiver.try_recv().is_err());

    // Snapshot refresh removing the user also revokes even when live_auth allows.
    allow_live.store(true, Ordering::SeqCst);
    allow_snapshot.store(false, Ordering::SeqCst);
    assert!(adapter.handle_interaction(&command("i3"), &sender).await);
    assert_eq!(refreshes.load(Ordering::SeqCst), 3);
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(4));
    assert!(receiver.try_recv().is_err());

    // Component clicks go through the same refresh + live callback path.
    allow_snapshot.store(true, Ordering::SeqCst);
    allow_live.store(false, Ordering::SeqCst);
    let click = json!({
        "id": "c1", "type": 3, "token": "tok-c1",
        "data": {"custom_id": "hermes_feedback"},
        "channel_id": "500", "guild_id": "700",
        "member": {"user": {"id": "42", "username": "owner"}, "roles": []},
        "message": {"id": "900"},
    });
    assert!(adapter.handle_interaction(&click, &sender).await);
    assert_eq!(refreshes.load(Ordering::SeqCst), 4);
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(4));
    assert!(adapter.interaction_decisions().is_empty());
}

#[tokio::test]
async fn processing_reaction_cleanup_runs_on_errors_and_disconnect() {
    let (fake, base) = api_server().await;
    let adapter = platform_with_bot(&base);
    assert!(adapter.processing_started("500", "42").await);
    // A transient pending-removal failure is retried once before adding the final emoji.
    fake.fail(
        "DELETE channels/500/messages/42/reactions/%F0%9F%91%80/@me",
        500,
        json!({"message": "boom", "code": 0}),
    );
    assert!(adapter.processing_completed("500", "42", true).await);
    assert_eq!(fake.calls("DELETE", "/reactions/%F0%9F%91%80/@me").len(), 2);
    assert_eq!(fake.calls("PUT", "/reactions/%E2%9C%85/@me").len(), 1);

    // If the final reaction fails, lifecycle reactions are cleaned up instead of leaving 👀.
    assert!(adapter.processing_started("500", "43").await);
    fake.fail(
        "PUT channels/500/messages/43/reactions/%E2%9C%85/@me",
        500,
        json!({"message": "boom", "code": 0}),
    );
    assert!(!adapter.processing_completed("500", "43", true).await);
    assert!(
        !adapter
            .pending_reactions
            .lock()
            .unwrap()
            .contains(&("500".to_owned(), "43".to_owned()))
    );
    // Disconnect removes any still-open pending reaction.
    assert!(adapter.processing_started("500", "44").await);
    adapter.disconnect().await.unwrap();
    assert!(adapter.pending_reactions.lock().unwrap().is_empty());
    assert!(
        fake.calls("DELETE", "/reactions/%F0%9F%91%80/@me")
            .iter()
            .any(|call| call.path == "channels/500/messages/44/reactions/%F0%9F%91%80/@me")
    );
}

#[tokio::test]
async fn missed_message_backfill_discovers_archived_public_threads() {
    let (fake, base) = api_server().await;
    let profile = tempfile::tempdir().unwrap();
    let extra = BTreeMap::from([
        (
            "missed_message_backfill".to_owned(),
            json!({
                "enabled": true,
                "channels": ["123"],
                "window_seconds": 3600,
                "limit": 10,
                "max_dispatches": 10,
                "max_attempts": 3,
            }),
        ),
        ("require_mention".to_owned(), json!(true)),
    ]);
    let platform = platform_with_bot(&base)
        .with_profile(profile.path())
        .with_config(DiscordConfig::from_extra(&extra, &|_| None));
    fake.archived_threads.lock().unwrap().insert(
        "123".to_owned(),
        vec![json!({
            "id": "777",
            "type": 11,
            "parent_id": "123",
            "name": "stale-thread",
            "thread_metadata": {"archived": true},
        })],
    );
    let message_id = current_snowflake(0);
    fake.history.lock().unwrap().insert(
        "777".to_owned(),
        vec![json!({
            "id": message_id,
            "channel_id": "777",
            "guild_id": "700",
            "content": "<@1100> archived cry",
            "type": 0,
            "author": {"id": "200", "username": "ann", "bot": false},
            "timestamp": recent_timestamp(),
        })],
    );
    let (sender, mut receiver) = mpsc::channel(8);
    assert_eq!(platform.run_missed_message_backfill(&sender).await, 1);
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .expect("recovered archived-thread event");
    assert_eq!(event.text, "archived cry");
    assert_eq!(event.source.chat_id, "777");
    assert_eq!(event.source.chat_type, ChatType::Thread);
    assert_eq!(event.source.thread_id.as_deref(), Some("777"));
    assert_eq!(event.source.parent_chat_id.as_deref(), Some("123"));
    assert!(
        event
            .source
            .chat_name
            .as_deref()
            .unwrap_or("")
            .contains("stale-thread"),
        "{:?}",
        event.source.chat_name
    );
    let archived_calls = fake.calls("GET", "/threads/archived/public");
    assert_eq!(archived_calls.len(), 1);
    assert!(
        archived_calls[0]
            .path
            .starts_with("channels/123/threads/archived/public"),
        "{}",
        archived_calls[0].path
    );
}

fn ogg_opus_voice_sample(seconds: f64) -> Vec<u8> {
    fn page(header_type: u8, granule: u64, seq: u32, packet: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"OggS");
        out.push(0);
        out.push(header_type);
        out.extend_from_slice(&granule.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&seq.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.push(1);
        out.push(packet.len() as u8);
        out.extend_from_slice(packet);
        out
    }
    let mut head = Vec::new();
    head.extend_from_slice(b"OpusHead");
    head.extend_from_slice(&[1, 1]);
    head.extend_from_slice(&312u16.to_le_bytes());
    head.extend_from_slice(&48000u32.to_le_bytes());
    head.extend_from_slice(&[0, 0, 0]);
    let mut out = page(2, 0, 0, &head);
    out.extend_from_slice(&page(4, (seconds * 48000.0) as u64 + 312, 1, &[0xfc; 8]));
    out
}

#[tokio::test]
async fn voice_media_posts_native_ogg_opus_message_and_falls_back_when_unavailable() {
    struct VoiceRunner {
        calls: Mutex<Vec<Vec<String>>>,
    }
    impl media::MediaRunner for VoiceRunner {
        fn run(
            &self,
            _program: &str,
            args: &[String],
            _timeout: Duration,
        ) -> Result<media::MediaRunOutput, String> {
            self.calls.lock().unwrap().push(args.to_vec());
            let output = args.last().cloned().unwrap_or_default();
            std::fs::write(output, ogg_opus_voice_sample(2.5)).unwrap();
            Ok(media::MediaRunOutput {
                status: 0,
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        }
    }
    let (fake, base) = api_server().await;
    let temp = tempfile::tempdir().unwrap();
    let ogg = temp.path().join("reply.ogg");
    std::fs::write(&ogg, ogg_opus_voice_sample(3.0)).unwrap();
    let adapter = platform_with_bot(&base);
    let sent = adapter
        .send_media(
            "500",
            &MediaAttachment {
                kind: MessageType::Voice,
                location: ogg.to_string_lossy().into_owned(),
                mime_type: Some("audio/ogg".into()),
                file_name: Some("reply.ogg".into()),
            },
            None,
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let post = fake.calls("POST", "/messages").pop().unwrap();
    let raw = String::from_utf8_lossy(&post.raw).into_owned();
    assert!(raw.contains("\"flags\":8192"), "{raw}");
    assert!(raw.contains("voice-message.ogg"), "{raw}");
    assert!(raw.contains("\"duration_secs\":3.0"), "{raw}");
    assert!(raw.contains("waveform"), "{raw}");
    assert!(raw.contains("audio/ogg"), "{raw}");

    // Non-Opus input is transcoded through the injected ffmpeg seam and gets the real duration.
    let runner = Arc::new(VoiceRunner {
        calls: Mutex::new(Vec::new()),
    });
    let tools = media::TranscodeTools {
        runner: runner.clone(),
        ffmpeg: Some("ffmpeg".to_owned()),
        svg_rasterizer: None,
    };
    let transcoding = platform_with_bot(&base).with_transcode_tools(tools);
    let mp3 = temp.path().join("spoken.mp3");
    std::fs::write(&mp3, b"ID3fake").unwrap();
    let sent = transcoding
        .send_media(
            "500",
            &MediaAttachment {
                kind: MessageType::Voice,
                location: mp3.to_string_lossy().into_owned(),
                mime_type: Some("audio/mpeg".into()),
                file_name: Some("spoken.mp3".into()),
            },
            None,
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let post = fake.calls("POST", "/messages").pop().unwrap();
    let raw = String::from_utf8_lossy(&post.raw).into_owned();
    assert!(raw.contains("\"duration_secs\":2.5"), "{raw}");
    {
        let calls = runner.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].iter().any(|arg| arg == "48k"));
        assert!(calls[0].iter().any(|arg| arg == "libopus"));
    }

    // Missing ffmpeg falls back to a regular playable file attachment, not a mislabeled voice note.
    let no_ffmpeg = media::TranscodeTools {
        runner: Arc::new(VoiceRunner {
            calls: Mutex::new(Vec::new()),
        }),
        ffmpeg: None,
        svg_rasterizer: None,
    };
    let fallback = platform_with_bot(&base).with_transcode_tools(no_ffmpeg);
    let wav = temp.path().join("tone.wav");
    std::fs::write(&wav, b"RIFF\x00\x00\x00\x00WAVEfmt ").unwrap();
    let sent = fallback
        .send_media(
            "500",
            &MediaAttachment {
                kind: MessageType::Voice,
                location: wav.to_string_lossy().into_owned(),
                mime_type: Some("audio/wav".into()),
                file_name: Some("tone.wav".into()),
            },
            None,
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let post = fake.calls("POST", "/messages").pop().unwrap();
    let raw = String::from_utf8_lossy(&post.raw).into_owned();
    assert!(raw.contains("tone.wav"), "{raw}");
    assert!(!raw.contains("\"flags\":8192"), "{raw}");
}

#[tokio::test]
async fn approval_cards_mention_owners_and_truncated_commands_are_deny_only() {
    let (fake, base) = api_server().await;
    let extra = BTreeMap::from([("approval_mentions".to_owned(), json!(true))]);
    let config = DiscordConfig::from_extra(&extra, &|name| {
        (name == "DISCORD_ALLOWED_USERS").then(|| "222,111,alice,7".to_owned())
    });
    assert!(config.approval_mentions);
    let platform = platform_with_bot(&base)
        .with_allowed_users([
            "222".to_owned(),
            "111".to_owned(),
            "alice".to_owned(),
            "7".to_owned(),
        ])
        .with_config(config);
    let sent = platform
        .send_exec_approval("500", "make check", "sess-1", Some("dangerous command"))
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let posted = fake.calls("POST", "/messages").pop().unwrap();
    let content = posted.body["content"].as_str().unwrap();
    assert!(content.starts_with("<@111> <@222> <@7>\n"), "{content}");
    assert!(content.contains("make check"));
    assert_eq!(posted.body["allowed_mentions"]["parse"], json!([]));
    assert_eq!(
        posted.body["allowed_mentions"]["users"],
        json!(["111", "222", "7"])
    );
    assert_eq!(
        posted.body["components"][0]["components"]
            .as_array()
            .unwrap()
            .len(),
        4
    );

    // A command that cannot be shown whole produces a cut notice and only a Deny button.
    let long_command = format!("python deploy.py {}", "x".repeat(4000));
    let long = platform
        .send_exec_approval("500", &long_command, "sess-1", Some(&"r".repeat(2000)))
        .await;
    assert!(long.success, "{:?}", long.error);
    let posted = fake.calls("POST", "/messages").pop().unwrap();
    let content = posted.body["content"].as_str().unwrap();
    assert!(content.chars().count() <= MAX_MESSAGE_LENGTH);
    assert!(
        content.contains("Preview truncated") || content.contains("preview truncated"),
        "{content}"
    );
    assert!(content.contains("only Deny"), "{content}");
    assert!(content.contains("xxxx"), "{content}");
    let buttons = posted.body["components"][0]["components"]
        .as_array()
        .unwrap();
    assert_eq!(buttons.len(), 1);
    assert_eq!(buttons[0]["custom_id"], "hermes_deny");

    // Shared cards also render the profile turn deadline next to the command.
    let (fake2, base2) = api_server().await;
    let platform2 = platform_with_bot(&base2).with_allowed_users(["42".to_owned()]);
    let registry = Arc::new(crate::approval::ApprovalRegistry::default());
    let request_id = registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-2",
        tool_name: "terminal",
        description: "rm -rf /tmp/x",
        allow_once: true,
        allow_session: true,
        allow_permanent: true,
        smart_denied: false,
        authority: crate::approval::ApprovalAuthority::default(),
        source: None,
    });
    let card = crate::approval::ApprovalCard {
        request_id,
        session_key: "sess-2".to_owned(),
        command: "rm -rf /tmp/x".to_owned(),
        description: Some("dangerous".to_owned()),
        allow_once: true,
        allow_session: true,
        allow_permanent: true,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    assert!(
        platform2
            .send_approval_card("500", &card, None)
            .await
            .success
    );
    let posted = fake2.calls("POST", "/messages").pop().unwrap();
    let content = posted.body["content"].as_str().unwrap();
    assert!(content.contains("within 90 seconds"), "{content}");
    assert!(content.contains("NOT run"), "{content}");
    let _ = fake;
}

#[tokio::test]
async fn approval_click_callback_failure_still_retires_card_and_records_answer() {
    let (fake, base) = api_server().await;
    let platform = Arc::new(platform_with_bot(&base).with_allowed_users(["42".to_owned()]));
    let (sender, _receiver) = mpsc::channel(8);
    let registry = Arc::new(crate::approval::ApprovalRegistry::default());
    platform.attach_approval_registry(registry.clone());
    let request_id = registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-fail",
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
        session_key: "sess-fail".to_owned(),
        command: "rm -rf /tmp/x".to_owned(),
        description: None,
        allow_once: true,
        allow_session: true,
        allow_permanent: true,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    let sent = platform.send_approval_card("500", &card, None).await;
    assert!(sent.success);
    let message_id = sent.message_id.unwrap();
    fake.fail(
        "POST interactions/i-fail/tok-fail/callback",
        500,
        json!({"message": "interaction edit unavailable"}),
    );
    let click = json!({
        "id": "i-fail", "type": 3, "token": "tok-fail",
        "data": {"custom_id": "hermes_approve_once"},
        "channel_id": "500", "guild_id": "700",
        "member": {"user": {"id": "42", "username": "owner"}, "roles": []},
        "message": {"id": message_id},
    });
    assert!(platform.handle_interaction(&click, &sender).await);
    assert!(registry.get_pending(&request_id).is_none());
    let decision = platform.interaction_decisions().pop().unwrap();
    assert_eq!(decision["choice"], json!("once"));
    assert_eq!(decision["session_key"], json!("sess-fail"));
    let patches = fake.calls("PATCH", &format!("/messages/{message_id}"));
    let patch = patches.last().expect("fallback card retirement patch");
    assert_eq!(patch.body["components"], json!([]));
    assert!(
        patch.body["content"]
            .as_str()
            .unwrap()
            .contains("Approved once by owner")
    );
    // Retiring again is a no-op once the click already retired the card.
    let patches_before = patches.len();
    platform
        .retire_approval_card(&card.request_id, "duplicate")
        .await;
    assert_eq!(
        fake.calls("PATCH", &format!("/messages/{message_id}"))
            .len(),
        patches_before
    );
}

#[tokio::test]
async fn missed_message_backfill_discovers_archived_private_threads() {
    let (fake, base) = api_server().await;
    let profile = tempfile::tempdir().unwrap();
    let extra = BTreeMap::from([
        (
            "missed_message_backfill".to_owned(),
            json!({
                "enabled": true,
                "channels": ["123"],
                "window_seconds": 3600,
                "limit": 10,
                "max_dispatches": 10,
                "max_attempts": 3,
            }),
        ),
        ("require_mention".to_owned(), json!(true)),
    ]);
    let platform = platform_with_bot(&base)
        .with_profile(profile.path())
        .with_config(DiscordConfig::from_extra(&extra, &|_| None));
    fake.private_archived_threads.lock().unwrap().insert(
        "123".to_owned(),
        vec![json!({
            "id": "778",
            "type": 12,
            "parent_id": "123",
            "name": "private-thread",
            "thread_metadata": {"archived": true},
        })],
    );
    let message_id = current_snowflake(0);
    fake.history.lock().unwrap().insert(
        "778".to_owned(),
        vec![json!({
            "id": message_id,
            "channel_id": "778",
            "guild_id": "700",
            "content": "<@1100> private cry",
            "type": 0,
            "author": {"id": "200", "username": "ann", "bot": false},
            "timestamp": recent_timestamp(),
        })],
    );
    let (sender, mut receiver) = mpsc::channel(8);
    assert_eq!(platform.run_missed_message_backfill(&sender).await, 1);
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .expect("recovered private-thread event");
    assert_eq!(event.text, "private cry");
    assert_eq!(event.source.chat_id, "778");
    assert_eq!(event.source.chat_type, ChatType::Thread);
    assert_eq!(event.source.thread_id.as_deref(), Some("778"));
    assert_eq!(event.source.parent_chat_id.as_deref(), Some("123"));
    assert_eq!(fake.calls("GET", "/threads/archived/public").len(), 1);
    let private_calls = fake.calls("GET", "/threads/archived/private");
    assert_eq!(private_calls.len(), 1);
    assert!(
        private_calls[0]
            .path
            .starts_with("channels/123/threads/archived/private")
    );
}

#[tokio::test]
async fn model_picker_drills_down_switches_models_and_handles_refusal_expiry() {
    let (fake, base) = api_server().await;
    let platform =
        Arc::new(platform_with_bot(&base).with_allowed_users(["42".to_owned(), "7".to_owned()]));
    let (sender, _receiver) = mpsc::channel(8);
    let calls = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
    let calls_clone = calls.clone();
    let callback: ModelSelectedCallback = Arc::new(move |chat, model, provider| {
        let calls = calls_clone.clone();
        Box::pin(async move {
            calls.lock().unwrap().push((chat, model, provider));
            Ok("Switched!".to_owned())
        })
    });
    let models: Vec<String> = (0..37)
        .map(|index| format!("provider/model-{index}"))
        .collect();
    let providers = vec![
        json!({
            "slug": "nous",
            "name": "Nous Portal",
            "models": models,
            "total_models": 37,
            "is_current": true,
            "model_labels": {"provider/model-36": "Free"},
        }),
        json!({
            "slug": "anthropic",
            "name": "Anthropic",
            "models": ["claude-sonnet-4"],
            "total_models": 1,
        }),
    ];
    let sent = platform
        .send_model_picker(
            "500",
            &providers,
            "gpt-5-mini",
            "nous",
            "sess-model",
            Some(callback),
            Some(&json!({"thread_id": "500", "user_id": "42"})),
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let message_id = sent.message_id.clone().unwrap();
    let posted = fake.calls("POST", "/messages").pop().unwrap();
    let provider_select = &posted.body["components"][0]["components"][0];
    assert_eq!(provider_select["custom_id"], MODEL_PICKER_PROVIDER_SELECT);
    assert_eq!(provider_select["options"][0]["value"], "nous");
    assert_eq!(provider_select["options"][0]["description"], "Current");
    assert_eq!(
        posted.body["components"][1]["components"][0]["custom_id"],
        MODEL_PICKER_CANCEL_BUTTON
    );

    let component = |id: &str, user: &str, custom_id: &str, values: Value| {
        json!({
            "id": id, "type": 3, "token": id, "application_id": "1100",
            "data": {"custom_id": custom_id, "component_type": 3, "values": values},
            "channel_id": "500", "guild_id": "700",
            "member": {"user": {"id": user, "username": "u"}, "roles": []},
            "message": {"id": message_id},
        })
    };
    // Another user's click is refused privately and leaves the picker intact.
    assert!(
        platform
            .handle_interaction(
                &component(
                    "mp0",
                    "7",
                    MODEL_PICKER_PROVIDER_SELECT,
                    json!(["anthropic"])
                ),
                &sender,
            )
            .await
    );
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(4));
    assert!(
        callback.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Only <@42>")
    );
    assert!(
        platform
            .model_picker_state
            .lock()
            .unwrap()
            .contains_key(&message_id)
    );

    // Provider select advances to partitioned model selects keeping the 37-model tail.
    assert!(
        platform
            .handle_interaction(
                &component("mp1", "42", MODEL_PICKER_PROVIDER_SELECT, json!(["nous"])),
                &sender,
            )
            .await
    );
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(7));
    let rows = callback.body["data"]["components"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0]["components"][0]["custom_id"],
        "model_model_select_0"
    );
    assert_eq!(
        rows[0]["components"][0]["options"]
            .as_array()
            .unwrap()
            .len(),
        25
    );
    assert_eq!(
        rows[1]["components"][0]["options"]
            .as_array()
            .unwrap()
            .len(),
        12
    );
    assert_eq!(
        rows[1]["components"][0]["options"][11]["description"],
        "Free"
    );
    assert_eq!(
        rows[2]["components"][0]["custom_id"],
        MODEL_PICKER_BACK_BUTTON
    );
    assert_eq!(
        rows[2]["components"][1]["custom_id"],
        MODEL_PICKER_CANCEL_BUTTON_MODEL
    );
    assert!(
        callback.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Nous Portal")
    );

    // Back returns to the provider stage; selecting a model switches and records.
    assert!(
        platform
            .handle_interaction(
                &component("mp2", "42", MODEL_PICKER_BACK_BUTTON, json!([])),
                &sender,
            )
            .await
    );
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(
        callback.body["data"]["components"][0]["components"][0]["custom_id"],
        MODEL_PICKER_PROVIDER_SELECT
    );
    assert!(
        platform
            .handle_interaction(
                &component("mp3", "42", MODEL_PICKER_PROVIDER_SELECT, json!(["nous"])),
                &sender,
            )
            .await
    );
    let target_model = "provider/model-36";
    assert!(
        platform
            .handle_interaction(
                &component("mp4", "42", "model_model_select_1", json!([target_model])),
                &sender,
            )
            .await
    );
    let callbacks = fake.calls("POST", "/callback");
    let switching = callbacks.last().unwrap();
    assert!(
        switching.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Switching to `provider/model-36`")
    );
    let final_edit = fake.calls("PATCH", "/messages/@original").pop().unwrap();
    assert!(
        final_edit.body["content"]
            .as_str()
            .unwrap()
            .contains("Model switched")
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[("500".to_owned(), target_model.to_owned(), "nous".to_owned())]
    );
    let decision = platform.interaction_decisions().pop().unwrap();
    assert_eq!(decision["kind"], json!("model_picker"));
    assert_eq!(decision["model_id"], json!(target_model));
    assert_eq!(decision["success"], json!(true));
    assert!(platform.model_picker_state.lock().unwrap().is_empty());

    // Stale controls visibly expire instead of silently doing nothing.
    let stale = json!({
        "id": "mp5", "type": 3, "token": "mp5", "application_id": "1100",
        "data": {"custom_id": MODEL_PICKER_CANCEL_BUTTON, "component_type": 2},
        "channel_id": "500", "guild_id": "700",
        "member": {"user": {"id": "42"}, "roles": []},
        "message": {"id": "999"},
    });
    assert!(platform.handle_interaction(&stale, &sender).await);
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert!(
        callback.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("expired")
    );
    assert_eq!(callback.body["data"]["components"], json!([]));
}

#[tokio::test]
async fn vault_code_prompt_opens_author_modal_and_never_echoes_code() {
    let (fake, base) = api_server().await;
    let platform =
        Arc::new(platform_with_bot(&base).with_allowed_users(["42".to_owned(), "7".to_owned()]));
    let (sender, _receiver) = mpsc::channel(8);
    let submitted = Arc::new(Mutex::new(None::<String>));
    let submitted_clone = submitted.clone();
    let submit: VaultCodeSubmit = Arc::new(move |code| {
        *submitted_clone.lock().unwrap() = Some(code);
        true
    });
    let sent = platform
        .send_vault_code_prompt(
            "500",
            "login.example.com",
            "one-time code",
            "42",
            submit,
            60.0,
            Some(&json!({"thread_id": "500"})),
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let message_id = sent.message_id.clone().unwrap();
    let posted = fake.calls("POST", "/messages").pop().unwrap();
    assert!(
        posted.body["content"]
            .as_str()
            .unwrap()
            .contains("login.example.com")
    );
    let button = &posted.body["components"][0]["components"][0];
    assert_eq!(button["custom_id"], VAULT_CODE_OPEN_BUTTON);
    let card_token = button["value"].as_str().unwrap().to_owned();

    let component = |id: &str, user: &str| {
        json!({
            "id": id, "type": 3, "token": id,
            "data": {"custom_id": VAULT_CODE_OPEN_BUTTON, "value": card_token.clone()},
            "channel_id": "500", "guild_id": "700",
            "member": {"user": {"id": user, "username": "u"}, "roles": []},
            "message": {"id": message_id},
        })
    };
    // Another allowlisted member cannot open the modal; refused privately.
    assert!(
        platform
            .handle_interaction(&component("v0", "7"), &sender)
            .await
    );
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(4));
    assert!(
        callback.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Only the person")
    );
    assert!(
        fake.calls("POST", "/callback")
            .iter()
            .all(|call| call.body["type"] != json!(9))
    );

    // Author opens the private modal; the card token is opaque metadata.
    assert!(
        platform
            .handle_interaction(&component("v1", "42"), &sender)
            .await
    );
    let opened = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(opened.body["type"], json!(9));
    let modal_custom_id = opened.body["data"]["custom_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(modal_custom_id.starts_with(VAULT_CODE_SUBMIT_MODAL_PREFIX));
    assert_eq!(opened.body["data"]["title"], json!("Verification code"));
    assert_eq!(
        opened.body["data"]["components"][0]["components"][0]["custom_id"],
        VAULT_CODE_INPUT_ID
    );

    let modal_submit = |id: &str, user: &str, code: &str| {
        json!({
            "id": id, "type": 5, "token": id,
            "data": {
                "custom_id": modal_custom_id.clone(),
                "components": [{
                    "type": 1,
                    "components": [{
                        "type": 4,
                        "custom_id": VAULT_CODE_INPUT_ID,
                        "value": code,
                    }],
                }],
            },
            "channel_id": "500", "guild_id": "700",
            "member": {"user": {"id": user, "username": "u"}, "roles": []},
        })
    };
    // A forged submitter from another user is refused and cannot reach the callback.
    assert!(
        platform
            .handle_interaction(&modal_submit("v2", "7", "000000"), &sender)
            .await
    );
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(4));
    assert!(
        callback.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Only the person")
    );
    assert!(submitted.lock().unwrap().is_none());

    // The author's submission reaches the callback, retires the card, and is never echoed.
    assert!(
        platform
            .handle_interaction(&modal_submit("v3", "42", " 123456 "), &sender)
            .await
    );
    assert_eq!(submitted.lock().unwrap().as_deref(), Some("123456"));
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback.body["type"], json!(4));
    assert!(
        callback.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("submitted")
    );
    let patch = fake
        .calls("PATCH", &format!("/messages/{message_id}"))
        .pop()
        .unwrap();
    assert_eq!(patch.body["components"], json!([]));
    assert!(
        patch.body["content"]
            .as_str()
            .unwrap()
            .contains("Verification code submitted")
    );
    assert!(platform.interaction_decisions().is_empty());
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .all(|call| !call.raw.windows(6).any(|window| window == b"123456"))
    );

    // A late/duplicate submit after retirement is refused.
    assert!(
        platform
            .handle_interaction(&modal_submit("v4", "42", "123456"), &sender)
            .await
    );
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert!(
        callback.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("ended")
    );

    // An expired card refuses the author without opening a modal.
    let expired_submit: VaultCodeSubmit = Arc::new(|_| true);
    let expired = platform
        .send_vault_code_prompt(
            "500",
            "login.example.com",
            "",
            "42",
            expired_submit,
            0.0,
            None,
        )
        .await;
    assert!(expired.success);
    let expired_post = fake.calls("POST", "/messages").pop().unwrap();
    let expired_token = expired_post.body["components"][0]["components"][0]["value"]
        .as_str()
        .unwrap()
        .to_owned();
    let modal_count = fake
        .calls("POST", "/callback")
        .iter()
        .filter(|call| call.body["type"] == json!(9))
        .count();
    let expired_click = json!({
        "id": "v5", "type": 3, "token": "v5",
        "data": {"custom_id": VAULT_CODE_OPEN_BUTTON, "value": expired_token},
        "channel_id": "500", "guild_id": "700",
        "member": {"user": {"id": "42"}, "roles": []},
        "message": {"id": "900"},
    });
    assert!(platform.handle_interaction(&expired_click, &sender).await);
    assert_eq!(
        fake.calls("POST", "/callback")
            .iter()
            .filter(|call| call.body["type"] == json!(9))
            .count(),
        modal_count
    );
    let callback = fake.calls("POST", "/callback").pop().unwrap();
    assert!(
        callback.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("ended")
    );
    let _ = base;
}

#[tokio::test]
async fn choice_picker_sends_select_resolves_callback_and_handles_refusal_expiry() {
    let (fake, base) = api_server().await;
    let platform =
        Arc::new(platform_with_bot(&base).with_allowed_users(["42".to_owned(), "7".to_owned()]));
    let (sender, _receiver) = mpsc::channel(8);
    let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let calls_clone = calls.clone();
    let callback: ChoiceSelectedCallback = Arc::new(move |chat, value| {
        let calls = calls_clone.clone();
        Box::pin(async move {
            calls.lock().unwrap().push((chat, value.clone()));
            Ok(format!("Applied {value}"))
        })
    });
    let choices = vec![
        json!({"value": "low", "label": "Low", "is_current": true}),
        json!({"value": "high", "label": "High"}),
    ];
    let sent = platform
        .send_choice_picker(
            "500",
            "Reasoning effort\nChoose an effort",
            &choices,
            "sess-choice",
            Some(callback.clone()),
            Some(&json!({"user_id": "42"})),
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let message_id = sent.message_id.clone().unwrap();
    let posted = fake.calls("POST", "/messages").pop().unwrap();
    assert!(
        posted.body["content"]
            .as_str()
            .unwrap()
            .contains("Reasoning effort")
    );
    let select = &posted.body["components"][0]["components"][0];
    assert_eq!(select["custom_id"], CHOICE_PICKER_SELECT);
    assert_eq!(select["options"][0]["value"], "low");
    assert_eq!(select["options"][0]["description"], "Current");
    assert_eq!(select["options"][1]["value"], "high");
    let component = |id: &str, user: &str, values: Value| {
        json!({
            "id": id, "type": 3, "token": id, "application_id": "1100",
            "data": {"custom_id": CHOICE_PICKER_SELECT, "component_type": 3, "values": values},
            "channel_id": "500", "guild_id": "700",
            "member": {"user": {"id": user, "username": "u"}, "roles": []},
            "message": {"id": message_id},
        })
    };
    // Another user's click is refused privately and leaves the picker live.
    assert!(
        platform
            .handle_interaction(&component("cp0", "7", json!(["high"])), &sender)
            .await
    );
    let refusal = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(refusal.body["type"], json!(4));
    assert!(
        refusal.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Only <@42>")
    );
    assert!(
        platform
            .choice_picker_state
            .lock()
            .unwrap()
            .contains_key(&message_id)
    );
    // The owner picks a value: the callback runs and the message is edited.
    assert!(
        platform
            .handle_interaction(&component("cp1", "42", json!(["high"])), &sender)
            .await
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[("500".to_owned(), "high".to_owned())]
    );
    let update = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(update.body["type"], json!(7));
    assert_eq!(update.body["data"]["content"], json!("Applied high"));
    assert_eq!(update.body["data"]["components"], json!([]));
    let decision = platform.interaction_decisions().pop().unwrap();
    assert_eq!(decision["kind"], json!("choice_picker"));
    assert_eq!(decision["value"], json!("high"));
    assert_eq!(decision["session_key"], json!("sess-choice"));
    assert!(platform.choice_picker_state.lock().unwrap().is_empty());
    // A repeated click on the retired picker edits the stale message instead of firing.
    assert!(
        platform
            .handle_interaction(&component("cp2", "42", json!(["low"])), &sender)
            .await
    );
    let stale = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(stale.body["type"], json!(7));
    assert!(
        stale.body["data"]["content"]
            .as_str()
            .unwrap()
            .contains("Selection expired")
    );
    assert_eq!(calls.lock().unwrap().len(), 1);

    let empty = platform
        .send_choice_picker("500", "Nothing", &[], "sess-choice", Some(callback), None)
        .await;
    assert!(!empty.success);
    assert_eq!(empty.error_kind, Some(SendErrorKind::BadFormat));
}

#[tokio::test]
async fn model_picker_expensive_warning_requires_confirmation_and_can_cancel() {
    let (fake, base) = api_server().await;
    let warning: ModelWarningCallback = Arc::new(|_provider: String, model: String| {
        Box::pin(async move {
            (model.contains("pro")).then(|| ModelWarning {
                title: "Expensive Model Warning".to_owned(),
                message: format!("{model} costs a lot"),
            })
        })
            as std::pin::Pin<Box<dyn std::future::Future<Output = Option<ModelWarning>> + Send>>
    });
    let platform = Arc::new(
        platform_with_bot(&base)
            .with_allowed_users(["42".to_owned()])
            .with_model_warning(warning),
    );
    let (sender, _receiver) = mpsc::channel(8);
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls_clone = calls.clone();
    let callback: ModelSelectedCallback = Arc::new(move |_chat, model, _provider| {
        let calls = calls_clone.clone();
        Box::pin(async move {
            calls.lock().unwrap().push(model);
            Ok("Switched!".to_owned())
        })
    });
    let providers = vec![json!({
        "slug": "provider",
        "name": "Provider",
        "models": ["cheap", "pro"],
        "total_models": 2,
    })];
    let metadata = json!({"user_id": "42"});
    let sent = platform
        .send_model_picker(
            "500",
            &providers,
            "cheap",
            "provider",
            "sess-warn",
            Some(callback.clone()),
            Some(&metadata),
        )
        .await;
    assert!(sent.success);
    let message_id = sent.message_id.unwrap();
    let component = |id: &str, custom_id: &str, values: Value| {
        json!({
            "id": id, "type": 3, "token": id, "application_id": "1100",
            "data": {"custom_id": custom_id, "component_type": 3, "values": values},
            "channel_id": "500", "guild_id": "700",
            "member": {"user": {"id": "42", "username": "u"}, "roles": []},
            "message": {"id": message_id},
        })
    };
    assert!(
        platform
            .handle_interaction(
                &component("w1", MODEL_PICKER_PROVIDER_SELECT, json!(["provider"])),
                &sender,
            )
            .await
    );
    assert!(
        platform
            .handle_interaction(
                &component(
                    "w2",
                    &format!("{MODEL_PICKER_MODEL_SELECT_PREFIX}0"),
                    json!(["pro"])
                ),
                &sender,
            )
            .await
    );
    assert!(calls.lock().unwrap().is_empty());
    let callback_update = fake.calls("POST", "/callback").pop().unwrap();
    assert_eq!(callback_update.body["type"], json!(7));
    let content = callback_update.body["data"]["content"].as_str().unwrap();
    assert!(content.contains("Expensive Model Warning"));
    assert!(content.contains("pro costs a lot"));
    let buttons = callback_update.body["data"]["components"][0]["components"]
        .as_array()
        .unwrap();
    assert_eq!(buttons[0]["custom_id"], MODEL_PICKER_EXPENSIVE_CONFIRM);
    assert_eq!(buttons[1]["custom_id"], MODEL_PICKER_EXPENSIVE_CANCEL);
    assert!(
        platform
            .model_picker_state
            .lock()
            .unwrap()
            .contains_key(&message_id)
    );
    // Cancel removes the picker without firing the switch callback.
    assert!(
        platform
            .handle_interaction(
                &component("w3", MODEL_PICKER_EXPENSIVE_CANCEL, json!([])),
                &sender,
            )
            .await
    );
    assert!(calls.lock().unwrap().is_empty());
    assert!(platform.model_picker_state.lock().unwrap().is_empty());

    // Selecting the expensive model again and confirming applies the switch.
    let sent = platform
        .send_model_picker(
            "500",
            &providers,
            "cheap",
            "provider",
            "sess-warn",
            Some(callback.clone()),
            Some(&metadata),
        )
        .await;
    let message_id = sent.message_id.unwrap();
    let component = |id: &str, custom_id: &str, values: Value| {
        json!({
            "id": id, "type": 3, "token": id, "application_id": "1100",
            "data": {"custom_id": custom_id, "component_type": 3, "values": values},
            "channel_id": "500", "guild_id": "700",
            "member": {"user": {"id": "42", "username": "u"}, "roles": []},
            "message": {"id": message_id},
        })
    };
    platform
        .handle_interaction(
            &component("w4", MODEL_PICKER_PROVIDER_SELECT, json!(["provider"])),
            &sender,
        )
        .await;
    platform
        .handle_interaction(
            &component(
                "w5",
                &format!("{MODEL_PICKER_MODEL_SELECT_PREFIX}0"),
                json!(["pro"]),
            ),
            &sender,
        )
        .await;
    assert!(calls.lock().unwrap().is_empty());
    assert!(
        platform
            .handle_interaction(
                &component("w6", MODEL_PICKER_EXPENSIVE_CONFIRM, json!([])),
                &sender,
            )
            .await
    );
    assert_eq!(calls.lock().unwrap().as_slice(), &["pro".to_owned()]);
    assert!(platform.model_picker_state.lock().unwrap().is_empty());
    let decision = platform.interaction_decisions().pop().unwrap();
    assert_eq!(decision["kind"], json!("model_picker"));
    assert_eq!(decision["custom_id"], MODEL_PICKER_EXPENSIVE_CONFIRM);
    assert_eq!(decision["model_id"], json!("pro"));
}

#[tokio::test]
async fn discord_send_multiple_images_batches_ten_and_rejects_empty() {
    let (fake, base) = api_server().await;
    let platform = platform_with_bot(&base);
    let temp = tempfile::tempdir().unwrap();
    let mut images = Vec::new();
    for index in 0..12 {
        let path = temp.path().join(format!("img{index}.png"));
        std::fs::write(&path, b"png-data").unwrap();
        images.push((path.to_string_lossy().into_owned(), format!("alt {index}")));
    }
    let result = Platform::send_multiple_images(&platform, "500", &images, None).await;
    assert!(result.success, "{:?}", result.error);
    let posts = fake.calls("POST", "/messages");
    assert_eq!(posts.len(), 2);
    let first = String::from_utf8_lossy(&posts[0].raw);
    let second = String::from_utf8_lossy(&posts[1].raw);
    assert!(first.contains("alt 0"));
    assert!(first.contains("img0.png"));
    assert!(first.contains("img9.png"));
    assert!(!first.contains("img10.png"));
    assert!(second.contains("img10.png"));
    assert!(second.contains("img11.png"));
    let empty = Platform::send_multiple_images(&platform, "500", &[], None).await;
    assert!(!empty.success);
    assert_eq!(empty.error_kind, Some(SendErrorKind::BadFormat));
    let missing = Platform::send_multiple_images(
        &platform,
        "500",
        &[(
            temp.path()
                .join("missing.png")
                .to_string_lossy()
                .into_owned(),
            String::new(),
        )],
        None,
    )
    .await;
    assert!(!missing.success);
}

#[test]
fn platform_events_normalize_discord_edits_deletes_and_threads() {
    let platform = platform("http://127.0.0.1:1");
    let seen: Arc<Mutex<Vec<(Value, SessionSource)>>> = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&seen);
    let platform = platform.with_platform_event_handler(move |event, source| {
        captured.lock().unwrap().push((event, source));
    });
    // Cache a thread channel and a message author.
    platform.cache_channel(
        &json!({"id": "600", "type": 11, "name": "ops", "parent_id": "500", "guild_id": "900"}),
        None,
        None,
    );
    platform.remember_message_author(&json!({
        "id": "10",
        "channel_id": "600",
        "author": {"id": "200", "username": "ann", "global_name": "Ann Lee", "bot": false},
    }));
    platform.emit_message_edited_event(&json!({
        "id": "10",
        "channel_id": "600",
        "content": "changed",
        "edited_timestamp": "2026-01-02T00:00:00+00:00",
        "author": {"id": "200", "username": "ann", "global_name": "Ann Lee"},
    }));
    platform.emit_message_deleted_event(&json!({"id": "10", "channel_id": "600"}));
    platform.emit_thread_created_event(&json!({
        "id": "601",
        "parent_id": "500",
        "name": "triage",
        "owner_id": "300",
    }));
    platform.emit_thread_renamed_event(
        &json!({"id": "601", "parent_id": "500", "name": "triage-v2", "owner_id": "300"}),
        Some("triage".to_owned()),
    );
    // Bot edits, uncached deletions and no-op renames never fire.
    platform.emit_message_edited_event(&json!({
        "id": "11",
        "channel_id": "600",
        "content": "stream",
        "author": {"id": "1100", "username": "bot", "bot": true},
    }));
    platform.emit_message_deleted_event(&json!({"id": "999", "channel_id": "600"}));
    platform.emit_thread_renamed_event(
        &json!({"id": "601", "parent_id": "500", "name": "triage-v2", "owner_id": "300"}),
        Some("triage-v2".to_owned()),
    );

    let events = seen.lock().unwrap();
    let types: Vec<&str> = events
        .iter()
        .map(|(event, _)| event["event_type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        [
            "message_edited",
            "message_deleted",
            "thread_created",
            "thread_renamed"
        ]
    );
    assert_eq!(events[0].0["platform"], "discord");
    assert_eq!(events[0].0["payload"]["chat_id"], "600");
    assert_eq!(events[0].0["payload"]["thread_id"], "600");
    assert_eq!(events[0].0["payload"]["text"], "changed");
    assert_eq!(
        events[0].0["payload"]["edited_at"],
        "2026-01-02T00:00:00+00:00"
    );
    assert_eq!(events[0].1.user_id.as_deref(), Some("200"));
    assert_eq!(events[0].1.chat_type, ChatType::Thread);
    assert_eq!(events[1].0["payload"]["author_id"], "200");
    assert_eq!(events[2].0["payload"]["name"], "triage");
    assert_eq!(events[2].0["payload"]["owner_id"], "300");
    assert_eq!(events[2].1.user_id.as_deref(), Some("300"));
    assert_eq!(events[3].0["payload"]["old_name"], "triage");
    assert_eq!(events[3].0["payload"]["new_name"], "triage-v2");
}
