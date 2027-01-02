use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::*;

type Failure = (String, u16, Value, Option<String>);

#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    authorized: bool,
    body: Value,
    raw: Vec<u8>,
    content_type: String,
}

#[derive(Default)]
struct FakeMattermost {
    calls: Mutex<Vec<Call>>,
    failures: Mutex<Vec<Failure>>,
    next_id: AtomicU64,
    ws_events: Mutex<VecDeque<String>>,
    ws_auth: Mutex<Vec<Value>>,
}

impl FakeMattermost {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn calls_matching(&self, method: &str, path_part: &str) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| call.method == method && call.path.contains(path_part))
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

async fn handler(
    State(fake): State<Arc<FakeMattermost>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_owned();
    let authorized = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some("Bearer TOKEN");
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let parsed: Value = if content_type.starts_with("multipart/") || body.is_empty() {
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
            Json(json!({"message": "Invalid or expired session"})),
        )
            .into_response();
    }
    let key = format!("{} {path}", method.as_str());
    {
        let mut failures = fake.failures.lock().unwrap();
        if let Some(index) = failures
            .iter()
            .position(|(pattern, ..)| key == *pattern || key.contains(pattern))
        {
            let (_, status, body, retry_after) = failures.remove(index);
            let mut response = (StatusCode::from_u16(status).unwrap(), Json(body)).into_response();
            if let Some(retry_after) = retry_after {
                response
                    .headers_mut()
                    .insert("retry-after", retry_after.parse().unwrap());
            }
            return response;
        }
    }
    if method == Method::GET && path.ends_with("/users/me") {
        return Json(json!({"id": "bot1", "username": "bot"})).into_response();
    }
    if method == Method::GET && path.contains("/posts/") && !path.contains("/patch") {
        let id = path.rsplit('/').next().unwrap_or_default();
        let root = if id == "reply1" { "root1" } else { "" };
        return Json(json!({"id": id, "root_id": root})).into_response();
    }
    if method == Method::POST && path.ends_with("/posts") {
        if parsed.get("root_id").and_then(Value::as_str) == Some("bad-root") {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"message": "Invalid RootId parameter"})),
            )
                .into_response();
        }
        let id = format!("post{}", fake.next_id.fetch_add(1, Ordering::Relaxed));
        return Json(json!({"id": id})).into_response();
    }
    if method == Method::PUT && path.ends_with("/patch") {
        let id = path.split('/').nth(5).unwrap_or("post");
        return Json(json!({"id": id, "message": parsed.get("message")})).into_response();
    }
    if method == Method::DELETE && path.contains("/posts/") && !path.contains("/reactions/") {
        return Json(json!({"status": "OK"})).into_response();
    }
    if method == Method::POST && path.ends_with("/reactions") {
        return Json(
            json!({"post_id": parsed.get("post_id"), "emoji_name": parsed.get("emoji_name")}),
        )
        .into_response();
    }
    if method == Method::DELETE && path.contains("/reactions/") {
        return Json(json!({"status": "OK"})).into_response();
    }
    if method == Method::POST && path.ends_with("/typing") {
        return Json(json!({"status": "OK"})).into_response();
    }
    if method == Method::GET && path.contains("/channels/") {
        return Json(json!({"id": "chan1", "display_name": "General", "type": "O"}))
            .into_response();
    }
    if method == Method::POST && path.ends_with("/files") {
        return Json(json!({
            "file_infos": [{"id": format!("file{}", fake.next_id.fetch_add(1, Ordering::Relaxed))}]
        }))
        .into_response();
    }
    if method == Method::GET && path.ends_with("/info") && path.contains("/files/") {
        return Json(json!({"name": "pic.png", "mime_type": "image/png"})).into_response();
    }
    if method == Method::GET && path.contains("/files/") {
        return (
            [("content-type", "image/png")],
            b"\x89PNG\r\n\x1a\nimg".to_vec(),
        )
            .into_response();
    }
    (StatusCode::NOT_FOUND, Json(json!({"message": "not found"}))).into_response()
}

async fn ws_handler(
    State(fake): State<Arc<FakeMattermost>>,
    upgrade: WebSocketUpgrade,
) -> Response {
    upgrade.on_upgrade(move |socket: WebSocket| async move {
        let mut socket = socket;
        if let Some(Ok(WsMessage::Text(text))) = socket.recv().await
            && let Ok(value) = serde_json::from_str::<Value>(text.as_str())
        {
            fake.ws_auth.lock().unwrap().push(value);
        }
        let events: Vec<String> = {
            let mut queue = fake.ws_events.lock().unwrap();
            queue.drain(..).collect()
        };
        for event in events {
            if socket.send(WsMessage::Text(event.into())).await.is_err() {
                break;
            }
        }
        while socket.recv().await.is_some() {}
    })
}

async fn mattermost_server() -> (Arc<FakeMattermost>, String) {
    let fake = Arc::new(FakeMattermost::default());
    let app = Router::new()
        .route("/api/v4/websocket", get(ws_handler))
        .fallback(any(handler))
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("http://{address}"))
}

fn config(base: &str) -> MattermostConfig {
    MattermostConfig {
        url: base.to_owned(),
        token: "TOKEN".to_owned(),
        ..MattermostConfig::default()
    }
}

fn allow_all_env() -> AuthzEnv {
    Arc::new(|name: &str| {
        (name == "MATTERMOST_ALLOW_ALL_USERS" || name == "GATEWAY_ALLOW_ALL_USERS")
            .then(|| "true".to_owned())
    })
}

fn posted_event(post: Value, channel_type: &str, sender: &str) -> Value {
    json!({
        "event": "posted",
        "data": {
            "post": post.to_string(),
            "channel_type": channel_type,
            "sender_name": format!("@{sender}"),
        }
    })
}

#[test]
fn config_parses_extra_with_env_fallback_and_formatting() {
    let mut extra = BTreeMap::new();
    extra.insert("url".into(), json!("https://mm.example.com/"));
    extra.insert("reply_mode".into(), json!("thread"));
    extra.insert("free_response_channels".into(), json!("c1,c2"));
    let env = |name: &str| match name {
        "MATTERMOST_TOKEN" => Some("ENVTOKEN".to_owned()),
        "MATTERMOST_REQUIRE_MENTION" => Some("false".to_owned()),
        "MATTERMOST_ALLOWED_CHANNELS" => Some("c3".to_owned()),
        _ => None,
    };
    let parsed = MattermostConfig::from_extra(&extra, &env);
    assert_eq!(parsed.url, "https://mm.example.com");
    assert_eq!(parsed.token, "ENVTOKEN");
    assert_eq!(parsed.reply_mode, "thread");
    assert!(!parsed.require_mention);
    assert!(parsed.free_response_channels.contains("c1"));
    assert!(parsed.allowed_channels.contains("c3"));
    assert!(parsed.configured());

    let platform = MattermostPlatform::new(MattermostConfig::default());
    assert!(platform.is_err());
}

#[test]
fn authz_names_allow_configured_users_and_bot_policy() {
    let mut source = SessionSource::new(PlatformId::new("mattermost"), "c1");
    source.user_id = Some("user1".to_owned());
    let names = authz_names();
    let none = |_: &str| None;
    assert!(!crate::authz::is_authorized(&source, &names, None, &none));
    let allowed = |name: &str| (name == "MATTERMOST_ALLOWED_USERS").then(|| "user1".to_owned());
    assert!(crate::authz::is_authorized(&source, &names, None, &allowed));
    let allow_all = |name: &str| (name == "MATTERMOST_ALLOW_ALL_USERS").then(|| "true".to_owned());
    assert!(crate::authz::is_authorized(
        &source, &names, None, &allow_all
    ));
    let mut bot = source.clone();
    bot.is_bot = true;
    assert!(!crate::authz::is_authorized(&bot, &names, None, &allowed));
    let allow_bots = |name: &str| (name == "MATTERMOST_ALLOW_BOTS").then(|| "all".to_owned());
    assert!(crate::authz::is_authorized(&bot, &names, None, &allow_bots));
}

#[tokio::test]
async fn connect_authenticates_and_authz_denial_blocks_no_downloads() {
    let (fake, base) = mattermost_server().await;
    let profile = tempfile::tempdir().unwrap();
    let platform = MattermostPlatform::new(config(&base))
        .unwrap()
        .with_profile(profile.path());
    assert!(platform.connect().await.unwrap());
    assert_eq!(platform.bot_user_id(), "bot1");
    assert!(fake.calls_matching("GET", "/users/me")[0].authorized);

    let event = posted_event(
        json!({
            "id": "p1",
            "user_id": "user1",
            "channel_id": "dm1",
            "message": "see file",
            "file_ids": ["f1"],
        }),
        "D",
        "alice",
    );
    let normalized = platform.normalize_event(&event).await.unwrap();
    assert_eq!(normalized.text, "see file");
    assert!(normalized.media.is_empty());
    assert!(fake.calls_matching("GET", "/files/f1/info").is_empty());

    let bad = MattermostPlatform::new(MattermostConfig {
        url: base.clone(),
        token: "BAD".to_owned(),
        ..MattermostConfig::default()
    })
    .unwrap();
    assert!(bad.connect().await.is_err());
}

#[tokio::test]
async fn inbound_normalization_gating_threads_commands_and_attachments() {
    let (fake, base) = mattermost_server().await;
    let profile = tempfile::tempdir().unwrap();
    let mut settings = config(&base);
    settings.reply_mode = "thread".to_owned();
    let platform = MattermostPlatform::new(settings)
        .unwrap()
        .with_profile(profile.path())
        .with_env(allow_all_env());
    assert!(platform.connect().await.unwrap());

    // DM: no mention required, attachment downloaded/cached.
    let dm = platform
        .normalize_event(&posted_event(
            json!({
                "id": "p1",
                "user_id": "user1",
                "channel_id": "dm1",
                "message": "see file",
                "file_ids": ["f1"],
                "create_at": 1_700_000_000_000i64,
            }),
            "D",
            "alice",
        ))
        .await
        .unwrap();
    assert_eq!(dm.source.chat_type, ChatType::Dm);
    assert_eq!(dm.source.user_name.as_deref(), Some("alice"));
    assert_eq!(dm.message_type, MessageType::Photo);
    assert_eq!(dm.media.len(), 1);
    assert!(std::path::Path::new(&dm.media[0].location).is_file());
    assert_eq!(dm.timestamp, Some(1_700_000_000.0));

    // Duplicate is dropped.
    assert!(
        platform
            .normalize_event(&posted_event(
                json!({"id": "p1", "user_id": "user1", "channel_id": "dm1", "message": "again"}),
                "D",
                "alice",
            ))
            .await
            .is_none()
    );

    // Channel without mention is dropped (require_mention default true).
    assert!(
        platform
            .normalize_event(&posted_event(
                json!({"id": "p2", "user_id": "user1", "channel_id": "chan1", "message": "hello"}),
                "O",
                "alice",
            ))
            .await
            .is_none()
    );
    // Mention strips the bot mention and marks a top-level channel post as a thread root in thread mode.
    let mentioned = platform
        .normalize_event(&posted_event(
            json!({"id": "p3", "user_id": "user1", "channel_id": "chan1", "message": "@bot hello there"}),
            "O",
            "alice",
        ))
        .await
        .unwrap();
    assert_eq!(mentioned.text, "hello there");
    assert_eq!(mentioned.source.chat_type, ChatType::Channel);
    assert_eq!(mentioned.source.thread_id.as_deref(), Some("p3"));

    // Thread reply carries root_id thread and reply metadata.
    let reply = platform
        .normalize_event(&posted_event(
            json!({"id": "p4", "user_id": "user1", "channel_id": "chan1",
                   "message": "@bot reply", "root_id": "root9"}),
            "O",
            "alice",
        ))
        .await
        .unwrap();
    assert_eq!(reply.source.thread_id.as_deref(), Some("root9"));
    assert_eq!(reply.reply_to_message_id.as_deref(), Some("root9"));

    // Leading-space slash command becomes a Command event.
    let command = platform
        .normalize_event(&posted_event(
            json!({"id": "p5", "user_id": "user1", "channel_id": "dm1", "message": "  /new"}),
            "D",
            "alice",
        ))
        .await
        .unwrap();
    assert_eq!(command.text, "/new");
    assert_eq!(command.message_type, MessageType::Command);

    // System posts, own posts and bots are classified/ignored.
    assert!(
        platform
            .normalize_event(&posted_event(
                json!({"id": "p6", "user_id": "user1", "channel_id": "dm1",
                       "message": "joined", "type": "system_join_channel"}),
                "D",
                "alice",
            ))
            .await
            .is_none()
    );
    assert!(
        platform
            .normalize_event(&posted_event(
                json!({"id": "p7", "user_id": "bot1", "channel_id": "dm1", "message": "mine"}),
                "D",
                "bot",
            ))
            .await
            .is_none()
    );
    let peer_bot = platform
        .normalize_event(&posted_event(
            json!({"id": "p8", "user_id": "peerbot", "channel_id": "dm1",
                   "message": "bot msg", "props": {"from_bot": "true"}}),
            "D",
            "peer",
        ))
        .await
        .unwrap();
    assert!(peer_bot.source.is_bot);

    // Free-response / allowed channel gating.
    let mut open_settings = config(&base);
    open_settings.require_mention = true;
    open_settings
        .free_response_channels
        .insert("free1".to_owned());
    open_settings.allowed_channels.insert("free1".to_owned());
    let open = MattermostPlatform::new(open_settings).unwrap();
    assert!(
        open.normalize_event(&posted_event(
            json!({"id": "p9", "user_id": "u", "channel_id": "free1", "message": "free talk"}),
            "O",
            "u",
        ))
        .await
        .is_some()
    );
    assert!(
        open.normalize_event(&posted_event(
            json!({"id": "p10", "user_id": "u", "channel_id": "other", "message": "@bot hi"}),
            "O",
            "u",
        ))
        .await
        .is_none()
    );
    let _ = fake;
}

#[tokio::test]
async fn websocket_listener_authenticates_and_receives_posted_events() {
    let (fake, base) = mattermost_server().await;
    let platform = Arc::new(MattermostPlatform::new(config(&base)).unwrap());
    assert!(platform.connect().await.unwrap());
    fake.ws_events.lock().unwrap().push_back(
        posted_event(
            json!({"id": "ws1", "user_id": "user1", "channel_id": "dm1", "message": "over ws"}),
            "D",
            "alice",
        )
        .to_string(),
    );
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let task = {
        let platform = Arc::clone(&platform);
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(sender, shutdown).await })
    };
    let event = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "over ws");
    assert_eq!(event.source.chat_id, "dm1");
    let auth = fake.ws_auth.lock().unwrap().clone();
    assert!(!auth.is_empty());
    assert_eq!(auth[0]["action"], json!("authentication_challenge"));
    assert_eq!(auth[0]["data"]["token"], json!("TOKEN"));
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
}

#[tokio::test]
async fn outbound_posts_chunks_threads_edits_reactions_typing_and_errors() {
    let (fake, base) = mattermost_server().await;
    let profile = tempfile::tempdir().unwrap();
    let mut settings = config(&base);
    settings.reply_mode = "thread".to_owned();
    let platform = MattermostPlatform::new(settings)
        .unwrap()
        .with_profile(profile.path())
        .with_media_policy(MediaPolicy::from_profile(profile.path()))
        .with_env(allow_all_env());
    assert!(platform.connect().await.unwrap());

    let long = format!(
        "![alt](https://example.com/pic.png)\n{}",
        "word ".repeat(1000)
    );
    let result = platform.send("chan1", &long, Some("reply1"), None).await;
    assert!(result.success, "{result:?}");
    assert!(!result.continuation_message_ids.is_empty());
    let posts = fake.calls_matching("POST", "/posts");
    assert!(posts.len() >= 2);
    for post in &posts {
        assert_eq!(post.body["props"]["disable_mentions"], json!(true));
        assert!(post.body["message"].as_str().unwrap().chars().count() <= MAX_POST_LENGTH);
    }
    assert!(
        posts[0].body["message"]
            .as_str()
            .unwrap()
            .contains("https://example.com/pic.png")
    );
    assert!(
        !posts[0].body["message"]
            .as_str()
            .unwrap()
            .contains("![alt]")
    );
    assert_eq!(posts[0].body["root_id"], json!("root1"));

    // Broken thread root with notify metadata falls back flat with warning.
    let fallback = platform
        .send(
            "chan1",
            "final answer",
            Some("bad-root"),
            Some(&json!({"notify": true})),
        )
        .await;
    assert!(fallback.success, "{fallback:?}");
    let fallback_post = fake.calls_matching("POST", "/posts").pop().unwrap();
    assert!(fallback_post.body.get("root_id").is_none());
    assert!(
        fallback_post.body["message"]
            .as_str()
            .unwrap()
            .contains("thread delivery failed")
    );

    // Edit, delete, reactions, typing.
    let edited = platform.edit_message("chan1", "post1", "**edited**").await;
    assert!(edited.success);
    let patch = fake.calls_matching("PUT", "/patch").pop().unwrap();
    assert_eq!(patch.body["message"], json!("**edited**"));
    assert!(platform.delete_message("chan1", "post1").await);
    assert!(!fake.calls_matching("DELETE", "/posts/post1").is_empty());
    assert!(platform.react("chan1", "post1", "👀").await.success);
    let reaction = fake.calls_matching("POST", "/reactions").pop().unwrap();
    assert_eq!(reaction.body["user_id"], json!("bot1"));
    assert_eq!(reaction.body["post_id"], json!("post1"));
    assert_eq!(reaction.body["emoji_name"], json!("👀"));
    assert!(
        platform
            .remove_reaction("chan1", "post1", "👀")
            .await
            .success
    );
    assert!(!fake.calls_matching("DELETE", "/reactions/").is_empty());
    platform.send_typing("chan1").await.unwrap();
    assert!(!fake.calls_matching("POST", "/typing").is_empty());
    let info = platform.chat_info("chan1").await;
    assert_eq!(info["name"], json!("General"));
    assert_eq!(info["type"], json!("channel"));

    // Rate-limit mapping.
    fake.fail(
        "POST ",
        429,
        json!({"message": "Too many requests"}),
        Some("9"),
    );
    let limited = platform.send("dm1", "hello", None, None).await;
    assert_eq!(limited.error_kind, Some(SendErrorKind::RateLimited));
    assert_eq!(limited.retry_after_secs, Some(9.0));
}

#[tokio::test]
async fn outbound_media_policy_upload_and_ssrf_fallback() {
    let (fake, base) = mattermost_server().await;
    let profile = tempfile::tempdir().unwrap();
    let platform = MattermostPlatform::new(config(&base))
        .unwrap()
        .with_profile(profile.path())
        .with_media_policy(MediaPolicy::from_profile(profile.path()))
        .with_env(allow_all_env());
    assert!(platform.connect().await.unwrap());

    let blocked = profile.path().join(".env");
    std::fs::write(&blocked, "SECRET=1\n").unwrap();
    let denied = platform
        .send_media(
            "chan1",
            &MediaAttachment {
                kind: MessageType::Document,
                location: profile.path().join(".env").to_string_lossy().into_owned(),
                mime_type: Some("text/plain".to_owned()),
                file_name: Some("hosts".to_owned()),
            },
            Some("caption"),
        )
        .await;
    assert!(!denied.success);
    assert_eq!(denied.error_kind, Some(SendErrorKind::Forbidden));

    let file = profile.path().join("pic.png");
    std::fs::write(&file, b"\x89PNG\r\n\x1a\nimg").unwrap();
    let sent = platform
        .send_media(
            "chan1",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: file.to_string_lossy().into_owned(),
                mime_type: Some("image/png".to_owned()),
                file_name: Some("pic.png".to_owned()),
            },
            Some("look"),
        )
        .await;
    assert!(sent.success, "{sent:?}");
    let upload = fake.calls_matching("POST", "/files").pop().unwrap();
    assert!(upload.authorized);
    assert!(upload.content_type.starts_with("multipart/form-data"));
    assert!(String::from_utf8_lossy(&upload.raw).contains("chan1"));
    let with_file = fake.calls_matching("POST", "/posts").pop().unwrap();
    assert!(
        with_file.body["file_ids"][0]
            .as_str()
            .unwrap()
            .starts_with("file")
    );
    assert_eq!(with_file.body["message"], json!("look"));

    // Unsafe remote URL falls back to a text link instead of fetching internals.
    let fallback = platform
        .send_media(
            "chan1",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: "http://169.254.169.254/latest/meta-data".to_owned(),
                mime_type: Some("image/png".to_owned()),
                file_name: None,
            },
            Some("image"),
        )
        .await;
    assert!(fallback.success);
    let text_post = fake.calls_matching("POST", "/posts").pop().unwrap();
    assert!(
        text_post.body["message"]
            .as_str()
            .unwrap()
            .contains("http://169.254.169.254/latest/meta-data")
    );
}

#[tokio::test]
async fn registry_entry_and_delivery_target_wire_mattermost() {
    let registry = crate::registry::PlatformRegistry::with_builtin();
    let entry = registry.get("mattermost").unwrap();
    assert_eq!(entry.authz, authz_names());
    assert_eq!(
        entry.required_env,
        vec!["MATTERMOST_URL".to_owned(), "MATTERMOST_TOKEN".to_owned()]
    );
    let mut block = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    block
        .extra
        .insert("url".into(), json!("https://mm.example.com"));
    block.extra.insert("token".into(), json!("TOKEN"));
    let adapter = registry.create_adapter("mattermost", &block).unwrap();
    assert_eq!(adapter.id(), PlatformId::new("mattermost"));
    assert_eq!(adapter.capabilities().length_unit, LengthUnit::Chars);

    let known = |name: &str| matches!(name, "mattermost" | "signal" | "telegram");
    let target = crate::delivery::DeliveryTarget::parse("mattermost:chan1:root9", None, known);
    assert_eq!(target.platform.as_str(), "mattermost");
    assert_eq!(target.chat_id.as_deref(), Some("chan1"));
    assert_eq!(target.thread_id.as_deref(), Some("root9"));
    assert_eq!(target.to_target_string(), "mattermost:chan1:root9");
}

#[tokio::test]
async fn multiple_images_batch_posts_five_file_chunks_with_captions() {
    let (fake, base) = mattermost_server().await;
    let dir = tempfile::tempdir().unwrap();
    let platform = MattermostPlatform::new(config(&base)).unwrap();
    let mut images = Vec::new();
    for index in 0..6 {
        let path = dir.path().join(format!("pic{index}.png"));
        std::fs::write(&path, b"\x89PNG\r\n\x1a\nimg").unwrap();
        images.push((
            format!("file://{}", path.display()),
            format!("caption {index}"),
        ));
    }
    let result = platform.send_multiple_images("chan1", &images, None).await;
    assert!(result.success, "{result:?}");
    assert_eq!(fake.calls_matching("POST", "/files").len(), 6);
    let posts = fake.calls_matching("POST", "/posts");
    assert_eq!(posts.len(), 2, "{posts:?}");
    assert_eq!(posts[0].body["file_ids"].as_array().unwrap().len(), 5);
    assert_eq!(
        posts[0].body["message"],
        json!("caption 0\ncaption 1\ncaption 2\ncaption 3\ncaption 4")
    );
    assert_eq!(posts[1].body["file_ids"].as_array().unwrap().len(), 1);
    assert_eq!(posts[1].body["message"], json!("caption 5"));

    let empty = platform.send_multiple_images("chan1", &[], None).await;
    assert!(!empty.success);
    assert_eq!(empty.error_kind, Some(SendErrorKind::BadFormat));
    let missing = platform
        .send_multiple_images(
            "chan1",
            &[(
                format!("file://{}", dir.path().join("missing.png").display()),
                "gone".to_owned(),
            )],
            None,
        )
        .await;
    assert!(!missing.success);
}

#[tokio::test]
async fn per_channel_prompts_resolve_on_mattermost_posts() {
    let (_fake, base) = mattermost_server().await;
    let mut settings = config(&base);
    settings.require_mention = false;
    let platform = MattermostPlatform::new(settings)
        .unwrap()
        .with_extra(BTreeMap::from([(
            "channel_prompts".to_owned(),
            json!({"dm1": "Direct prompt", "chan1": "Channel prompt"}),
        )]))
        .with_env(allow_all_env());
    let dm = platform
        .normalize_event(&posted_event(
            json!({"id": "p1", "user_id": "user1", "channel_id": "dm1", "message": "hi"}),
            "D",
            "alice",
        ))
        .await
        .unwrap();
    assert_eq!(dm.channel_prompt.as_deref(), Some("Direct prompt"));
    let channel = platform
        .normalize_event(&posted_event(
            json!({"id": "p2", "user_id": "user1", "channel_id": "chan1", "message": "hi"}),
            "O",
            "alice",
        ))
        .await
        .unwrap();
    assert_eq!(channel.channel_prompt.as_deref(), Some("Channel prompt"));
    let other = platform
        .normalize_event(&posted_event(
            json!({"id": "p3", "user_id": "user1", "channel_id": "other", "message": "hi"}),
            "O",
            "alice",
        ))
        .await
        .unwrap();
    assert_eq!(other.channel_prompt, None);
}
