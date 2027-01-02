use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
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

use super::*;

#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    query: Option<String>,
    authorized: bool,
    body: Value,
    raw: Vec<u8>,
    content_type: String,
}

#[derive(Default)]
struct FakeMatrix {
    calls: Mutex<Vec<Call>>,
    syncs: Mutex<VecDeque<Value>>,
    failures: Mutex<Vec<(String, u16, Value)>>,
    next_id: AtomicU64,
    next_sync: AtomicU64,
}

impl FakeMatrix {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn calls_matching(&self, method: &str, path_part: &str) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| call.method == method && call.path.contains(path_part))
            .collect()
    }

    fn fail(&self, needle: &str, status: u16, body: Value) {
        self.failures
            .lock()
            .unwrap()
            .push((needle.to_owned(), status, body));
    }
}

async fn handler(
    State(fake): State<Arc<FakeMatrix>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_owned();
    let query = uri.query().map(str::to_owned);
    let authorized = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some("Bearer TOKEN");
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let parsed: Value = if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    fake.calls.lock().unwrap().push(Call {
        method: method.as_str().to_owned(),
        path: path.clone(),
        query: query.clone(),
        authorized,
        body: parsed.clone(),
        raw: body.to_vec(),
        content_type: content_type.clone(),
    });
    if !path.ends_with("/login") && !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"errcode": "M_UNKNOWN_TOKEN", "error": "Unknown access token"})),
        )
            .into_response();
    }
    let key = format!(
        "{} {}?{}",
        method.as_str(),
        path,
        query.as_deref().unwrap_or("")
    );
    {
        let mut failures = fake.failures.lock().unwrap();
        if let Some(index) = failures
            .iter()
            .position(|(needle, _, _)| key.contains(needle) || path.contains(needle))
        {
            let (_, status, body) = failures.remove(index);
            return (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response();
        }
    }
    if method == Method::GET && path.ends_with("/account/whoami") {
        return axum::Json(json!({"user_id": "@bot:example.org", "device_id": "DEV"}))
            .into_response();
    }
    if method == Method::POST && path.ends_with("/login") {
        if parsed["password"] == json!("pass") {
            return axum::Json(json!({
                "user_id": "@bot:example.org",
                "access_token": "TOKEN",
                "device_id": "DEV",
            }))
            .into_response();
        }
        return (
            StatusCode::FORBIDDEN,
            axum::Json(json!({"errcode": "M_FORBIDDEN", "error": "Invalid password"})),
        )
            .into_response();
    }
    if method == Method::GET && path.ends_with("/sync") {
        let mut payload = fake
            .syncs
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| json!({"rooms": {"join": {}}, "account_data": {"events": []}}));
        if payload.get("next_batch").is_none()
            && let Some(object) = payload.as_object_mut()
        {
            object.insert(
                "next_batch".to_owned(),
                json!(format!(
                    "s{}",
                    fake.next_sync.fetch_add(1, Ordering::Relaxed)
                )),
            );
        }
        if fake.syncs.lock().unwrap().is_empty() && payload["rooms"]["join"] == json!({}) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        return axum::Json(payload).into_response();
    }
    if method == Method::POST && path.ends_with("/upload") {
        return axum::Json(json!({"content_uri": "mxc://example.org/up1"})).into_response();
    }
    if method == Method::GET && path.contains("/media/download/") {
        if path.contains("encpic") {
            return (
                [("content-type", "image/png")],
                b"enc:\x89PNG\r\n\x1a\nplain".to_vec(),
            )
                .into_response();
        }
        return (
            [("content-type", "image/png")],
            b"\x89PNG\r\n\x1a\nmxc".to_vec(),
        )
            .into_response();
    }
    if method == Method::PUT && path.contains("/send/") {
        let id = fake.next_id.fetch_add(1, Ordering::Relaxed);
        return axum::Json(json!({"event_id": format!("$evt{id}")})).into_response();
    }
    if method == Method::PUT && path.contains("/redact/") {
        return axum::Json(json!({"event_id": "$redacted"})).into_response();
    }
    if method == Method::PUT && path.contains("/typing/") {
        return axum::Json(json!({})).into_response();
    }
    if method == Method::POST && path.contains("/join/") {
        return axum::Json(json!({"room_id": path.split("/join/").nth(1)})).into_response();
    }
    if method == Method::GET && path.contains("/account_data/m.direct") {
        return axum::Json(json!({})).into_response();
    }
    if method == Method::PUT && path.contains("/account_data/m.direct") {
        return axum::Json(json!({})).into_response();
    }
    (
        StatusCode::NOT_FOUND,
        axum::Json(json!({"errcode": "M_NOT_FOUND", "error": "not found"})),
    )
        .into_response()
}

async fn matrix_server() -> (Arc<FakeMatrix>, String) {
    let fake = Arc::new(FakeMatrix::default());
    let app = Router::new()
        .fallback(any(handler))
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("http://{address}"))
}

fn config(base: &str) -> MatrixConfig {
    let mut config = MatrixConfig::new(base, "TOKEN");
    config.user_id = "@bot:example.org".to_owned();
    config.sync_timeout_ms = 0;
    config
}

fn options<'a>(is_dm: bool, bot: &'a str) -> MatrixNormalizeOptions<'a> {
    MatrixNormalizeOptions {
        is_dm,
        bot_user_id: bot,
        require_mention: true,
        thread_require_mention: false,
        free_response: is_dm,
        auto_thread: true,
        session_scope: "auto",
        process_notices: false,
    }
}

fn message_event_json(room_id: &str, event: Value) -> Value {
    json!({"room_id": room_id, "event": event})
}

fn sync_for_room(room_id: &str, members: &[&str], events: Vec<Value>) -> Value {
    let state: Vec<Value> = members
        .iter()
        .map(|member| {
            json!({
                "type": "m.room.member",
                "state_key": member,
                "sender": member,
                "content": {"membership": "join"},
            })
        })
        .collect();
    json!({
        "next_batch": "s1",
        "account_data": {"events": []},
        "rooms": {"join": {room_id: {
            "state": {"events": state},
            "timeline": {"events": events},
        }}},
    })
}

#[test]
fn config_parses_extra_and_env_fallback() {
    let mut extra = BTreeMap::new();
    extra.insert("homeserver".into(), json!("https://matrix.example/"));
    extra.insert("user_id".into(), json!("@bot:example.org"));
    extra.insert("require_mention".into(), json!(false));
    extra.insert("max_message_length".into(), json!(12345));
    extra.insert("allowed_rooms".into(), json!("!a:example,!b:example"));
    let env = |name: &str| match name {
        "MATRIX_ACCESS_TOKEN" => Some("TOK".to_owned()),
        "MATRIX_PASSWORD" => Some("SECRET".to_owned()),
        _ => None,
    };
    let parsed = MatrixConfig::from_extra(&extra, &env);
    assert_eq!(parsed.homeserver, "https://matrix.example");
    assert_eq!(parsed.access_token, "TOK");
    assert_eq!(parsed.password, "SECRET");
    assert_eq!(parsed.max_message_length, 12345);
    assert!(!parsed.require_mention);
    assert!(parsed.allowed_rooms.contains("!a:example"));
    assert!(parsed.allowed_rooms.contains("!b:example"));
    assert!(parsed.authenticated());
    assert!(MatrixPlatform::new(MatrixConfig::default()).is_err());
}

#[test]
fn inbound_text_reply_thread_mention_and_media_normalization() {
    let dm = json!({
        "event_id": "$m1",
        "type": "m.room.message",
        "sender": "@alice:example.org",
        "origin_server_ts": 1_700_000_000_000i64,
        "content": {"msgtype": "m.text", "body": "hello"},
    });
    let event = message_event("!dm:example.org", &dm, &options(true, "@bot:example.org")).unwrap();
    assert_eq!(event.text, "hello");
    assert_eq!(event.source.chat_id, "!dm:example.org");
    assert_eq!(event.source.chat_type, ChatType::Dm);
    assert_eq!(event.source.user_id.as_deref(), Some("@alice:example.org"));
    assert_eq!(event.source.user_name.as_deref(), Some("alice"));
    assert_eq!(event.message_id.as_deref(), Some("$m1"));
    assert_eq!(event.timestamp, Some(1_700_000_000.0));

    // Group without mention is dropped under require_mention.
    let group_msg = json!({
        "event_id": "$g1", "type": "m.room.message", "sender": "@alice:example.org",
        "content": {"msgtype": "m.text", "body": "no mention"},
    });
    assert!(
        message_event(
            "!room:example.org",
            &group_msg,
            &options(false, "@bot:example.org")
        )
        .is_none()
    );

    // Mention is accepted and stripped; auto-thread uses the event id.
    let mentioned = json!({
        "event_id": "$g2", "type": "m.room.message", "sender": "@alice:example.org",
        "content": {
            "msgtype": "m.text",
            "body": "@bot:example.org hi there",
            "m.mentions": {"user_ids": ["@bot:example.org"]},
        },
    });
    let event = message_event(
        "!room:example.org",
        &mentioned,
        &options(false, "@bot:example.org"),
    )
    .unwrap();
    assert_eq!(event.text, "hi there");
    assert_eq!(event.source.thread_id.as_deref(), Some("$g2"));
    assert_eq!(
        event.source.parent_chat_id.as_deref(),
        Some("!room:example.org")
    );

    // Real thread root is preserved.
    let threaded = json!({
        "event_id": "$g3", "type": "m.room.message", "sender": "@alice:example.org",
        "content": {
            "msgtype": "m.text",
            "body": "@bot:example.org in thread",
            "m.relates_to": {"rel_type": "m.thread", "event_id": "$root"},
        },
    });
    let event = message_event(
        "!room:example.org",
        &threaded,
        &options(false, "@bot:example.org"),
    )
    .unwrap();
    assert_eq!(event.source.thread_id.as_deref(), Some("$root"));
    assert_eq!(event.text, "in thread");

    // Reply fallback quote block is stripped into reply_to_text, reply id is kept.
    let reply = json!({
        "event_id": "$m2", "type": "m.room.message", "sender": "@alice:example.org",
        "content": {
            "msgtype": "m.text",
            "body": "> <@alice:example.org> earlier\n\nreply body",
            "m.relates_to": {"m.in_reply_to": {"event_id": "$m1"}},
        },
    });
    let event = message_event(
        "!dm:example.org",
        &reply,
        &options(true, "@bot:example.org"),
    )
    .unwrap();
    assert_eq!(event.text, "reply body");
    assert_eq!(event.reply_to_message_id.as_deref(), Some("$m1"));
    assert_eq!(
        event.reply_to_text.as_deref(),
        Some("<@alice:example.org> earlier")
    );

    // Media: mxc URL becomes an attachment; filename-like body becomes empty text.
    let media = json!({
        "event_id": "$m3", "type": "m.room.message", "sender": "@alice:example.org",
        "content": {
            "msgtype": "m.image", "body": "photo.png", "url": "mxc://example.org/pic",
            "info": {"mimetype": "image/png", "size": 12},
        },
    });
    let event = message_event(
        "!dm:example.org",
        &media,
        &options(true, "@bot:example.org"),
    )
    .unwrap();
    assert_eq!(event.message_type, MessageType::Photo);
    assert_eq!(event.text, "");
    assert_eq!(event.media[0].location, "mxc://example.org/pic");
    assert_eq!(event.media[0].mime_type.as_deref(), Some("image/png"));
    assert_eq!(event.media[0].file_name.as_deref(), Some("photo.png"));

    // Edit, notice, own message are skipped.
    let edited = json!({
        "event_id": "$e1", "type": "m.room.message", "sender": "@alice:example.org",
        "content": {"msgtype": "m.text", "body": "* new", "m.relates_to": {"rel_type": "m.replace", "event_id": "$m1"}},
    });
    assert!(
        message_event(
            "!dm:example.org",
            &edited,
            &options(true, "@bot:example.org")
        )
        .is_none()
    );
    let notice = json!({
        "event_id": "$n1", "type": "m.room.message", "sender": "@alice:example.org",
        "content": {"msgtype": "m.notice", "body": "bot notice"},
    });
    assert!(
        message_event(
            "!dm:example.org",
            &notice,
            &options(true, "@bot:example.org")
        )
        .is_none()
    );
    let own = json!({
        "event_id": "$o1", "type": "m.room.message", "sender": "@bot:example.org",
        "content": {"msgtype": "m.text", "body": "echo"},
    });
    assert!(message_event("!dm:example.org", &own, &options(true, "@bot:example.org")).is_none());

    // Typed `!command` maps to `/command`; command bypasses group mention gating.
    let command = json!({
        "event_id": "$c1", "type": "m.room.message", "sender": "@alice:example.org",
        "content": {"msgtype": "m.text", "body": "!new"},
    });
    let event = message_event(
        "!room:example.org",
        &command,
        &options(false, "@bot:example.org"),
    )
    .unwrap();
    assert_eq!(event.text, "/new");
    assert_eq!(event.message_type, MessageType::Command);
    let _ = message_event_json("!room:example.org", command);
}

#[test]
fn sync_parses_rooms_dm_detection_and_reply_lookup() {
    let sync = json!({
        "account_data": {"events": [
            {"type": "m.direct", "content": {"@alice:example.org": ["!dm:example.org"]}}
        ]},
        "rooms": {"join": {
            "!dm:example.org": {
                "state": {"events": [
                    {"type": "m.room.member", "state_key": "@bot:example.org", "content": {"membership": "join"}},
                    {"type": "m.room.member", "state_key": "@alice:example.org", "content": {"membership": "join"}},
                ]},
                "timeline": {"events": [
                    {"event_id": "$m1", "type": "m.room.message", "sender": "@alice:example.org",
                     "content": {"msgtype": "m.text", "body": "first"}},
                    {"event_id": "$m2", "type": "m.room.message", "sender": "@alice:example.org",
                     "content": {"msgtype": "m.text", "body": "response",
                                 "m.relates_to": {"m.in_reply_to": {"event_id": "$m1"}}}},
                ]},
            },
            "!room:example.org": {
                "state": {"events": [
                    {"type": "m.room.member", "state_key": "@bot:example.org", "content": {"membership": "join"}},
                    {"type": "m.room.member", "state_key": "@alice:example.org", "content": {"membership": "join"}},
                    {"type": "m.room.member", "state_key": "@bob:example.org", "content": {"membership": "join"}},
                ]},
                "timeline": {"events": [
                    {"event_id": "$g0", "type": "m.room.message", "sender": "@alice:example.org",
                     "content": {"msgtype": "m.text", "body": "unmentioned chatter"}},
                    {"event_id": "$g1", "type": "m.room.message", "sender": "@alice:example.org",
                     "content": {"msgtype": "m.text", "body": "@bot:example.org ping",
                                 "m.mentions": {"user_ids": ["@bot:example.org"]}}},
                ]},
            },
        }},
    });
    let events = parse_sync(
        &sync,
        "@bot:example.org",
        &config("http://x"),
        &BTreeMap::new(),
    );
    let find = |id: &str| {
        events
            .iter()
            .find(|event| event.message_id.as_deref() == Some(id))
            .cloned()
    };
    let first = find("$m1").unwrap();
    assert_eq!(first.source.chat_type, ChatType::Dm);
    let response = find("$m2").unwrap();
    assert_eq!(response.reply_to_message_id.as_deref(), Some("$m1"));
    assert_eq!(response.reply_to_text.as_deref(), Some("first"));
    assert!(find("$g0").is_none());
    let ping = find("$g1").unwrap();
    assert_eq!(ping.source.chat_type, ChatType::Group);
    assert_eq!(ping.text, "ping");
    assert_eq!(events.len(), 3);
}

#[test]
fn authz_names_deny_unknown_and_allow_configured_users() {
    let mut source = SessionSource::new(PlatformId::new("matrix"), "!room:example.org");
    source.user_id = Some("@alice:example.org".to_owned());
    source.chat_type = ChatType::Group;
    let names = authz_names();
    let none = |_: &str| None;
    assert!(!crate::authz::is_authorized(&source, &names, None, &none));
    let allowed =
        |name: &str| (name == "MATRIX_ALLOWED_USERS").then(|| "@bob:example.org".to_owned());
    assert!(!crate::authz::is_authorized(
        &source, &names, None, &allowed
    ));
    let allowed =
        |name: &str| (name == "MATRIX_ALLOWED_USERS").then(|| "@alice:example.org".to_owned());
    assert!(crate::authz::is_authorized(&source, &names, None, &allowed));
    let allow_all = |name: &str| (name == "MATRIX_ALLOW_ALL_USERS").then(|| "yes".to_owned());
    assert!(crate::authz::is_authorized(
        &source, &names, None, &allow_all
    ));
}

#[tokio::test]
async fn connect_authenticates_with_token_or_password_and_surfaces_auth_errors() {
    let (fake, base) = matrix_server().await;
    let platform = MatrixPlatform::new(config(&base)).unwrap();
    assert!(platform.connect().await.unwrap());
    assert_eq!(platform.user_id().as_deref(), Some("@bot:example.org"));
    assert!(fake.calls_matching("GET", "/account/whoami")[0].authorized);

    let mut password_config = config(&base);
    password_config.access_token.clear();
    password_config.user_id = "@bot:example.org".to_owned();
    password_config.password = "pass".to_owned();
    let password_platform = MatrixPlatform::new(password_config).unwrap();
    assert!(password_platform.connect().await.unwrap());
    let login = fake.calls_matching("POST", "/login").pop().unwrap();
    assert_eq!(login.body["identifier"]["user"], json!("@bot:example.org"));
    assert_eq!(login.body["password"], json!("pass"));
    assert_eq!(
        password_platform.user_id().as_deref(),
        Some("@bot:example.org")
    );

    let mut bad = config(&base);
    bad.access_token = "BAD".to_owned();
    let bad_platform = MatrixPlatform::new(bad).unwrap();
    let error = bad_platform.connect().await.unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("rejected the access token"), "{text}");
    assert!(!text.contains("BAD"));
}

#[tokio::test]
async fn listen_syncs_events_dedupes_and_caches_media() {
    let (fake, base) = matrix_server().await;
    let profile = tempfile::tempdir().unwrap();
    let platform = Arc::new(
        MatrixPlatform::new(config(&base))
            .unwrap()
            .with_profile(profile.path())
            .with_allow_private_urls(true),
    );
    assert!(platform.connect().await.unwrap());
    let sync = sync_for_room(
        "!dm:example.org",
        &["@bot:example.org", "@alice:example.org"],
        vec![
            json!({"event_id": "$m1", "type": "m.room.message", "sender": "@alice:example.org",
                   "content": {"msgtype": "m.text", "body": "hello matrix"}}),
            json!({"event_id": "$m2", "type": "m.room.message", "sender": "@alice:example.org",
                   "content": {"msgtype": "m.image", "body": "pic.png", "url": "mxc://example.org/pic",
                               "info": {"mimetype": "image/png"}}}),
        ],
    );
    fake.syncs.lock().unwrap().extend([sync.clone(), sync]);
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(sender, shutdown).await })
    };
    let first = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.text, "hello matrix");
    let second = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.message_type, MessageType::Photo);
    let cached = PathBuf::from(&second.media[0].location);
    assert!(cached.is_file(), "{}", cached.display());
    assert!(cached.starts_with(profile.path().join("cache/images")));
    assert_eq!(std::fs::read(&cached).unwrap(), b"\x89PNG\r\n\x1a\nmxc");
    // Wait until the duplicate sync has been consumed; dedup must prevent another delivery.
    for _ in 0..100 {
        if fake.calls_matching("GET", "/sync").len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(150), receiver.recv())
            .await
            .is_err()
    );
    let sync_calls = fake.calls_matching("GET", "/sync");
    assert!(sync_calls.len() >= 2);
    assert!(
        sync_calls[0]
            .query
            .as_deref()
            .unwrap()
            .contains("timeout=0")
    );
    assert!(sync_calls[1].query.as_deref().unwrap().contains("since=s1"));
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), listener)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn outbound_send_chunks_with_threads_edits_reactions_typing_and_errors() {
    let (fake, base) = matrix_server().await;
    let mut cfg = config(&base);
    cfg.max_message_length = 500;
    let platform = MatrixPlatform::new(cfg).unwrap();
    assert!(platform.connect().await.unwrap());
    let long = "x".repeat(1200);
    let sent = platform
        .send(
            "!room:example.org",
            &long,
            Some("$reply"),
            Some(&json!({"thread_id": "$root"})),
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let sends = fake.calls_matching("PUT", "/send/m.room.message/");
    assert!(sends.len() >= 3);
    assert!(sends.iter().all(|call| call.authorized));
    assert!(sends[0].path.contains("%21room%3Aexample.org"));
    for call in &sends {
        let body = call.body["body"].as_str().unwrap();
        assert!(body.len() <= 500, "chunk was {} bytes", body.len());
        assert_eq!(call.body["m.relates_to"]["rel_type"], json!("m.thread"));
        assert_eq!(call.body["m.relates_to"]["event_id"], json!("$root"));
    }
    assert_eq!(
        sends[0].body["m.relates_to"]["m.in_reply_to"]["event_id"],
        json!("$reply")
    );
    assert!(sends[1].body["m.relates_to"]["m.in_reply_to"]["event_id"] == json!("$root"));
    assert_eq!(sent.continuation_message_ids.len(), sends.len() - 1);

    let edited = platform
        .edit_message("!room:example.org", "$m1", "new text")
        .await;
    assert!(edited.success);
    let edit = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .pop()
        .unwrap();
    assert_eq!(edit.body["msgtype"], json!("m.text"));
    assert_eq!(edit.body["body"], json!("* new text"));
    assert_eq!(edit.body["m.new_content"]["body"], json!("new text"));
    assert_eq!(edit.body["m.relates_to"]["rel_type"], json!("m.replace"));
    assert_eq!(edit.body["m.relates_to"]["event_id"], json!("$m1"));

    let reaction = platform.react("!room:example.org", "$m1", "👀").await;
    assert!(reaction.success);
    let react_call = fake
        .calls_matching("PUT", "/send/m.reaction/")
        .pop()
        .unwrap();
    assert_eq!(
        react_call.body["m.relates_to"]["rel_type"],
        json!("m.annotation")
    );
    assert_eq!(react_call.body["m.relates_to"]["event_id"], json!("$m1"));
    assert_eq!(react_call.body["m.relates_to"]["key"], json!("👀"));
    assert!(
        platform
            .remove_reaction("!room:example.org", "$m1", "👀")
            .await
            .success
    );
    let redact = fake.calls_matching("PUT", "/redact/").pop().unwrap();
    assert_eq!(redact.body["reason"], json!("reaction removed"));
    assert!(platform.delete_message("!room:example.org", "$m1").await);
    platform.send_typing("!room:example.org").await.unwrap();
    let typing = fake.calls_matching("PUT", "/typing/").pop().unwrap();
    assert_eq!(typing.body["typing"], json!(true));

    // Lifecycle reactions: 👀 on start, redact + ✅ on success.
    let mut event = message_event(
        "!room:example.org",
        &json!({"event_id": "$life", "type": "m.room.message", "sender": "@alice:example.org",
                "content": {"msgtype": "m.text", "body": "hi"}}),
        &options(true, "@bot:example.org"),
    )
    .unwrap();
    event.message_id = Some("$life".to_owned());
    platform.on_processing_start(&event).await;
    assert_eq!(
        fake.calls_matching("PUT", "/send/m.reaction/")
            .pop()
            .unwrap()
            .body["m.relates_to"]["key"],
        json!("👀")
    );
    platform.on_processing_complete(&event, true).await;
    assert_eq!(
        fake.calls_matching("PUT", "/send/m.reaction/")
            .pop()
            .unwrap()
            .body["m.relates_to"]["key"],
        json!("✅")
    );
    assert!(!fake.calls_matching("PUT", "/redact/").is_empty());

    // Errors map from Matrix errcode/status.
    fake.fail(
        "/send/m.room.message/",
        429,
        json!({"errcode": "M_LIMIT_EXCEEDED", "error": "slow down", "retry_after_ms": 1500}),
    );
    let limited = platform
        .send("!room:example.org", "retry", None, None)
        .await;
    assert_eq!(limited.error_kind, Some(SendErrorKind::RateLimited));
    assert_eq!(limited.retry_after_secs, Some(1.5));
    fake.fail(
        "/send/m.room.message/",
        403,
        json!({"errcode": "M_FORBIDDEN", "error": "not allowed"}),
    );
    let forbidden = platform.send("!room:example.org", "x", None, None).await;
    assert_eq!(forbidden.error_kind, Some(SendErrorKind::Forbidden));
    fake.fail(
        "/send/m.room.message/",
        500,
        json!({"errcode": "M_UNKNOWN", "error": "boom"}),
    );
    let transient = platform.send("!room:example.org", "x", None, None).await;
    assert_eq!(transient.error_kind, Some(SendErrorKind::Transient));
}

#[tokio::test]
async fn outbound_media_policy_upload_and_inbound_download() {
    let (fake, base) = matrix_server().await;
    let profile = tempfile::tempdir().unwrap();
    let secret = profile.path().join(".env");
    std::fs::write(&secret, b"SECRET=1").unwrap();
    let platform = MatrixPlatform::new(config(&base))
        .unwrap()
        .with_profile(profile.path())
        .with_media_policy(MediaPolicy::from_profile(profile.path()))
        .with_allow_private_urls(true);
    assert!(platform.connect().await.unwrap());

    let blocked = platform
        .send_media(
            "!room:example.org",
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
    assert!(fake.calls_matching("POST", "/upload").is_empty());

    let cache = profile.path().join("cache/images");
    std::fs::create_dir_all(&cache).unwrap();
    let image = cache.join("ok.png");
    std::fs::write(&image, b"png-bytes").unwrap();
    let uploaded = platform
        .send_media_with(
            "!room:example.org",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: image.to_string_lossy().into_owned(),
                mime_type: Some("image/png".into()),
                file_name: Some("ok.png".into()),
            },
            Some("caption"),
            Some("$reply"),
            Some(&json!({"thread_id": "$root"})),
        )
        .await;
    assert!(uploaded.success, "{:?}", uploaded.error);
    let upload = fake.calls_matching("POST", "/upload").pop().unwrap();
    assert!(upload.authorized);
    assert!(upload.query.as_deref().unwrap().contains("filename=ok.png"));
    assert_eq!(upload.content_type, "image/png");
    assert_eq!(upload.raw, b"png-bytes");
    let send = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .pop()
        .unwrap();
    assert_eq!(send.body["msgtype"], json!("m.image"));
    assert_eq!(send.body["url"], json!("mxc://example.org/up1"));
    assert_eq!(send.body["body"], json!("caption"));
    assert_eq!(send.body["info"]["mimetype"], json!("image/png"));
    assert_eq!(send.body["m.relates_to"]["event_id"], json!("$root"));

    // Inbound mxc download caches through the authenticated media endpoint.
    let mut event = message_event(
        "!room:example.org",
        &json!({"event_id": "$m1", "type": "m.room.message", "sender": "@alice:example.org",
                "content": {"msgtype": "m.image", "body": "pic.png",
                            "url": "mxc://example.org/pic",
                            "info": {"mimetype": "image/png"}}}),
        &options(true, "@bot:example.org"),
    )
    .unwrap();
    platform.cache_event_media(&mut event).await;
    let cached = PathBuf::from(&event.media[0].location);
    assert!(cached.is_file(), "{}", cached.display());
    assert!(cached.starts_with(profile.path().join("cache/images")));
    assert_eq!(std::fs::read(&cached).unwrap(), b"\x89PNG\r\n\x1a\nmxc");
    let download = fake
        .calls_matching("GET", "/media/download/example.org/pic")
        .pop()
        .unwrap();
    assert!(download.authorized);
}

#[test]
fn registry_entry_delivery_ledger_and_target_parse() {
    let registry = crate::registry::PlatformRegistry::with_builtin();
    let entry = registry.get("matrix").unwrap();
    assert_eq!(entry.authz, authz_names());
    let mut config_block = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    config_block
        .extra
        .insert("homeserver".into(), json!("https://matrix.example"));
    config_block
        .extra
        .insert("access_token".into(), json!("TOK"));
    config_block
        .extra
        .insert("user_id".into(), json!("@bot:example.org"));
    let adapter = registry.create_adapter("matrix", &config_block).unwrap();
    assert_eq!(adapter.id(), PlatformId::new("matrix"));
    assert_eq!(adapter.capabilities().length_unit, LengthUnit::Bytes);

    let known = |name: &str| matches!(name, "matrix" | "whatsapp_cloud" | "telegram");
    let target =
        crate::delivery::DeliveryTarget::parse("matrix:!room:example.org:$root", None, known);
    assert_eq!(target.platform.as_str(), "matrix");
    assert_eq!(target.chat_id.as_deref(), Some("!room:example.org"));
    assert_eq!(target.thread_id.as_deref(), Some("$root"));

    let temporary = tempfile::tempdir().unwrap();
    let ledger = hermes_sqlite::SqliteDeliveryLedger::open(temporary.path().to_owned());
    let router = crate::delivery::DeliveryRouter::with_ledger(ledger.clone());
    let request = crate::delivery::CronDeliveryRequest {
        execution_id: "exec-matrix",
        job_id: "job-matrix",
        session_key: "sess-matrix",
        content: "hello",
        adapter_profile: None,
        targets: &[target],
    };
    let results = router.deliver_cron(
        &request,
        |target, _content| crate::delivery::DeliveryResult {
            target: target.to_target_string(),
            success: true,
            message_id: Some("$evt".to_owned()),
            error: None,
        },
        100.0,
    );
    assert!(results[0].result.success);
    let rows = ledger.list().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].platform.as_deref(), Some("matrix"));
    assert_eq!(rows[0].chat_id.as_deref(), Some("!room:example.org"));
    assert_eq!(rows[0].state, hermes_sqlite::DeliveryState::Delivered);
}

#[test]
fn outbound_html_sanitizer_and_room_identity_helpers() {
    let html = markdown_to_matrix_html("**bold** $x^2$ [x](javascript:alert(1))");
    assert!(html.contains("<strong>bold</strong>"));
    assert!(html.contains("data-mx-maths=\"x^2\""));
    assert!(!html.contains("<a href=\"javascript"));
    let clean = sanitize_matrix_html("<script>alert(1)</script><b onclick=\"evil()\">ok</b>");
    assert!(!clean.contains("script") && !clean.contains("onclick"));
    assert!(clean.contains("<b>ok</b>"));

    let sync = json!({
        "rooms": {
            "join": {
                "!room:example.org": {
                    "state": {"events": [
                        {"type": "m.room.name", "state_key": "", "content": {"name": "Team Room"}},
                        {"type": "m.room.canonical_alias", "state_key": "", "content": {"alias": "#team:example.org"}},
                        {"type": "m.room.member", "state_key": "@bot:example.org", "content": {"membership": "join"}},
                        {"type": "m.room.member", "state_key": "@alice:example.org", "content": {"membership": "join"}},
                        {"type": "m.room.member", "state_key": "@bob:example.org", "content": {"membership": "join"}},
                    ]},
                    "timeline": {"events": [
                        {"event_id": "$g1", "type": "m.room.message", "sender": "@alice:example.org",
                         "content": {"msgtype": "m.text", "body": "@bot:example.org hi", "m.mentions": {"user_ids": ["@bot:example.org"]}}},
                    ]},
                },
                "!unnamed:example.org": {
                    "state": {"events": [
                        {"type": "m.room.member", "state_key": "@bot:example.org", "content": {"membership": "join"}},
                        {"type": "m.room.member", "state_key": "@alice:example.org", "content": {"membership": "join"}},
                    ]},
                    "timeline": {"events": []},
                },
            },
            "invite": {
                "!invited:example.org": {
                    "invite_state": {"events": [
                        {"type": "m.room.member", "state_key": "@bot:example.org", "sender": "@alice:example.org",
                         "content": {"membership": "invite", "is_direct": true}},
                        {"type": "m.room.member", "state_key": "@alice:example.org", "sender": "@alice:example.org",
                         "content": {"membership": "join"}},
                    ]},
                },
            },
        },
    });
    let events = parse_sync(
        &sync,
        "@bot:example.org",
        &config("http://x"),
        &BTreeMap::new(),
    );
    assert_eq!(events[0].source.chat_name.as_deref(), Some("Team Room"));
    assert_eq!(
        room_display_name(&sync, "!room:example.org").as_deref(),
        Some("Team Room")
    );
    assert_eq!(room_display_name(&sync, "!unnamed:example.org"), None);
    assert_eq!(
        pending_invites(&sync, "@bot:example.org"),
        vec![MatrixInvite {
            room_id: "!invited:example.org".to_owned(),
            inviter: "@alice:example.org".to_owned(),
            is_direct: true,
        }]
    );
    assert!(pending_invites(&sync, "").is_empty());
}

#[tokio::test]
async fn outbound_html_formats_messages_and_edits() {
    let (fake, base) = matrix_server().await;
    let platform = MatrixPlatform::new(config(&base)).unwrap();
    assert!(platform.connect().await.unwrap());
    let sent = platform
        .send(
            "!room:example.org",
            "**bold** and [docs](https://example.com)",
            None,
            None,
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let call = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .pop()
        .unwrap();
    assert_eq!(call.body["format"], json!("org.matrix.custom.html"));
    assert_eq!(
        call.body["formatted_body"],
        json!("<strong>bold</strong> and <a href=\"https://example.com\">docs</a>")
    );
    assert_eq!(
        call.body["body"],
        json!("**bold** and [docs](https://example.com)")
    );

    // Plain text keeps the legacy body-only content.
    assert!(
        platform
            .send("!room:example.org", "plain text", None, None)
            .await
            .success
    );
    let plain = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .pop()
        .unwrap();
    assert!(plain.body.get("format").is_none());
    assert!(plain.body.get("formatted_body").is_none());

    let edited = platform
        .edit_message("!room:example.org", "$m1", "**new**")
        .await;
    assert!(edited.success);
    let edit = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .pop()
        .unwrap();
    assert_eq!(edit.body["format"], json!("org.matrix.custom.html"));
    assert_eq!(edit.body["formatted_body"], json!("* <strong>new</strong>"));
    assert_eq!(
        edit.body["m.new_content"]["formatted_body"],
        json!("<strong>new</strong>")
    );
}

#[tokio::test]
async fn invite_auto_join_is_authorized_and_records_direct_room() {
    let (fake, base) = matrix_server().await;
    let platform = MatrixPlatform::new(config(&base))
        .unwrap()
        .with_env(Arc::new(|name: &str| {
            (name == "MATRIX_ALLOWED_USERS").then(|| "@alice:example.org".to_owned())
        }));
    assert!(platform.connect().await.unwrap());
    let sync = json!({
        "next_batch": "s1",
        "rooms": {
            "join": {},
            "invite": {
                "!allowed:example.org": {"invite_state": {"events": [
                    {"type": "m.room.member", "state_key": "@bot:example.org", "sender": "@alice:example.org",
                     "content": {"membership": "invite", "is_direct": true}},
                ]}},
                "!denied:example.org": {"invite_state": {"events": [
                    {"type": "m.room.member", "state_key": "@bot:example.org", "sender": "@mallory:example.org",
                     "content": {"membership": "invite"}},
                ]}},
            },
        },
    });
    fake.syncs.lock().unwrap().push_back(sync);
    let (sender, _receiver) = mpsc::channel(4);
    platform.run_sync_once(None, &sender).await.unwrap();
    let joins = fake.calls_matching("POST", "/join/");
    assert_eq!(joins.len(), 1);
    assert!(joins[0].path.contains("%21allowed%3Aexample.org"));
    assert!(joins[0].authorized);
    let puts = fake.calls_matching("PUT", "/account_data/m.direct");
    assert_eq!(puts.len(), 1);
    assert_eq!(
        puts[0].body["@alice:example.org"],
        json!(["!allowed:example.org"])
    );

    // Disabling auto-join via extra leaves invites untouched.
    let (fake, base) = matrix_server().await;
    let mut extra = BTreeMap::new();
    extra.insert("auto_join_invites".into(), json!(false));
    let platform = MatrixPlatform::new(config(&base))
        .unwrap()
        .with_extra(extra)
        .with_env(Arc::new(|name: &str| {
            (name == "MATRIX_ALLOW_ALL_USERS").then(|| "true".to_owned())
        }));
    assert!(platform.connect().await.unwrap());
    fake.syncs.lock().unwrap().push_back(json!({
        "next_batch": "s1",
        "rooms": {"join": {}, "invite": {
            "!allowed:example.org": {"invite_state": {"events": [
                {"type": "m.room.member", "state_key": "@bot:example.org", "sender": "@alice:example.org",
                 "content": {"membership": "invite"}},
            ]}},
        }},
    }));
    let (sender, _receiver) = mpsc::channel(4);
    platform.run_sync_once(None, &sender).await.unwrap();
    assert!(fake.calls_matching("POST", "/join/").is_empty());
}

#[tokio::test]
async fn reaction_approval_prompt_resolves_live_waiter_and_refuses_outsider() {
    let (fake, base) = matrix_server().await;
    let platform = Arc::new(
        MatrixPlatform::new(config(&base))
            .unwrap()
            .with_env(Arc::new(|name: &str| {
                (name == "MATRIX_ALLOWED_USERS").then(|| "@alice:example.org".to_owned())
            })),
    );
    assert!(platform.connect().await.unwrap());
    let registry = Arc::new(crate::approval::ApprovalRegistry::default());
    platform.attach_approval_registry(registry.clone());
    let request_id = registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-m",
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
        request_id: request_id.clone(),
        session_key: "sess-m".to_owned(),
        command: "rm -rf /tmp/x".to_owned(),
        description: Some("cleanup".to_owned()),
        allow_once: true,
        allow_session: true,
        allow_permanent: true,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    let sent =
        crate::platform::Platform::send_approval(&*platform, "!room:example.org", &card, None)
            .await;
    assert!(sent.success, "{:?}", sent.error);
    let prompt_event = sent.message_id.clone().expect("approval prompt event id");
    let prompt_call = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .pop()
        .unwrap();
    let body = prompt_call.body["body"].as_str().unwrap();
    assert!(body.contains("rm -rf /tmp/x"));
    assert!(body.contains("cleanup"));
    assert!(body.contains('✅') && body.contains('❌'));
    let seeded: Vec<String> = fake
        .calls_matching("PUT", "/send/m.reaction/")
        .into_iter()
        .filter_map(|call| call.body["m.relates_to"]["key"].as_str().map(str::to_owned))
        .collect();
    for emoji in ["✅", "🌀", "♾️", "❌"] {
        assert!(seeded.iter().any(|key| key == emoji), "missing {emoji}");
    }
    let waiter = {
        let registry = registry.clone();
        let request_id = request_id.clone();
        tokio::spawn(async move {
            registry
                .wait_for_request(&request_id, Some(Duration::from_secs(2)), None)
                .await
        })
    };
    let sync = json!({
        "next_batch": "s-react",
        "rooms": {"join": {"!room:example.org": {"timeline": {"events": [
            {"event_id": "$r-mallory", "type": "m.reaction", "sender": "@mallory:example.org",
             "content": {"m.relates_to": {"rel_type": "m.annotation", "event_id": prompt_event, "key": "✅"}}},
            {"event_id": "$r-alice", "type": "m.reaction", "sender": "@alice:example.org",
             "content": {"m.relates_to": {"rel_type": "m.annotation", "event_id": prompt_event, "key": "✅"}}},
        ]}}}},
    });
    fake.syncs.lock().unwrap().push_back(sync);
    let (sender, _receiver) = mpsc::channel(4);
    platform.run_sync_once(None, &sender).await.unwrap();
    assert!(registry.get_pending(&request_id).is_none());
    let outcome = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            outcome,
            crate::approval::ApprovalWait::Resolved(hermes_runtime::approval::PromptChoice::Once)
        ),
        "{outcome:?}"
    );
    let refusal = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .into_iter()
        .find(|call| {
            call.body["body"]
                .as_str()
                .is_some_and(|text| text.contains("not authorized"))
        });
    assert!(refusal.is_some(), "outsider reaction must be refused");
    assert!(
        fake.calls_matching("PUT", "/redact/").len() >= 4,
        "bot reaction controls must be redacted after resolution"
    );
    assert!(
        platform.approval_prompts.lock().unwrap().is_empty(),
        "resolved prompt must be removed"
    );

    // Retirement on timeout/cancel redacts remaining controls and posts the notice.
    let second = registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-m",
        tool_name: "terminal",
        description: "second command",
        allow_once: true,
        allow_session: false,
        allow_permanent: false,
        smart_denied: false,
        authority: crate::approval::ApprovalAuthority::default(),
        source: None,
    });
    let second_card = crate::approval::ApprovalCard {
        request_id: second.clone(),
        session_key: "sess-m".to_owned(),
        command: "second command".to_owned(),
        description: None,
        allow_once: true,
        allow_session: false,
        allow_permanent: false,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    assert!(
        crate::platform::Platform::send_approval(
            &*platform,
            "!room:example.org",
            &second_card,
            None
        )
        .await
        .success
    );
    crate::platform::Platform::retire_approval_card(
        &*platform,
        &second,
        crate::approval::APPROVAL_CANCELLED_NOTICE,
    )
    .await;
    assert!(platform.approval_prompts.lock().unwrap().is_empty());
    let notice = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .into_iter()
        .find(|call| {
            call.body["body"]
                .as_str()
                .is_some_and(|text| text.contains(crate::approval::APPROVAL_CANCELLED_NOTICE))
        });
    assert!(notice.is_some());
}

async fn run_reaction_sync(
    platform: &MatrixPlatform,
    fake: &FakeMatrix,
    events: Vec<Value>,
    batch: &str,
) {
    fake.syncs.lock().unwrap().push_back(json!({
        "next_batch": batch,
        "rooms": {"join": {"!room:example.org": {"timeline": {"events": events}}}},
    }));
    let (sender, _receiver) = mpsc::channel(8);
    platform.run_sync_once(None, &sender).await.unwrap();
}

fn reaction_event(id: &str, sender: &str, target: &str, key: &str) -> Value {
    json!({
        "event_id": id,
        "type": "m.reaction",
        "sender": sender,
        "content": {"m.relates_to": {"rel_type": "m.annotation", "event_id": target, "key": key}},
    })
}

#[tokio::test]
async fn reaction_model_picker_resolves_callback_enforces_requester_auth_and_redacts() {
    let (fake, base) = matrix_server().await;
    let platform = Arc::new(
        MatrixPlatform::new(config(&base))
            .unwrap()
            .with_env(Arc::new(|name: &str| {
                (name == "MATRIX_ALLOWED_USERS")
                    .then(|| "@alice:example.org,@bob:example.org".to_owned())
            })),
    );
    assert!(platform.connect().await.unwrap());
    let calls = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
    let callback_calls = calls.clone();
    let callback: ModelSelectedCallback = Arc::new(move |room, model, provider| {
        let calls = callback_calls.clone();
        Box::pin(async move {
            calls.lock().unwrap().push((room, model, provider));
            Ok("✅ Model switched".to_owned())
        })
    });
    let providers = vec![
        json!({
            "slug": "p1", "name": "Provider One",
            "models": ["p1/a", "p1/b"],
            "model_labels": {"p1/b": "3×"},
            "plan_line": "Plan limit 50% used",
        }),
        json!({"slug": "p2", "name": "Provider Two", "models": ["p2/c"]}),
    ];
    let result = platform
        .send_model_picker(
            "!room:example.org",
            &providers,
            "p1/a",
            "p1",
            "sess-1",
            Some(callback),
            Some(&json!({"requester_user_id": "@alice:example.org"})),
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let prompt_event = result.message_id.clone().unwrap();
    let prompt_call = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .pop()
        .unwrap();
    let body = prompt_call.body["body"].as_str().unwrap();
    assert!(body.contains(MODEL_PICKER_TITLE));
    assert!(body.contains("Current model: `p1/a`"));
    assert!(body.contains("Provider: Provider One"));
    assert!(body.contains("⚠️ Plan limit 50% used"));
    assert!(body.contains(&format!(
        "{} `p1/a` — Provider One",
        MATRIX_MODEL_PICKER_REACTIONS[0]
    )));
    assert!(body.contains(&format!(
        "{} `p1/b` — Provider One · 3×",
        MATRIX_MODEL_PICKER_REACTIONS[1]
    )));
    assert!(body.contains(&format!(
        "{} `p2/c` — Provider Two",
        MATRIX_MODEL_PICKER_REACTIONS[2]
    )));
    let seeded: Vec<String> = fake
        .calls_matching("PUT", "/send/m.reaction/")
        .into_iter()
        .filter_map(|call| call.body["m.relates_to"]["key"].as_str().map(str::to_owned))
        .collect();
    for emoji in MATRIX_MODEL_PICKER_REACTIONS.iter().take(3) {
        assert!(seeded.contains(&(*emoji).to_owned()));
    }

    run_reaction_sync(
        &platform,
        &fake,
        vec![
            reaction_event(
                "$r1",
                "@mallory:example.org",
                &prompt_event,
                MATRIX_MODEL_PICKER_REACTIONS[0],
            ),
            reaction_event(
                "$r2",
                "@bob:example.org",
                &prompt_event,
                MATRIX_MODEL_PICKER_REACTIONS[0],
            ),
            reaction_event("$r3", "@alice:example.org", &prompt_event, "✅"),
        ],
        "s-refuse",
    )
    .await;
    assert!(
        platform
            .picker_prompts
            .lock()
            .unwrap()
            .contains_key(&prompt_event)
    );
    let bodies: Vec<String> = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .into_iter()
        .filter_map(|call| call.body["body"].as_str().map(str::to_owned))
        .collect();
    assert!(
        bodies
            .iter()
            .any(|text| text == picker::PICKER_UNAUTHORIZED)
    );
    assert!(
        bodies
            .iter()
            .any(|text| text == picker::PICKER_NOT_REQUESTER)
    );
    assert!(
        bodies
            .iter()
            .any(|text| text == picker::PICKER_INVALID_MODEL_REACTION)
    );

    run_reaction_sync(
        &platform,
        &fake,
        vec![reaction_event(
            "$r4",
            "@alice:example.org",
            &prompt_event,
            MATRIX_MODEL_PICKER_REACTIONS[1],
        )],
        "s-resolve",
    )
    .await;
    assert!(platform.picker_prompts.lock().unwrap().is_empty());
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[(
            "!room:example.org".to_owned(),
            "p1/b".to_owned(),
            "p1".to_owned()
        )]
    );
    let confirmation = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .into_iter()
        .find(|call| call.body["body"].as_str() == Some("✅ Model switched"));
    assert!(confirmation.is_some());
    assert!(
        fake.calls_matching("PUT", "/redact/").len() >= 3,
        "seeded model reactions are redacted after resolution"
    );
    // A duplicate tap after resolution is ignored and never re-fires the callback.
    run_reaction_sync(
        &platform,
        &fake,
        vec![reaction_event(
            "$r5",
            "@alice:example.org",
            &prompt_event,
            MATRIX_MODEL_PICKER_REACTIONS[1],
        )],
        "s-dupe",
    )
    .await;
    assert_eq!(calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn reaction_choice_picker_reports_callback_errors_and_expires_lazily() {
    let (fake, base) = matrix_server().await;
    let platform = Arc::new(
        MatrixPlatform::new(config(&base))
            .unwrap()
            .with_env(Arc::new(|name: &str| {
                (name == "MATRIX_ALLOWED_USERS").then(|| "@alice:example.org".to_owned())
            })),
    );
    assert!(platform.connect().await.unwrap());
    let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let callback_calls = calls.clone();
    let callback: ChoiceSelectedCallback = Arc::new(move |room, value| {
        let calls = callback_calls.clone();
        Box::pin(async move {
            calls.lock().unwrap().push((room, value.clone()));
            if value == "high" {
                Err("reasoning backend unavailable".to_owned())
            } else {
                Ok(format!("Reasoning set to {value}"))
            }
        })
    });
    let choices = vec![
        json!({"value": "low", "label": "Low", "is_current": true}),
        json!({"value": "high", "label": "High"}),
    ];
    let result = platform
        .send_choice_picker(
            "!room:example.org",
            "Reasoning effort",
            &choices,
            "sess-2",
            Some(callback.clone()),
            None,
        )
        .await;
    assert!(result.success);
    let prompt_event = result.message_id.clone().unwrap();
    let prompt_body = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .pop()
        .unwrap()
        .body["body"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(prompt_body.contains("Reasoning effort"));
    assert!(prompt_body.contains("Low ← current"));
    assert!(prompt_body.contains("High"));

    run_reaction_sync(
        &platform,
        &fake,
        vec![reaction_event(
            "$rc1",
            "@alice:example.org",
            &prompt_event,
            MATRIX_CHOICE_PICKER_REACTIONS[1],
        )],
        "s-choice-error",
    )
    .await;
    assert!(platform.picker_prompts.lock().unwrap().is_empty());
    assert!(
        fake.calls_matching("PUT", "/redact/").len() >= 2,
        "choice picker controls are redacted after resolution"
    );
    let failed = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .into_iter()
        .find(|call| {
            call.body["body"].as_str().is_some_and(|text| {
                text.contains("Failed to apply selection: reasoning backend unavailable")
            })
        });
    assert!(failed.is_some(), "callback error must be reported");
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[("!room:example.org".to_owned(), "high".to_owned())]
    );

    // Empty choice lists fail closed without posting a prompt.
    let empty = platform
        .send_choice_picker(
            "!room:example.org",
            "Nothing",
            &[],
            "sess-2",
            Some(callback),
            None,
        )
        .await;
    assert!(!empty.success);
    assert_eq!(empty.error_kind, Some(SendErrorKind::BadFormat));

    // Lazy expiry: a zero timeout makes the prompt immediately stale; the callback never fires.
    let expiring = MatrixPlatform::new(config(&base))
        .unwrap()
        .with_picker_timeout(Duration::ZERO)
        .with_env(Arc::new(|name: &str| {
            (name == "MATRIX_ALLOWED_USERS").then(|| "@alice:example.org".to_owned())
        }));
    assert!(expiring.connect().await.unwrap());
    let called = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let called_clone = called.clone();
    let expiring_callback: ChoiceSelectedCallback = Arc::new(move |_room, _value| {
        let called = called_clone.clone();
        Box::pin(async move {
            called.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok("should not run".to_owned())
        })
    });
    let expiring_result = expiring
        .send_choice_picker(
            "!room:example.org",
            "Stale",
            &choices,
            "sess-3",
            Some(expiring_callback),
            None,
        )
        .await;
    assert!(expiring_result.success);
    let stale_event = expiring_result.message_id.unwrap();
    run_reaction_sync(
        &expiring,
        &fake,
        vec![reaction_event(
            "$rc2",
            "@alice:example.org",
            &stale_event,
            MATRIX_CHOICE_PICKER_REACTIONS[0],
        )],
        "s-choice-expired",
    )
    .await;
    assert!(expiring.picker_prompts.lock().unwrap().is_empty());
    assert_eq!(called.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert!(
        fake.calls_matching("PUT", "/redact/").len() >= 4,
        "expired choice picker controls are redacted"
    );
}

#[tokio::test]
async fn reaction_approval_requester_binding_can_be_relaxed_by_config() {
    let (fake, base) = matrix_server().await;
    let platform = Arc::new(
        MatrixPlatform::new(config(&base))
            .unwrap()
            .with_env(Arc::new(|name: &str| {
                (name == "MATRIX_ALLOWED_USERS")
                    .then(|| "@alice:example.org,@bob:example.org".to_owned())
            })),
    );
    assert!(platform.connect().await.unwrap());
    let registry = Arc::new(crate::approval::ApprovalRegistry::default());
    platform.attach_approval_registry(registry.clone());
    let request_id = registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-approval",
        tool_name: "terminal",
        description: "who may answer",
        allow_once: true,
        allow_session: false,
        allow_permanent: false,
        smart_denied: false,
        authority: crate::approval::ApprovalAuthority::default(),
        source: None,
    });
    let card = crate::approval::ApprovalCard {
        request_id: request_id.clone(),
        session_key: "sess-approval".to_owned(),
        command: "echo hi".to_owned(),
        description: None,
        allow_once: true,
        allow_session: false,
        allow_permanent: false,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    let sent = crate::platform::Platform::send_approval(
        &*platform,
        "!room:example.org",
        &card,
        Some(&json!({"requester_user_id": "@alice:example.org"})),
    )
    .await;
    assert!(sent.success);
    let prompt_event = sent.message_id.unwrap();
    run_reaction_sync(
        &platform,
        &fake,
        vec![reaction_event(
            "$ra1",
            "@bob:example.org",
            &prompt_event,
            "✅",
        )],
        "s-approval-requester",
    )
    .await;
    assert!(registry.get_pending(&request_id).is_some());
    let refusal = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .into_iter()
        .find(|call| call.body["body"].as_str() == Some(picker::PICKER_NOT_REQUESTER));
    assert!(refusal.is_some());
    run_reaction_sync(
        &platform,
        &fake,
        vec![reaction_event(
            "$ra2",
            "@alice:example.org",
            &prompt_event,
            "✅",
        )],
        "s-approval-requester-ok",
    )
    .await;
    assert!(registry.get_pending(&request_id).is_none());
}

#[tokio::test]
async fn send_multiple_images_uploads_each_image_with_position_captions() {
    let (fake, base) = matrix_server().await;
    let platform = MatrixPlatform::new(config(&base)).unwrap();
    assert!(platform.connect().await.unwrap());
    let temp = tempfile::tempdir().unwrap();
    let mut images = Vec::new();
    for name in ["one.png", "two.png"] {
        let path = temp.path().join(name);
        std::fs::write(&path, b"png-bytes").unwrap();
        images.push((
            format!("file://{}", path.to_string_lossy()),
            name.to_owned(),
        ));
    }
    let result = crate::platform::Platform::send_multiple_images(
        &platform,
        "!room:example.org",
        &images,
        Some(&json!({"thread_id": "$root"})),
    )
    .await;
    assert!(result.success, "{:?}", result.error);
    assert_eq!(fake.calls_matching("POST", "/upload").len(), 2);
    let sends = fake.calls_matching("PUT", "/send/m.room.message/");
    assert_eq!(sends.len(), 2);
    assert_eq!(sends[0].body["msgtype"], json!("m.image"));
    assert_eq!(sends[0].body["body"], json!("one.png (1/2)"));
    assert_eq!(sends[0].body["m.relates_to"]["rel_type"], json!("m.thread"));
    assert_eq!(sends[1].body["body"], json!("two.png (2/2)"));
    let empty =
        crate::platform::Platform::send_multiple_images(&platform, "!room:example.org", &[], None)
            .await;
    assert!(!empty.success);
    assert_eq!(empty.error_kind, Some(SendErrorKind::BadFormat));
}

#[tokio::test]
async fn catch_up_window_resumes_saved_cursor_and_replays_offline_events_once() {
    let (fake, base) = matrix_server().await;
    let profile = tempfile::tempdir().unwrap();
    let now = 1_800_000_000.0_f64;
    let user = "@bot:example.org";
    super::catch_up::save_checkpoint(profile.path(), user, "s0", now - 120.0).unwrap();
    let mut cfg = config(&base);
    cfg.catch_up_window_seconds = 3600;
    let platform = Arc::new(
        MatrixPlatform::new(cfg.clone())
            .unwrap()
            .with_profile(profile.path())
            .with_clock_secs(move || now)
            .with_catch_up_retry_delays(Vec::new()),
    );
    assert!(platform.connect().await.unwrap());
    let event = |index: usize, age: f64| {
        json!({
            "event_id": format!("$e{index}"),
            "type": "m.room.message",
            "sender": "@alice:example.org",
            "origin_server_ts": ((now - age) * 1000.0) as i64,
            "content": {"msgtype": "m.text", "body": format!("hello {index}")},
        })
    };
    let sync = sync_for_room(
        "!dm:example.org",
        &["@bot:example.org", "@alice:example.org"],
        vec![event(0, 60.0), event(1, 3601.0), event(2, 60.0)],
    );
    fake.syncs.lock().unwrap().push_back(sync);
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let platform_listen = platform.clone();
    let shutdown_listen = shutdown.clone();
    let listener =
        tokio::spawn(async move { platform_listen.listen(sender, shutdown_listen).await });
    let first = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.text, "hello 0");
    let second = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.text, "hello 2");
    assert!(
        tokio::time::timeout(Duration::from_millis(120), receiver.recv())
            .await
            .is_err(),
        "event outside the catch-up window must stay dropped"
    );
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), listener)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let calls = fake.calls_matching("GET", "/sync");
    let first_query = calls[0].query.as_deref().unwrap();
    assert!(first_query.contains("since=s0"), "{first_query}");
    assert!(first_query.contains("full_state=true"), "{first_query}");
    let (resumed_token, saved_at) =
        super::catch_up::load_since(profile.path(), user).expect("checkpoint updated");
    assert_ne!(resumed_token, "s0");
    assert_eq!(saved_at, now);

    // Second start resumes from the persisted cursor and replays none of the already-seen events.
    let before = fake.calls_matching("GET", "/sync").len();
    let mut sync2 = sync_for_room(
        "!dm:example.org",
        &["@bot:example.org", "@alice:example.org"],
        vec![event(0, 60.0), event(2, 60.0)],
    );
    sync2["next_batch"] = json!("s2");
    fake.syncs.lock().unwrap().push_back(sync2);
    let platform2 = Arc::new(
        MatrixPlatform::new(cfg)
            .unwrap()
            .with_profile(profile.path())
            .with_clock_secs(move || now)
            .with_catch_up_retry_delays(Vec::new()),
    );
    assert!(platform2.connect().await.unwrap());
    let (sender2, mut receiver2) = mpsc::channel(8);
    let shutdown2 = CancellationToken::new();
    let platform_listen2 = platform2.clone();
    let shutdown_listen2 = shutdown2.clone();
    let listener2 =
        tokio::spawn(async move { platform_listen2.listen(sender2, shutdown_listen2).await });
    assert!(
        tokio::time::timeout(Duration::from_millis(180), receiver2.recv())
            .await
            .is_err()
    );
    shutdown2.cancel();
    tokio::time::timeout(Duration::from_secs(2), listener2)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let calls2 = fake.calls_matching("GET", "/sync");
    let resumed_query = calls2[before].query.as_deref().unwrap();
    assert!(
        resumed_query.contains(&format!("since={resumed_token}")),
        "{resumed_query}"
    );
    assert!(resumed_query.contains("full_state=true"), "{resumed_query}");
    let (after_second, _) = super::catch_up::load_since(profile.path(), user).unwrap();
    assert_ne!(after_second, resumed_token);
}

#[tokio::test]
async fn catch_up_rate_limit_keeps_cursor_and_mixed_retry_recovers() {
    let (fake, base) = matrix_server().await;
    let profile = tempfile::tempdir().unwrap();
    let now = 1_800_000_000.0_f64;
    let user = "@bot:example.org";
    super::catch_up::save_checkpoint(profile.path(), user, "s0", now - 120.0).unwrap();
    let checkpoint_before =
        std::fs::read(super::catch_up::checkpoint_path(profile.path())).unwrap();
    for _ in 0..4 {
        fake.fail(
            "/sync",
            429,
            json!({"errcode": "M_LIMIT_EXCEEDED", "error": "slow down", "retry_after_ms": 100}),
        );
    }
    let mut cfg = config(&base);
    cfg.catch_up_window_seconds = 3600;
    let throttled = Arc::new(
        MatrixPlatform::new(cfg.clone())
            .unwrap()
            .with_profile(profile.path())
            .with_clock_secs(move || now)
            .with_catch_up_retry_delays(vec![Duration::ZERO, Duration::ZERO, Duration::ZERO]),
    );
    assert!(throttled.connect().await.unwrap());
    let (sender, _receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let error = tokio::time::timeout(Duration::from_secs(2), throttled.listen(sender, shutdown))
        .await
        .unwrap()
        .unwrap_err()
        .to_string();
    assert!(error.contains("rate-limited"), "{error}");
    assert_eq!(
        std::fs::read(super::catch_up::checkpoint_path(profile.path())).unwrap(),
        checkpoint_before,
        "a throttled catch-up must keep the saved cursor byte-for-byte"
    );
    let throttled_calls = fake.calls_matching("GET", "/sync");
    assert_eq!(throttled_calls.len(), 4);
    assert!(
        throttled_calls
            .iter()
            .all(|call| call.query.as_deref().unwrap().contains("since=s0"))
    );

    // Mixed 429/502 failures retry on the same cursor and then deliver the offline message.
    for (status, body) in [
        (
            429,
            json!({"errcode": "M_LIMIT_EXCEEDED", "error": "slow down"}),
        ),
        (502, json!({"error": "bad gateway"})),
        (502, json!({"error": "bad gateway again"})),
    ] {
        fake.fail("/sync", status, body);
    }
    let mut sync = sync_for_room(
        "!dm:example.org",
        &["@bot:example.org", "@alice:example.org"],
        vec![json!({
            "event_id": "$offline",
            "type": "m.room.message",
            "sender": "@alice:example.org",
            "origin_server_ts": ((now - 30.0) * 1000.0) as i64,
            "content": {"msgtype": "m.text", "body": "offline hello"},
        })],
    );
    sync["next_batch"] = json!("s1");
    fake.syncs.lock().unwrap().push_back(sync);
    let before = fake.calls_matching("GET", "/sync").len();
    let retried = Arc::new(
        MatrixPlatform::new(cfg)
            .unwrap()
            .with_profile(profile.path())
            .with_clock_secs(move || now)
            .with_catch_up_retry_delays(vec![Duration::ZERO, Duration::ZERO, Duration::ZERO]),
    );
    assert!(retried.connect().await.unwrap());
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let platform_listen = retried.clone();
    let shutdown_listen = shutdown.clone();
    let listener =
        tokio::spawn(async move { platform_listen.listen(sender, shutdown_listen).await });
    let delivered = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(delivered.text, "offline hello");
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), listener)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let calls = fake.calls_matching("GET", "/sync");
    assert!(calls.len() >= before + 4);
    for call in &calls[before..before + 4] {
        assert!(
            call.query.as_deref().unwrap().contains("since=s0"),
            "retries must ride out on the same saved cursor"
        );
    }
    assert_eq!(
        super::catch_up::load_since(profile.path(), user),
        Some(("s1".to_owned(), now))
    );
}

#[tokio::test]
async fn catch_up_rejected_cursor_falls_back_to_tokenless_sync() {
    let (fake, base) = matrix_server().await;
    let profile = tempfile::tempdir().unwrap();
    let now = 1_800_000_000.0_f64;
    let user = "@bot:example.org";
    super::catch_up::save_checkpoint(profile.path(), user, "s0", now - 120.0).unwrap();
    fake.fail(
        "/sync",
        400,
        json!({"errcode": "M_UNKNOWN_POS", "error": "unknown since token"}),
    );
    let mut cfg = config(&base);
    cfg.catch_up_window_seconds = 3600;
    let platform = Arc::new(
        MatrixPlatform::new(cfg)
            .unwrap()
            .with_profile(profile.path())
            .with_clock_secs(move || now)
            .with_catch_up_retry_delays(vec![Duration::ZERO]),
    );
    assert!(platform.connect().await.unwrap());
    let mut sync = sync_for_room(
        "!dm:example.org",
        &["@bot:example.org", "@alice:example.org"],
        vec![json!({
            "event_id": "$fresh",
            "type": "m.room.message",
            "sender": "@alice:example.org",
            "origin_server_ts": (now * 1000.0) as i64,
            "content": {"msgtype": "m.text", "body": "fresh hello"},
        })],
    );
    sync["next_batch"] = json!("s9");
    fake.syncs.lock().unwrap().push_back(sync);
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let platform_listen = platform.clone();
    let shutdown_listen = shutdown.clone();
    let listener =
        tokio::spawn(async move { platform_listen.listen(sender, shutdown_listen).await });
    let delivered = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(delivered.text, "fresh hello");
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), listener)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let calls = fake.calls_matching("GET", "/sync");
    assert!(calls[0].query.as_deref().unwrap().contains("since=s0"));
    assert!(!calls[1].query.as_deref().unwrap().contains("since="));
    assert_eq!(
        super::catch_up::load_since(profile.path(), user),
        Some(("s9".to_owned(), now))
    );
}

#[tokio::test]
async fn send_only_matrix_connect_leaves_the_offline_checkpoint_untouched() {
    let (_fake, base) = matrix_server().await;
    let profile = tempfile::tempdir().unwrap();
    let now = 1_800_000_000.0_f64;
    let user = "@bot:example.org";
    super::catch_up::save_checkpoint(profile.path(), user, "s0", now - 120.0).unwrap();
    let checkpoint = std::fs::read(super::catch_up::checkpoint_path(profile.path())).unwrap();
    let mut cfg = config(&base);
    cfg.catch_up_window_seconds = 3600;
    let sender_adapter = MatrixPlatform::new(cfg)
        .unwrap()
        .with_profile(profile.path())
        .with_clock_secs(move || now);
    assert!(sender_adapter.connect().await.unwrap());
    assert_eq!(
        std::fs::read(super::catch_up::checkpoint_path(profile.path())).unwrap(),
        checkpoint
    );
}

#[tokio::test]
async fn picker_prompt_authority_binds_opener_approvers_and_admins() {
    let (fake, base) = matrix_server().await;
    let extra = BTreeMap::from([(
        "group_allow_admin_from".to_owned(),
        json!(["@admin:example.org"]),
    )]);
    let platform = Arc::new(
        MatrixPlatform::new(config(&base))
            .unwrap()
            .with_extra(extra)
            .with_env(Arc::new(|name: &str| {
                (name == "MATRIX_ALLOWED_USERS")
                    .then(|| "@alice:example.org,@bob:example.org,@admin:example.org".to_owned())
            })),
    );
    assert!(platform.connect().await.unwrap());
    let calls = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
    let callback_calls = calls.clone();
    let callback: ModelSelectedCallback = Arc::new(move |room, model, provider| {
        let calls = callback_calls.clone();
        Box::pin(async move {
            calls.lock().unwrap().push((room, model, provider));
            Ok("✅ Model switched".to_owned())
        })
    });
    let providers = vec![json!({
        "slug": "p1", "name": "Provider One", "models": ["p1/a", "p1/b"],
    })];
    let result = platform
        .send_model_picker(
            "!room:example.org",
            &providers,
            "p1/a",
            "p1",
            "sess-auth",
            Some(callback.clone()),
            Some(&json!({
                "prompt_authority": {
                    "requester_id": "@alice:example.org",
                    "requester_name": "Alice",
                    "chat_type": "group",
                    "approvers": [],
                }
            })),
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let prompt_event = result.message_id.clone().unwrap();
    run_reaction_sync(
        &platform,
        &fake,
        vec![
            reaction_event(
                "$ra1",
                "@bob:example.org",
                &prompt_event,
                MATRIX_MODEL_PICKER_REACTIONS[0],
            ),
            reaction_event(
                "$ra2",
                "@admin:example.org",
                &prompt_event,
                MATRIX_MODEL_PICKER_REACTIONS[1],
            ),
        ],
        "s-authority",
    )
    .await;
    let bodies: Vec<String> = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .into_iter()
        .filter_map(|call| call.body["body"].as_str().map(str::to_owned))
        .collect();
    assert!(
        bodies
            .iter()
            .any(|text| text == "Only Alice can answer this approval."),
        "{bodies:?}"
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[(
            "!room:example.org".to_owned(),
            "p1/b".to_owned(),
            "p1".to_owned()
        )]
    );

    // A listed approver named in prompt_authority may also answer.
    let result = platform
        .send_model_picker(
            "!room:example.org",
            &providers,
            "p1/a",
            "p1",
            "sess-auth-2",
            Some(callback),
            Some(&json!({
                "prompt_authority": {
                    "requester_id": "@alice:example.org",
                    "chat_type": "group",
                    "approvers": ["@bob:example.org"],
                }
            })),
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let prompt_event = result.message_id.clone().unwrap();
    run_reaction_sync(
        &platform,
        &fake,
        vec![reaction_event(
            "$ra3",
            "@bob:example.org",
            &prompt_event,
            MATRIX_MODEL_PICKER_REACTIONS[0],
        )],
        "s-approver",
    )
    .await;
    assert_eq!(calls.lock().unwrap().len(), 2);
}

// ----- E2EE protocol seams: mode, state store, encrypted upload/media, drops, backlog -----

struct E2eeFakeCrypto;

#[async_trait::async_trait]
impl MatrixCrypto for E2eeFakeCrypto {
    async fn decrypt_room_event(
        &self,
        _room_id: &str,
        event: &Value,
    ) -> Result<Option<Value>, String> {
        let content = event
            .pointer("/content/x_test_decrypted")
            .cloned()
            .unwrap_or_else(|| json!({"msgtype": "m.text", "body": "decrypted"}));
        Ok(Some(json!({
            "event_id": event.get("event_id").cloned().unwrap_or(Value::Null),
            "sender": event.get("sender").cloned().unwrap_or(Value::Null),
            "type": "m.room.message",
            "content": content,
        })))
    }

    async fn encrypt_attachment(&self, plaintext: &[u8]) -> Result<(Vec<u8>, Value), String> {
        if plaintext == b"fail" {
            return Err("fake encryption failure".to_owned());
        }
        let mut ciphertext = b"enc:".to_vec();
        ciphertext.extend_from_slice(plaintext);
        Ok((
            ciphertext,
            json!({
                "v": "v2",
                "key": {"k": "key"},
                "iv": "iv",
                "hashes": {"sha256": "hash"},
            }),
        ))
    }

    async fn decrypt_attachment(
        &self,
        ciphertext: &[u8],
        metadata: &EncryptedMediaMetadata,
    ) -> Result<Vec<u8>, String> {
        if metadata.key != "key" || metadata.iv != "iv" || metadata.sha256 != "hash" {
            return Err("invalid encrypted media metadata".to_owned());
        }
        ciphertext
            .strip_prefix(b"enc:")
            .map(<[u8]>::to_vec)
            .ok_or_else(|| "ciphertext had no fake prefix".to_owned())
    }
}

#[tokio::test]
async fn e2ee_mode_required_refuses_connect_without_decryptor() {
    let mut required = config("http://127.0.0.1:1");
    required.e2ee_mode = E2eeMode::Required;
    let platform = MatrixPlatform::new(required).unwrap();
    let error = platform.connect().await.unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("E2EE is required"), "{text}");
    assert!(text.contains("matrix-e2ee"), "{text}");

    // Parsed from platform extra/env with legacy encryption compatibility.
    let extra = BTreeMap::from([("e2ee_mode".into(), json!("required"))]);
    let parsed = MatrixConfig::from_extra(&extra, &|_| None);
    assert_eq!(parsed.e2ee_mode, E2eeMode::Required);
    let legacy = BTreeMap::from([("encryption".into(), json!(true))]);
    assert_eq!(
        MatrixConfig::from_extra(&legacy, &|_| None).e2ee_mode,
        E2eeMode::Required
    );
    assert_eq!(
        MatrixConfig::from_extra(&BTreeMap::new(), &|name| {
            (name == "MATRIX_E2EE_MODE").then(|| "optional".to_owned())
        })
        .e2ee_mode,
        E2eeMode::Optional
    );
}

#[tokio::test]
async fn encrypted_upload_wraps_attachment_and_errors_cleanly() {
    let (fake, base) = matrix_server().await;
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("secret.png");
    std::fs::write(&file, b"plain-bytes").unwrap();
    let state = Arc::new(CryptoStateStore::new());
    state.remember_encryption_info(
        "!room:example.org",
        json!({"algorithm": "m.megolm.v1.aes-sha2"}),
    );
    let mut cfg = config(&base);
    cfg.e2ee_mode = E2eeMode::Optional;
    let platform = MatrixPlatform::new(cfg)
        .unwrap()
        .with_crypto(Arc::new(E2eeFakeCrypto))
        .with_crypto_state(state);
    assert!(platform.connect().await.unwrap());
    let media = |name: &str, path: &std::path::Path| MediaAttachment {
        kind: MessageType::Photo,
        location: path.to_string_lossy().into_owned(),
        mime_type: Some("image/png".into()),
        file_name: Some(name.to_owned()),
    };

    let sent = platform
        .send_media_with(
            "!room:example.org",
            &media("secret.png", &file),
            Some("caption"),
            None,
            None,
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let upload = fake.calls_matching("POST", "/upload").pop().unwrap();
    assert_eq!(upload.raw, b"enc:plain-bytes");
    assert_eq!(upload.content_type, "image/png");
    let event = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .pop()
        .unwrap();
    assert_eq!(event.body["msgtype"], json!("m.image"));
    assert_eq!(event.body["body"], json!("caption"));
    assert_eq!(event.body["info"]["size"], json!(11));
    assert!(event.body.get("url").is_none(), "{}", event.body);
    assert_eq!(event.body["file"]["url"], json!("mxc://example.org/up1"));
    assert_eq!(event.body["file"]["key"]["k"], json!("key"));
    assert_eq!(event.body["file"]["iv"], json!("iv"));
    assert_eq!(event.body["file"]["hashes"]["sha256"], json!("hash"));

    // Unencrypted room keeps the plaintext upload + top-level url payload.
    let plain = platform
        .send_media_with(
            "!plain:example.org",
            &media("secret.png", &file),
            None,
            None,
            None,
        )
        .await;
    assert!(plain.success, "{:?}", plain.error);
    let upload = fake.calls_matching("POST", "/upload").pop().unwrap();
    assert_eq!(upload.raw, b"plain-bytes");
    let event = fake
        .calls_matching("PUT", "/send/m.room.message/")
        .pop()
        .unwrap();
    assert_eq!(event.body["url"], json!("mxc://example.org/up1"));
    assert!(event.body.get("file").is_none(), "{}", event.body);

    // Encryption failure aborts before any upload.
    let failing = directory.path().join("failing.png");
    std::fs::write(&failing, b"fail").unwrap();
    let uploads_before = fake.calls_matching("POST", "/upload").len();
    let failed = platform
        .send_media_with(
            "!room:example.org",
            &media("failing.png", &failing),
            None,
            None,
            None,
        )
        .await;
    assert!(!failed.success);
    assert!(
        failed
            .error
            .as_deref()
            .unwrap_or("")
            .contains("attachment encryption failed"),
        "{:?}",
        failed.error
    );
    assert_eq!(fake.calls_matching("POST", "/upload").len(), uploads_before);
}

#[tokio::test]
async fn sync_decrypts_events_and_encrypted_media_through_the_crypto_seam() {
    let (fake, base) = matrix_server().await;
    let directory = tempfile::tempdir().unwrap();
    let mut cfg = config(&base);
    cfg.e2ee_mode = E2eeMode::Optional;
    cfg.require_mention = false;
    let platform = MatrixPlatform::new(cfg)
        .unwrap()
        .with_crypto(Arc::new(E2eeFakeCrypto))
        .with_profile(directory.path())
        .with_allow_private_urls(true);
    assert!(platform.connect().await.unwrap());

    let encrypted_event = json!({
        "event_id": "$enc1",
        "type": "m.room.encrypted",
        "sender": "@alice:example.org",
        "content": {
            "algorithm": "m.megolm.v1.aes-sha2",
            "ciphertext": "opaque",
            "x_test_decrypted": {
                "msgtype": "m.image",
                "body": "enc.png",
                "file": {
                    "url": "mxc://example.org/encpic",
                    "key": {"k": "key"},
                    "iv": "iv",
                    "hashes": {"sha256": "hash"},
                },
                "info": {"mimetype": "image/png"},
            },
        },
    });
    let missing_metadata_event = json!({
        "event_id": "$enc2",
        "type": "m.room.encrypted",
        "sender": "@alice:example.org",
        "content": {
            "algorithm": "m.megolm.v1.aes-sha2",
            "ciphertext": "opaque",
            "x_test_decrypted": {
                "msgtype": "m.image",
                "body": "broken.png",
                "file": {"url": "mxc://example.org/encpic2"},
                "info": {"mimetype": "image/png"},
            },
        },
    });
    let sync = sync_for_room(
        "!room:example.org",
        &["@bot:example.org", "@alice:example.org"],
        vec![encrypted_event, missing_metadata_event],
    );
    fake.syncs.lock().unwrap().push_back(sync);
    let (sender, mut receiver) = mpsc::channel(4);
    let next = platform.run_sync_once(None, &sender).await.unwrap();
    assert!(next.is_some());
    let first = receiver.recv().await.unwrap();
    assert_eq!(first.text, "");
    assert_eq!(first.media.len(), 1);
    let cached = PathBuf::from(&first.media[0].location);
    assert!(cached.is_file(), "{}", cached.display());
    assert_eq!(std::fs::read(&cached).unwrap(), b"\x89PNG\r\n\x1a\nplain");
    let download = fake
        .calls_matching("GET", "/media/download/example.org/encpic")
        .pop()
        .unwrap();
    assert!(download.authorized);

    let second = receiver.recv().await.unwrap();
    assert!(
        second.text.contains("missing decryption metadata"),
        "{}",
        second.text
    );
    assert_eq!(second.media[0].location, "mxc://example.org/encpic2");
}

#[tokio::test]
async fn sync_warns_once_for_encrypted_drops_without_decryptor() {
    let (fake, base) = matrix_server().await;
    let mut cfg = config(&base);
    cfg.e2ee_mode = E2eeMode::Optional;
    let platform = MatrixPlatform::new(cfg).unwrap();
    let encrypted = json!({
        "event_id": "$drop1",
        "type": "m.room.encrypted",
        "sender": "@alice:example.org",
        "content": {"algorithm": "m.megolm.v1.aes-sha2", "ciphertext": "opaque"},
    });
    let sync = sync_for_room(
        "!enc:example.org",
        &["@bot:example.org", "@alice:example.org"],
        vec![encrypted],
    );
    fake.syncs.lock().unwrap().extend([sync.clone(), sync]);
    let (sender, mut receiver) = mpsc::channel(4);
    platform.run_sync_once(None, &sender).await.unwrap();
    assert!(
        platform
            .warned_encrypted_rooms
            .lock()
            .unwrap()
            .contains("!enc:example.org")
    );
    platform.run_sync_once(None, &sender).await.unwrap();
    assert_eq!(platform.warned_encrypted_rooms.lock().unwrap().len(), 1);
    assert!(receiver.try_recv().is_err());
}
