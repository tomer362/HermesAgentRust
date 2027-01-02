use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::mpsc;

use super::*;

// ----- Markdown -> mrkdwn -----

#[test]
fn formats_markdown_to_slack_mrkdwn() {
    assert_eq!(format_message("*hello*"), "_hello_");
    assert_eq!(format_message("## **Title**"), "*Title*");
    assert_eq!(format_message("AT&T < 5 > 3"), "AT&amp;T &lt; 5 &gt; 3");
    assert_eq!(
        format_message("Broadcast <!everyone> <!channel> <!here|here>"),
        "Broadcast &lt;!everyone&gt; &lt;!channel&gt; &lt;!here|here&gt;"
    );
    assert_eq!(
        format_message("```python\nx = **not bold**\n```"),
        "```\nx = **not bold**\n```"
    );
    assert_eq!(format_message("```hello```"), "```hello```");
    let mid = "Use ```pip install foo``` then:\n```bash\ncode\n```";
    assert_eq!(format_message(mid), mid);
    let mixed = format_message("***important*** and **bold**");
    assert!(mixed.contains("*_important_*"));
    assert!(mixed.contains("*bold*"));
    assert_eq!(format_message("&lt;"), "&lt;");
    assert_eq!(format_message("5 &gt; 3"), "5 &gt; 3");
    assert_eq!(format_message("&amp;lt;"), "&amp;lt;");
    assert_eq!(format_message("&amp;gt;"), "&amp;gt;");
    assert_eq!(
        format_message("AT&T and &amp; entity"),
        "AT&amp;T and &amp; entity"
    );
    assert_eq!(
        format_message("[Foo](https://en.wikipedia.org/wiki/Foo_(bar))"),
        "<https://en.wikipedia.org/wiki/Foo_(bar)|Foo>"
    );
    let multiline = format_message("## Title\n**bold** and [link](https://x.com)\n> quote\n`code`");
    assert!(multiline.starts_with("*Title*"));
    assert!(multiline.contains("*bold*"));
    assert!(multiline.contains("<https://x.com|link>"));
    assert!(multiline.contains("> quote"));
    assert!(multiline.contains("`code`"));
}

#[test]
fn wraps_and_aligns_markdown_tables() {
    let text = "| a | b |\n|---|---|\n| 1 | 2 |";
    let out = format_message(text);
    let first_fence = out
        .split('\n')
        .find(|line| line.starts_with("```"))
        .unwrap();
    assert_eq!(first_fence, "```");
    assert!(out.contains("| a   | b   |"));
    assert!(out.contains("| --- | --- |"));
    assert!(out.contains("| 1   | 2   |"));
}

// ----- Parsing and normalization -----

#[test]
fn channel_types_and_bang_commands_match_upstream() {
    assert_eq!(chat_type_for("D1", Some("im")), ChatType::Dm);
    assert_eq!(chat_type_for("G1", Some("mpim")), ChatType::Dm);
    assert_eq!(chat_type_for("D1", None), ChatType::Dm);
    assert_eq!(chat_type_for("C1", Some("channel")), ChatType::Group);
    assert_eq!(resolved_channel_type("D1", None), "im");
    assert_eq!(resolved_channel_type("C1", None), "");
    assert_eq!(rewrite_known_bang_command("!new"), "/new");
    assert_eq!(rewrite_known_bang_command("!reset topic"), "/reset topic");
    assert_eq!(rewrite_known_bang_command("!nice work"), "!nice work");
    assert_eq!(rewrite_known_bang_command("!unknown"), "!unknown");
}

#[test]
fn mention_detection_reads_block_kit_but_ignores_quotes() {
    let event = json!({
        "text": "hello",
        "blocks": [
            {"type": "rich_text", "elements": [
                {"type": "rich_text_section", "elements": [{"type": "user", "user_id": "UBOT"}]},
                {"type": "rich_text_quote", "elements": [{"type": "user", "user_id": "UOTHER"}]}
            ]}
        ]
    });
    let text = mention_detection_text(&event);
    assert!(text.contains("<@UBOT>"));
    assert!(!text.contains("<@UOTHER>"));
    let mut self_uids = HashSet::new();
    self_uids.insert("UBOT");
    assert!(addressed_to_other_user("<@UOTHER> hi", &self_uids));
    assert!(!addressed_to_other_user("<@UBOT> hi", &self_uids));
    assert!(!addressed_to_other_user("<!here> hi", &self_uids));
}

#[test]
fn slack_authz_names_suppress_pairing_like_upstream() {
    let names = authz_names();
    assert_eq!(
        names.allowed_users_env.as_deref(),
        Some("SLACK_ALLOWED_USERS")
    );
    assert_eq!(
        names.allow_all_env.as_deref(),
        Some("SLACK_ALLOW_ALL_USERS")
    );
    assert!(names.allowlist_suppresses_pairing);
    let mut source = SessionSource::new(PlatformId::new("slack"), "D1");
    source.chat_type = ChatType::Dm;
    source.user_id = Some("U1".into());
    let env = |name: &str| (name == "SLACK_ALLOWED_USERS").then(|| "U1".to_owned());
    assert!(crate::authz::is_authorized(&source, &names, None, &env));
    assert!(!crate::authz::is_authorized(
        &source,
        &names,
        None,
        &|name: &str| (name == "SLACK_ALLOWED_USERS").then(|| "U2".to_owned())
    ));
    let mut bot_source = SessionSource::new(PlatformId::new("slack"), "C1");
    bot_source.chat_type = ChatType::Group;
    bot_source.is_bot = true;
    assert!(!crate::authz::is_authorized(
        &bot_source,
        &names,
        None,
        &|_| None
    ));
    assert!(crate::authz::is_authorized(
        &bot_source,
        &names,
        None,
        &|name: &str| (name == "SLACK_ALLOW_BOTS").then(|| "all".to_owned())
    ));
    let mut bot_config = PlatformConfig::default();
    bot_config.extra.insert("allow_bots".into(), json!("all"));
    assert!(crate::authz::is_authorized_with_config(
        &bot_source,
        &names,
        None,
        &|_| None,
        Some(&bot_config)
    ));
    let settings = crate::settings::GatewaySettings::default();
    assert_eq!(
        crate::authz::unauthorized_dm_behavior(&settings, "slack", &names, &env),
        crate::settings::DmBehavior::Ignore
    );
    assert_eq!(
        crate::authz::unauthorized_dm_behavior(&settings, "slack", &names, &|_| None),
        crate::settings::DmBehavior::Pair
    );
}

// ----- Fake Slack Web API + Socket Mode server -----

#[derive(Clone)]
enum Outgoing {
    Text(String),
    Close,
}

type Fault = (String, u16, Option<String>, Value);

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, Value)>>,
    acked: Mutex<Vec<Value>>,
    connections: AtomicUsize,
    ws_tx: Mutex<Option<mpsc::UnboundedSender<Outgoing>>>,
    reply_parents: Mutex<HashMap<String, Value>>,
    reply_threads: Mutex<HashMap<String, Vec<Value>>>,
    workspace_tokens: Mutex<HashMap<String, (String, String, String, String)>>,
    token_calls: Mutex<Vec<(String, String)>>,
    ts_seq: AtomicUsize,
    failures: Mutex<Vec<Fault>>,
    open_failures: AtomicUsize,
    expect_bot_token: Mutex<String>,
    expect_app_token: Mutex<String>,
    ws_url: String,
    api_base: Mutex<String>,
    uploads: Mutex<Vec<Vec<u8>>>,
    stream_seq: AtomicUsize,
    users_list_override: Mutex<Option<Vec<Value>>>,
}

impl Fake {
    fn new(ws_url: String) -> Self {
        Self {
            expect_bot_token: Mutex::new("xoxb-test".into()),
            expect_app_token: Mutex::new("xapp-test".into()),
            ws_url,
            ..Self::default()
        }
    }

    fn push_envelope(&self, kind: &str, payload: Value) {
        let seq = self.ts_seq.fetch_add(1, Ordering::SeqCst);
        let envelope = json!({
            "envelope_id": format!("env-{seq}"),
            "type": kind,
            "payload": payload,
        });
        self.send_outgoing(Outgoing::Text(envelope.to_string()));
    }

    fn bodies(&self, method: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == method)
            .map(|(_, body)| body.clone())
            .collect()
    }

    fn push_event(&self, event: Value) {
        let seq = self.ts_seq.fetch_add(1, Ordering::SeqCst);
        let envelope = json!({
            "envelope_id": format!("env-{seq}"),
            "type": "events_api",
            "payload": {
                "team_id": "T1",
                "event_id": format!("Ev{seq}"),
                "authorizations": [{"team_id": "T1", "user_id": "UBOT", "is_bot": true}],
                "event": event,
            }
        });
        self.send_outgoing(Outgoing::Text(envelope.to_string()));
    }

    fn send_outgoing(&self, command: Outgoing) {
        let guard = self.ws_tx.lock().unwrap();
        if let Some(tx) = guard.as_ref() {
            let _ = tx.send(command);
        }
    }

    fn close_socket(&self) {
        self.send_outgoing(Outgoing::Close);
    }
}

fn header_token(headers: &HeaderMap) -> String {
    headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or("")
        .to_owned()
}

async fn upload(State(fake): State<Arc<Fake>>, body: Bytes) -> Response {
    fake.uploads.lock().unwrap().push(body.to_vec());
    Json(json!({"ok": true})).into_response()
}

async fn api(
    State(fake): State<Arc<Fake>>,
    headers: HeaderMap,
    Path(method): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    fake.calls
        .lock()
        .unwrap()
        .push((method.clone(), body.clone()));
    let token = header_token(&headers);
    fake.token_calls
        .lock()
        .unwrap()
        .push((method.clone(), token.clone()));
    let expected = if method == "apps.connections.open" {
        fake.expect_app_token.lock().unwrap().clone()
    } else {
        fake.expect_bot_token.lock().unwrap().clone()
    };
    let workspace_identity = fake.workspace_tokens.lock().unwrap().get(&token).cloned();
    let valid = if method == "apps.connections.open" {
        token == expected
    } else {
        token == expected || workspace_identity.is_some()
    };
    if !valid {
        return Json(json!({"ok": false, "error": "invalid_auth"})).into_response();
    }
    if method == "apps.connections.open" {
        let remaining = fake.open_failures.load(Ordering::SeqCst);
        if remaining > 0 {
            fake.open_failures.fetch_sub(1, Ordering::SeqCst);
            return Json(json!({"ok": false, "error": "internal_error"})).into_response();
        }
        return Json(json!({"ok": true, "url": fake.ws_url})).into_response();
    }
    {
        let mut failures = fake.failures.lock().unwrap();
        if let Some(index) = failures.iter().position(|(name, ..)| *name == method) {
            let (_, status, retry, payload) = failures.remove(index);
            let mut response = (
                StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                Json(payload),
            )
                .into_response();
            if let Some(retry) = retry {
                response
                    .headers_mut()
                    .insert("retry-after", retry.parse().unwrap());
            }
            return response;
        }
    }
    let payload = match method.as_str() {
        "auth.test" => match workspace_identity {
            Some((team_id, user_id, user, team_name)) => json!({
                "ok": true, "team_id": team_id, "team": team_name,
                "user_id": user_id, "bot_id": format!("B-{team_id}"), "user": user
            }),
            None => json!({
                "ok": true, "team_id": "T1", "team": "Team",
                "user_id": "UBOT", "bot_id": "B1", "user": "hermes"
            }),
        },
        "users.info" => {
            let user = body.get("user").and_then(Value::as_str).unwrap_or("");
            let name = match user {
                "UBOT" => "hermes",
                "U1" => "Ann",
                "U2" => "Bob",
                _ => user,
            };
            json!({"ok": true, "user": {
                "id": user, "name": name.to_lowercase(), "real_name": name,
                "is_bot": user == "UBOT",
                "profile": {"display_name": name, "real_name": name}
            }})
        }
        "conversations.info" => {
            let channel = body.get("channel").and_then(Value::as_str).unwrap_or("");
            if channel.starts_with('D') {
                let peer = format!("U{}", channel.trim_start_matches('D'));
                json!({"ok": true, "channel": {"id": channel, "is_im": true, "user": peer}})
            } else {
                json!({"ok": true, "channel": {
                    "id": channel, "is_im": false, "name": "general"
                }})
            }
        }
        "conversations.open" => {
            let users = body.get("users").and_then(Value::as_str).unwrap_or("U1");
            let dm = format!("D{}", users.trim_start_matches('U'));
            json!({"ok": true, "channel": {"id": dm}})
        }
        "users.list" => {
            if let Some(members) = fake.users_list_override.lock().unwrap().clone() {
                return Json(json!({"ok": true, "members": members, "response_metadata": {}}))
                    .into_response();
            }
            let cursor = body.get("cursor").and_then(Value::as_str).unwrap_or("");
            if cursor == "cur1" {
                json!({
                    "ok": true,
                    "members": [{"id": "U3", "name": "bob"}],
                    "response_metadata": {}
                })
            } else {
                json!({
                    "ok": true,
                    "members": [
                        {"id": "U0", "name": "ann", "deleted": true},
                        {"id": "UBOT", "name": "ann", "is_bot": true},
                        {"id": "U1", "name": "ann", "profile": {"display_name": "Ann"}},
                        {"id": "U2", "name": "notann"}
                    ],
                    "response_metadata": {"next_cursor": "cur1"}
                })
            }
        }
        "users.conversations" => json!({
            "ok": true,
            "channels": [
                {"id": "C0TESTCHAN", "name": "general", "is_private": false},
                {"id": "G0PRIVCHAN", "name": "secret", "is_private": true}
            ],
            "response_metadata": {}
        }),
        "conversations.replies" => {
            let ts = body.get("ts").and_then(Value::as_str).unwrap_or("");
            if let Some(messages) = fake.reply_threads.lock().unwrap().get(ts).cloned() {
                json!({"ok": true, "messages": messages, "has_more": false})
            } else {
                let message = fake
                    .reply_parents
                    .lock()
                    .unwrap()
                    .get(ts)
                    .cloned()
                    .unwrap_or_else(|| json!({"ts": ts, "user": "U2", "text": ""}));
                json!({"ok": true, "messages": [message], "has_more": false})
            }
        }
        "chat.postMessage" => {
            let n = fake.ts_seq.fetch_add(1, Ordering::SeqCst);
            let channel = body.get("channel").and_then(Value::as_str).unwrap_or("");
            json!({"ok": true, "channel": channel, "ts": format!("900.{n:06}")})
        }
        "chat.update" => json!({"ok": true, "ts": body.get("ts").cloned().unwrap_or(json!("1"))}),
        "reactions.add"
        | "reactions.remove"
        | "chat.delete"
        | "assistant.threads.setStatus"
        | "assistant.threads.setTitle"
        | "assistant.threads.setSuggestedPrompts"
        | "chat.postEphemeral"
        | "views.open" => json!({"ok": true}),
        "files.getUploadURLExternal" => {
            let base = fake.api_base.lock().unwrap().clone();
            json!({"ok": true, "upload_url": format!("{base}/upload/F1"), "file_id": "F1"})
        }
        "files.completeUploadExternal" => json!({"ok": true, "files": [{"id": "F1"}]}),
        "files.info" => json!({"ok": true, "file": {}}),
        "chat.startStream" => {
            let n = fake.stream_seq.fetch_add(1, Ordering::SeqCst);
            json!({"ok": true, "ts": format!("123.{n}")})
        }
        "chat.appendStream" | "chat.stopStream" => json!({"ok": true}),
        _ => json!({"ok": false, "error": "unknown_method"}),
    };
    Json(payload).into_response()
}

async fn websocket_session(fake: Arc<Fake>, stream: tokio::net::TcpStream) {
    let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
        return;
    };
    let (tx, mut rx) = mpsc::unbounded_channel();
    *fake.ws_tx.lock().unwrap() = Some(tx);
    fake.connections.fetch_add(1, Ordering::SeqCst);
    if socket
        .send(Message::Text(
            r#"{"type":"hello","num_connections":1}"#.to_owned().into(),
        ))
        .await
        .is_err()
    {
        return;
    }
    loop {
        tokio::select! {
            outgoing = rx.recv() => match outgoing {
                Some(Outgoing::Text(text)) => {
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                Some(Outgoing::Close) => {
                    let _ = socket.close(None).await;
                    break;
                }
                None => break,
            },
            incoming = socket.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    if let Ok(value) = serde_json::from_str::<Value>(text.as_str())
                        && value.get("envelope_id").is_some()
                    {
                        fake.acked.lock().unwrap().push(value);
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            },
        }
    }
}

async fn server() -> (Arc<Fake>, String) {
    let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_address = ws_listener.local_addr().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let api_base = format!("http://{address}/api");
    let fake = Arc::new(Fake::new(format!("ws://{ws_address}/ws")));
    *fake.api_base.lock().unwrap() = api_base.clone();
    {
        let fake = fake.clone();
        tokio::spawn(async move {
            while let Ok((stream, _)) = ws_listener.accept().await {
                let fake = fake.clone();
                tokio::spawn(async move { websocket_session(fake, stream).await });
            }
        });
    }
    let app = Router::new()
        .route("/api/{method}", post(api))
        .route("/api/upload/{id}", post(upload))
        .route("/api/files/{name}", axum::routing::get(file_bytes))
        .with_state(fake.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, api_base)
}

async fn file_bytes(Path(name): Path<String>) -> Response {
    if name.ends_with(".mp4") || name.contains("audio_message") {
        let mut bytes = vec![0u8; 24];
        bytes[3] = 24;
        bytes[4..8].copy_from_slice(b"ftyp");
        bytes[8..12].copy_from_slice(b"mp42");
        bytes[12..16].copy_from_slice(b"isom");
        return (StatusCode::OK, [("content-type", "audio/mp4")], bytes).into_response();
    }
    (
        StatusCode::OK,
        [("content-type", "image/png")],
        b"\x89PNG\r\n\x1a\npngbytes".to_vec(),
    )
        .into_response()
}

fn unique_lock_dir() -> std::path::PathBuf {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let serial = NEXT.fetch_add(1, Ordering::SeqCst);
    std::env::temp_dir().join(format!(
        "hermes-slack-lock-test-{}-{serial}",
        std::process::id()
    ))
}

fn platform(base: &str) -> SlackPlatform {
    SlackPlatform::new("xoxb-test", "xapp-test", Some(base))
        .unwrap()
        .with_lock_dir(unique_lock_dir())
        .with_env(|_| None)
        .with_backoff(Duration::from_millis(10), Duration::from_millis(50))
}

async fn wait_for_socket(fake: &Fake, count: usize) {
    for _ in 0..200 {
        if fake.connections.load(Ordering::SeqCst) >= count && fake.ws_tx.lock().unwrap().is_some()
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("fake Socket Mode never reached {count} connection(s)");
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

async fn recv_within(
    receiver: &mut mpsc::Receiver<MessageEvent>,
    timeout: Duration,
) -> Option<MessageEvent> {
    tokio::time::timeout(timeout, receiver.recv())
        .await
        .ok()
        .flatten()
}

// ----- Loopback behavior -----

#[tokio::test]
async fn connect_authenticates_and_listen_delivers_normalized_messages() {
    let (fake, base) = server().await;
    let adapter = Arc::new(platform(&base));
    assert!(adapter.connect().await.unwrap());
    let bot = adapter.bot().unwrap();
    assert_eq!(bot.user_id.as_deref(), Some("UBOT"));
    assert_eq!(bot.team_id.as_deref(), Some("T1"));
    assert_eq!(bot.user.as_deref(), Some("hermes"));

    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let adapter = adapter.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { adapter.listen(sender, shutdown).await })
    };
    wait_for_socket(&fake, 1).await;
    assert_eq!(fake.bodies("apps.connections.open").len(), 1);

    fake.push_event(json!({
        "type": "message", "channel": "D1", "channel_type": "im",
        "user": "U1", "text": "hello", "ts": "1700.000001",
        "team": "T1", "client_msg_id": "m1"
    }));
    let dm = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("DM event");
    assert_eq!(dm.text, "hello");
    assert_eq!(dm.message_type, MessageType::Text);
    assert_eq!(dm.source.platform, PlatformId::new("slack"));
    assert_eq!(dm.source.chat_id, "D1");
    assert_eq!(dm.source.chat_type, ChatType::Dm);
    assert_eq!(dm.source.user_id.as_deref(), Some("U1"));
    assert_eq!(dm.source.user_name.as_deref(), Some("Ann"));
    assert_eq!(dm.source.chat_name.as_deref(), Some("Ann"));
    assert_eq!(dm.source.scope_id.as_deref(), Some("T1"));
    assert_eq!(dm.source.thread_id.as_deref(), Some("1700.000001"));
    assert_eq!(dm.message_id.as_deref(), Some("1700.000001"));
    assert!(dm.reply_to_message_id.is_none());
    assert!(dm.timestamp.is_some());
    let acked = fake.acked.lock().unwrap().clone();
    assert_eq!(acked.len(), 1);
    assert_eq!(acked[0]["envelope_id"].as_str().unwrap(), "env-0");

    // Redelivery of the same event ts (even with a new envelope id) is deduped.
    fake.push_event(json!({
        "type": "message", "channel": "D1", "channel_type": "im",
        "user": "U1", "text": "hello", "ts": "1700.000001",
        "team": "T1", "client_msg_id": "m1"
    }));
    assert!(
        recv_within(&mut receiver, Duration::from_millis(150))
            .await
            .is_none()
    );

    // Channel @mention strips the bot mention and resolves the channel name.
    fake.push_event(json!({
        "type": "message", "channel": "C1", "channel_type": "channel",
        "user": "U2", "text": "<@UBOT> hi there", "ts": "1700.000002",
        "team": "T1", "client_msg_id": "m2"
    }));
    let channel = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("channel event");
    assert_eq!(channel.text, "hi there");
    assert_eq!(channel.source.chat_type, ChatType::Group);
    assert_eq!(channel.source.chat_name.as_deref(), Some("general"));
    assert_eq!(channel.source.thread_id.as_deref(), Some("1700.000002"));
    assert_eq!(channel.source.user_name.as_deref(), Some("Bob"));

    // Unmentioned channel chatter is gated by default require_mention=true.
    fake.push_event(json!({
        "type": "message", "channel": "C1", "channel_type": "channel",
        "user": "U2", "text": "just chatting", "ts": "1700.000003",
        "team": "T1", "client_msg_id": "m3"
    }));
    assert!(
        recv_within(&mut receiver, Duration::from_millis(150))
            .await
            .is_none()
    );

    shutdown.cancel();
    listener.await.unwrap().unwrap();
}

#[tokio::test]
async fn disconnect_stops_listener_and_socket_without_reconnecting() {
    let (fake, base) = server().await;
    let adapter = Arc::new(platform(&base));
    assert!(adapter.connect().await.unwrap());
    let (sender, _receiver) = mpsc::channel(8);
    let listener = {
        let adapter = adapter.clone();
        tokio::spawn(async move { adapter.listen(sender, CancellationToken::new()).await })
    };
    wait_for_socket(&fake, 1).await;
    adapter.disconnect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), listener)
        .await
        .expect("listener stops on disconnect")
        .unwrap()
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(fake.connections.load(Ordering::SeqCst), 1);
    assert!(adapter.bot().is_none());
}

#[tokio::test]
async fn listen_reconnects_after_disconnect_and_backs_off_open_failures() {
    let (fake, base) = server().await;
    fake.open_failures.store(1, Ordering::SeqCst);
    let adapter = Arc::new(platform(&base));
    assert!(adapter.connect().await.unwrap());
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let adapter = adapter.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { adapter.listen(sender, shutdown).await })
    };
    wait_for_socket(&fake, 1).await;
    assert!(fake.bodies("apps.connections.open").len() >= 2);

    fake.close_socket();
    wait_for_socket(&fake, 2).await;
    fake.push_event(json!({
        "type": "message", "channel": "D1", "channel_type": "im",
        "user": "U1", "text": "after reconnect", "ts": "1701.000001",
        "team": "T1", "client_msg_id": "m4"
    }));
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("event after reconnect");
    assert_eq!(event.text, "after reconnect");

    shutdown.cancel();
    listener.await.unwrap().unwrap();
}

#[tokio::test]
async fn auth_failures_stop_and_redact_tokens() {
    let (fake, base) = server().await;
    *fake.expect_app_token.lock().unwrap() = "xapp-other".into();
    let adapter = SlackPlatform::new("xoxb-wrong", "xapp-test", Some(&base))
        .unwrap()
        .with_env(|_| None);
    let error = adapter.connect().await.unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("rejected the bot token"), "{text}");
    assert!(!text.contains("xoxb-wrong"));

    let adapter = SlackPlatform::new("xoxb-test", "xapp-wrong", Some(&base))
        .unwrap()
        .with_env(|_| None);
    let (sender, _receiver) = mpsc::channel(4);
    let error = adapter
        .listen(sender, CancellationToken::new())
        .await
        .unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("rejected the app token"), "{text}");
    assert!(!text.contains("xapp-wrong"));
}

#[tokio::test]
async fn list_channels_enumerates_workspace_conversations() {
    let (fake, base) = server().await;
    let adapter = Arc::new(platform(&base));
    assert!(Platform::list_channels(adapter.as_ref()).await.is_none());
    assert!(adapter.connect().await.unwrap());
    let channels = Platform::list_channels(adapter.as_ref()).await.unwrap();
    let ids: Vec<&str> = channels.iter().map(|entry| entry.id.as_str()).collect();
    assert_eq!(ids, vec!["C0TESTCHAN", "G0PRIVCHAN"]);
    assert_eq!(channels[0].name, "general");
    assert_eq!(channels[0].kind, "channel");
    assert_eq!(channels[1].kind, "private");
    assert_eq!(fake.bodies("users.conversations").len(), 1);
    adapter.disconnect().await.unwrap();
}

#[tokio::test]
async fn send_formats_chunks_threads_and_maps_errors() {
    let (fake, base) = server().await;
    let extra = BTreeMap::from([
        ("unfurl_links".to_owned(), json!(false)),
        ("unfurl_media".to_owned(), json!("maybe")),
        ("reply_broadcast".to_owned(), json!(true)),
    ]);
    let adapter = platform(&base).with_extra(extra);

    let sent = adapter
        .send(
            "C1",
            "**hi** [link](https://x.com)",
            Some("123.3"),
            Some(&json!({"thread_id": "123.1"})),
        )
        .await;
    assert!(sent.success);
    assert_eq!(sent.message_id.as_deref(), Some("900.000000"));
    let posts = fake.bodies("chat.postMessage");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0]["channel"], "C1");
    assert_eq!(posts[0]["text"], "*hi* <https://x.com|link>");
    assert_eq!(posts[0]["mrkdwn"], true);
    assert_eq!(posts[0]["thread_ts"], "123.1");
    assert_eq!(posts[0]["reply_broadcast"], true);
    assert_eq!(posts[0]["unfurl_links"], false);
    assert!(posts[0].get("unfurl_media").is_none());
    let statuses = fake.bodies("assistant.threads.setStatus");
    assert_eq!(statuses.last().unwrap()["status"], "");

    let long = "a".repeat(MAX_MESSAGE_LENGTH + 100);
    let sent = adapter.send("C2", &long, None, None).await;
    assert!(sent.success);
    let posts: Vec<Value> = fake
        .bodies("chat.postMessage")
        .into_iter()
        .filter(|body| body["channel"] == "C2")
        .collect();
    assert_eq!(posts.len(), 2);
    for post in &posts {
        assert!(post["text"].as_str().unwrap().chars().count() <= MAX_MESSAGE_LENGTH);
    }
    assert_eq!(sent.continuation_message_ids.len(), 1);

    let before = fake.bodies("chat.postMessage").len();
    let empty = adapter.send("C1", "   ", None, None).await;
    assert!(empty.success);
    assert_eq!(fake.bodies("chat.postMessage").len(), before);

    let dm = adapter.send("U9", "hello dm", None, None).await;
    assert!(dm.success);
    assert_eq!(fake.bodies("conversations.open")[0]["users"], json!("U9"));
    assert_eq!(
        fake.bodies("chat.postMessage").last().unwrap()["channel"],
        "D9"
    );

    let before_users_list = fake.bodies("users.list").len();
    let named = adapter.send("user_name:ann", "hello ann", None, None).await;
    assert!(named.success, "{named:?}");
    let list_bodies = fake.bodies("users.list");
    assert_eq!(list_bodies.len(), before_users_list + 2);
    assert_eq!(list_bodies[before_users_list]["limit"], json!(200));
    assert_eq!(list_bodies[before_users_list + 1]["cursor"], json!("cur1"));
    assert_eq!(
        fake.bodies("conversations.open").last().unwrap()["users"],
        json!("U1")
    );
    assert_eq!(
        fake.bodies("chat.postMessage").last().unwrap()["channel"],
        "D1"
    );
    let opened_before = fake.bodies("conversations.open").len();
    let again = adapter
        .send("user_name:ann", "second ann", None, None)
        .await;
    assert!(again.success);
    assert_eq!(fake.bodies("conversations.open").len(), opened_before);

    let missing = adapter.send("user_name:nobody", "hi", None, None).await;
    assert!(!missing.success);
    assert!(
        missing
            .error
            .as_deref()
            .unwrap()
            .contains("Could not resolve Slack user '@nobody'")
    );
    *fake.users_list_override.lock().unwrap() = Some(vec![
        json!({"id": "U1", "name": "ann"}),
        json!({"id": "U4", "name": "Ann"}),
    ]);
    let ambiguous = adapter.send("@ann", "hi", None, None).await;
    assert!(!ambiguous.success);
    assert!(
        ambiguous
            .error
            .as_deref()
            .unwrap()
            .contains("matched multiple Slack users")
    );
    *fake.users_list_override.lock().unwrap() = Some(vec![
        json!({"id": "U0", "name": "ann", "deleted": true}),
        json!({"id": "UBOT", "name": "ann", "is_bot": true}),
    ]);
    let only_hidden = adapter.send("user_name:ann", "hi", None, None).await;
    assert!(!only_hidden.success);
    assert!(
        only_hidden
            .error
            .as_deref()
            .unwrap()
            .contains("Could not resolve Slack user '@ann'")
    );
    *fake.users_list_override.lock().unwrap() = None;

    let extra = BTreeMap::from([("ignored_channels".to_owned(), json!(["C_PRD"]))]);
    let ignored = platform(&base).with_extra(extra);
    let result = ignored.send("C_PRD", "nope", None, None).await;
    assert!(!result.success);
    assert_eq!(result.error.as_deref(), Some("ignored_channel"));

    fake.failures.lock().unwrap().push((
        "chat.postMessage".to_owned(),
        429,
        Some("2.5".to_owned()),
        json!({"ok": false, "error": "ratelimited"}),
    ));
    let limited = adapter.send("C1", "slow", None, None).await;
    assert!(!limited.success);
    assert!(limited.retryable);
    assert_eq!(limited.error_kind, Some(SendErrorKind::RateLimited));
    assert_eq!(limited.retry_after_secs, Some(2.5));

    fake.failures.lock().unwrap().push((
        "chat.postMessage".to_owned(),
        200,
        None,
        json!({"ok": false, "error": "msg_too_long"}),
    ));
    let too_long = adapter.send("C1", "x", None, None).await;
    assert!(!too_long.success);
    assert_eq!(too_long.error_kind, Some(SendErrorKind::TooLong));
    assert!(!too_long.retryable);
    assert!(too_long.error.as_deref().unwrap().contains("msg_too_long"));
}

#[tokio::test]
async fn typing_edits_reactions_and_chat_info_use_web_api() {
    let (fake, base) = server().await;
    let adapter = platform(&base);
    adapter
        .send_typing_in("C1", Some(&json!({"thread_id": "123.4"})))
        .await
        .unwrap();
    let status = &fake.bodies("assistant.threads.setStatus")[0];
    assert_eq!(status["channel_id"], "C1");
    assert_eq!(status["thread_ts"], "123.4");
    assert_eq!(status["status"], "is thinking...");
    adapter.send_typing_in("C1", None).await.unwrap();
    assert_eq!(fake.bodies("assistant.threads.setStatus").len(), 1);

    let edited = adapter.edit_message("C1", "111.2", "**Done**").await;
    assert!(edited.success);
    assert_eq!(fake.bodies("chat.update")[0]["text"], "*Done*");
    assert_eq!(fake.bodies("chat.update")[0]["ts"], "111.2");

    let reacted = adapter.react("C1", "111.2", "eyes").await;
    assert!(reacted.success);
    assert_eq!(fake.bodies("reactions.add")[0]["name"], "eyes");

    let info = adapter.chat_info("C1").await;
    assert_eq!(info["name"], "general");
    assert_eq!(info["type"], "group");
    let dm_info = adapter.chat_info("D1").await;
    assert_eq!(dm_info["type"], "dm");
}

#[tokio::test]
async fn mention_gating_honors_free_response_and_allowed_channels() {
    let (fake, base) = server().await;
    let extra = BTreeMap::from([
        ("require_mention".to_owned(), json!(true)),
        ("free_response_channels".to_owned(), json!(["C_FREE"])),
        ("allowed_channels".to_owned(), json!(["C_FREE", "C_ALLOW"])),
    ]);
    let adapter = Arc::new(platform(&base).with_extra(extra));
    assert!(adapter.connect().await.unwrap());
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let adapter = adapter.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { adapter.listen(sender, shutdown).await })
    };
    wait_for_socket(&fake, 1).await;

    fake.push_event(json!({
        "type": "message", "channel": "C_FREE", "channel_type": "channel",
        "user": "U2", "text": "free message", "ts": "1800.000001",
        "team": "T1", "client_msg_id": "f1"
    }));
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("free-response event");
    assert_eq!(event.text, "free message");

    fake.push_event(json!({
        "type": "message", "channel": "C_OTHER", "channel_type": "channel",
        "user": "U2", "text": "<@UBOT> not allowed", "ts": "1800.000002",
        "team": "T1", "client_msg_id": "f2"
    }));
    assert!(
        recv_within(&mut receiver, Duration::from_millis(150))
            .await
            .is_none()
    );

    shutdown.cancel();
    listener.await.unwrap().unwrap();
}

#[test]
fn settings_and_registry_wire_slack_tokens() {
    let config = json!({
        "slack": {"require_mention": false, "free_response_channels": ["C1"]},
        "platforms": {"slack": {
            "enabled": true,
            "token": "xoxb-config",
            "app_token": "xapp-config",
            "extra": {"reply_in_thread": false}
        }}
    });
    let settings = crate::settings::GatewaySettings::from_config(&config, &|_: &str| None);
    let slack = settings.platform("slack").unwrap();
    assert!(slack.enabled);
    assert!(slack.enabled_explicit);
    assert_eq!(slack.extra["require_mention"], json!(false));
    assert_eq!(slack.extra["free_response_channels"], json!(["C1"]));
    assert_eq!(slack.extra["reply_in_thread"], json!(false));
    assert_eq!(slack.extra["token"], json!("xoxb-config"));

    let legacy = json!({"slack": {"require_mention": false}});
    let legacy_settings = crate::settings::GatewaySettings::from_config(&legacy, &|_| None);
    let legacy_slack = legacy_settings.platform("slack").unwrap();
    assert!(!legacy_slack.enabled_explicit);
    assert!(!legacy_slack.enabled);
    assert!(crate::serve::platform_enabled(
        Some(legacy_slack),
        &["SLACK_BOT_TOKEN".to_owned()],
        &|name: &str| (name == "SLACK_BOT_TOKEN").then(|| "xoxb-env".to_owned())
    ));

    let registry = crate::registry::PlatformRegistry::with_builtin();
    let entry = registry.get("slack").unwrap();
    assert_eq!(entry.authz, authz_names());
    let mut platform_config = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    platform_config
        .extra
        .insert("token".into(), json!("xoxb-config"));
    platform_config
        .extra
        .insert("app_token".into(), json!("xapp-config"));
    let adapter = registry
        .create_adapter("slack", &platform_config)
        .expect("slack adapter from config tokens");
    assert_eq!(adapter.id().as_str(), "slack");
    assert_eq!(adapter.capabilities().max_message_length, Some(39_000));
    assert_eq!(adapter.capabilities().length_unit, LengthUnit::Chars);

    platform_config.extra.remove("app_token");
    assert!(registry.create_adapter("slack", &platform_config).is_none());
    assert!(SlackPlatform::new("", "xapp", None).is_err());
    assert!(SlackPlatform::new("xoxb", "", None).is_err());

    let selected_config = json!({"platforms": {"slack": {
        "token": "xoxb-config", "app_token": "xapp-config"
    }}});
    let selected_settings =
        crate::settings::GatewaySettings::from_config(&selected_config, &|_| None);
    let selected = crate::serve::messaging_platforms(&registry, &selected_settings, &|_| None);
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].0.id().as_str(), "slack");

    let off_config = json!({"platforms": {"slack": {
        "enabled": false, "token": "xoxb-config", "app_token": "xapp-config"
    }}});
    let off_settings = crate::settings::GatewaySettings::from_config(&off_config, &|_| None);
    assert!(crate::serve::messaging_platforms(&registry, &off_settings, &|_| None).is_empty());
}

// ----- Extended feature coverage: Block Kit, streaming, media, interactions -----

#[test]
fn block_kit_renderer_and_sanitizer_cover_lists_tables_mentions_and_limits() {
    assert!(render_blocks("", None).is_none());
    let blocks = render_blocks("# Title", None).unwrap();
    assert_eq!(blocks[0]["type"], "header");
    assert_eq!(blocks[0]["text"]["text"], "Title");

    let nested = render_blocks("- a\n  - b\n    - c", None).unwrap();
    let rich = nested
        .iter()
        .find(|block| block["type"] == "rich_text")
        .unwrap();
    let indents: Vec<i64> = rich["elements"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|element| element["type"] == "rich_text_list")
        .map(|element| element["indent"].as_i64().unwrap())
        .collect();
    assert_eq!(indents, vec![0, 1, 2]);

    let mentions = render_blocks("- ping <@U123> in <#C456> and <!here>", None).unwrap();
    let elements = mentions[0]["elements"][0]["elements"][0]["elements"]
        .as_array()
        .unwrap();
    assert!(elements.contains(&json!({"type": "user", "user_id": "U123"})));
    assert!(elements.contains(&json!({"type": "channel", "channel_id": "C456"})));
    assert!(elements.contains(&json!({"type": "broadcast", "range": "here"})));
    assert!(!elements.iter().any(|element| element["type"] == "link"));

    let table = render_blocks(
        "| Name | Status |\n|---|:---:|\n| a | ok |\n| b | fail |",
        None,
    )
    .unwrap();
    assert_eq!(table[0]["type"], "table");
    assert_eq!(table[0]["rows"].as_array().unwrap().len(), 3);

    let big = format!(
        "| a | b |\n|---|---|\n{}",
        (0..120)
            .map(|i| format!("| x{i} | y |\n"))
            .collect::<String>()
    );
    let fallback = render_blocks(&big, None).unwrap();
    assert_eq!(fallback[0]["type"], "rich_text");
    assert_eq!(fallback[0]["elements"][0]["type"], "rich_text_preformatted");

    let dividers = (0..MAX_BLOCKS + 10)
        .map(|_| "---")
        .collect::<Vec<_>>()
        .join("\n\n");
    assert!(render_blocks(&dividers, None).is_none());

    let invalid = vec![
        json!({"type": "section", "text": {"type": "mrkdwn", "text": "x".repeat(4000)}}),
        json!({"type": "section", "text": {"type": "mrkdwn", "text": "  "}}),
        json!({"type": "actions", "elements": []}),
        json!({"type": "table", "rows": [], "column_settings": [null, {"align": "left"}]}),
    ];
    let sanitized = sanitize_blocks(Some(invalid)).unwrap();
    assert_eq!(sanitized.len(), 1);
    assert!(
        sanitized[0]["text"]["text"]
            .as_str()
            .unwrap()
            .chars()
            .count()
            <= MAX_SECTION_TEXT
    );
}

#[tokio::test]
async fn block_kit_is_opt_in_integrates_on_send_and_final_edits_and_falls_back() {
    let (fake, base) = server().await;
    let default = platform(&base);
    assert!(
        default
            .send("C1", "# Title\n\nbody", None, None)
            .await
            .success
    );
    assert!(fake.bodies("chat.postMessage")[0].get("blocks").is_none());

    let extra = BTreeMap::from([
        ("rich_blocks".to_owned(), json!(true)),
        ("feedback_buttons".to_owned(), json!(true)),
    ]);
    let adapter = platform(&base).with_extra(extra);
    assert!(
        adapter
            .send("C1", "# Title\n\n- a\n  - b", None, None)
            .await
            .success
    );
    let post = fake.bodies("chat.postMessage").pop().unwrap();
    assert!(post["text"].is_string());
    let blocks = post["blocks"].as_array().unwrap();
    assert_eq!(blocks[0]["type"], "header");
    assert_eq!(blocks.last().unwrap()["type"], "context_actions");

    // Streaming edits stay plain; finalize edits get Block Kit.
    let before = fake.bodies("chat.update").len();
    assert!(
        adapter
            .edit_message_with("C1", "111.2", "# Title\n\nbody", false, None)
            .await
            .success
    );
    assert!(fake.bodies("chat.update")[before].get("blocks").is_none());
    assert!(
        adapter
            .edit_message_with("C1", "111.2", "# Title\n\nbody", true, None)
            .await
            .success
    );
    assert!(
        fake.bodies("chat.update")[before + 1]
            .get("blocks")
            .is_some()
    );

    // Rejected blocks retry once with blocks=[] and text only.
    fake.failures.lock().unwrap().push((
        "chat.update".to_owned(),
        200,
        None,
        json!({"ok": false, "error": "invalid_blocks"}),
    ));
    let before = fake.bodies("chat.update").len();
    let result = adapter
        .edit_message_with("C1", "111.2", "# Title\n\nbody", true, None)
        .await;
    assert!(result.success);
    let updates = &fake.bodies("chat.update")[before..];
    assert_eq!(updates.len(), 2);
    assert!(updates[0].get("blocks").is_some());
    assert_eq!(updates[1]["blocks"], json!([]));

    let markdown = platform(&base).with_extra(BTreeMap::from([(
        "markdown_blocks".to_owned(),
        json!(true),
    )]));
    assert!(
        markdown
            .send("C1", "| a | b |\n|---|---|\n| 1 | 2 |", None, None)
            .await
            .success
    );
    let post = fake.bodies("chat.postMessage").pop().unwrap();
    assert_eq!(post["blocks"][0]["type"], "markdown");
    assert!(post["text"].is_string());
}

#[tokio::test]
async fn native_streaming_drafts_append_delta_strip_cursor_seal_and_recover() {
    let (fake, base) = server().await;
    let adapter = platform(&base);
    assert!(adapter.capabilities().supports_draft_streaming);
    let meta = json!({"thread_id": "111.000", "user_id": "U123"});

    let first = adapter.send_draft("D1", 7, "Hello wo", Some(&meta)).await;
    assert!(first.success);
    assert_eq!(first.message_id.as_deref(), Some("123.0"));
    let start = fake.bodies("chat.startStream").pop().unwrap();
    assert_eq!(start["channel"], "D1");
    assert_eq!(start["thread_ts"], "111.000");
    assert_eq!(start["markdown_text"], "Hello wo");
    assert_eq!(start["recipient_user_id"], "U123");

    assert!(
        adapter
            .send_draft("D1", 7, "Hello world!", Some(&meta))
            .await
            .success
    );
    assert_eq!(
        fake.bodies("chat.appendStream").last().unwrap()["markdown_text"],
        "rld!"
    );

    let before = fake.bodies("chat.appendStream").len();
    assert!(
        !adapter
            .send_draft("D1", 7, "Hello \u{2589}", Some(&meta))
            .await
            .success
    );
    // Prefix mismatch sealed the open stream.
    assert_eq!(fake.bodies("chat.stopStream").len(), 1);
    assert_eq!(fake.bodies("chat.appendStream").len(), before);

    // Fresh stream, cursor glyph stripped, then final send seals with remaining delta only.
    assert!(
        adapter
            .send_draft("D1", 8, "Hello \u{2589}", Some(&meta))
            .await
            .success
    );
    assert_eq!(
        fake.bodies("chat.startStream").last().unwrap()["markdown_text"],
        "Hello"
    );
    let posts = fake.bodies("chat.postMessage").len();
    let final_result = adapter
        .send("D1", "Hello world, done.", None, Some(&meta))
        .await;
    assert!(final_result.success);
    assert_eq!(final_result.message_id.as_deref(), Some("123.1"));
    assert_eq!(
        fake.bodies("chat.stopStream").last().unwrap()["markdown_text"],
        " world, done."
    );
    assert_eq!(fake.bodies("chat.postMessage").len(), posts);

    // Expired stream reopens seeded with only the unsent tail.
    fake.failures.lock().unwrap().push((
        "chat.appendStream".to_owned(),
        200,
        None,
        json!({"ok": false, "error": "message_not_in_streaming_state"}),
    ));
    let reopened = adapter.send_draft("D1", 9, "Hello", Some(&meta)).await;
    assert!(reopened.success);
    let expired = adapter
        .send_draft("D1", 9, "Hello world!", Some(&meta))
        .await;
    assert!(expired.success);
    assert_eq!(
        fake.bodies("chat.startStream").last().unwrap()["markdown_text"],
        " world!"
    );

    // Feature-gate rejection disables native streaming capability.
    fake.failures.lock().unwrap().push((
        "chat.startStream".to_owned(),
        200,
        None,
        json!({"ok": false, "error": "not_allowed"}),
    ));
    let failed = adapter.send_draft("D1", 10, "new", Some(&meta)).await;
    assert!(!failed.success);
    assert!(!adapter.capabilities().supports_draft_streaming);
}

#[tokio::test]
async fn media_upload_enforces_policy_and_supports_external_upload_flow() {
    let (fake, base) = server().await;
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path();
    let secret = profile.join(".env");
    std::fs::write(&secret, "TOKEN=secret").unwrap();
    let sensitive = platform(&base)
        .with_profile(profile)
        .with_media_policy(MediaPolicy::from_config("", profile));
    let before = fake.bodies("files.getUploadURLExternal").len();
    let blocked = sensitive
        .send_media(
            "C1",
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
    assert_eq!(fake.bodies("files.getUploadURLExternal").len(), before);
    assert!(fake.uploads.lock().unwrap().is_empty());

    let cache = profile.join("cache/images");
    std::fs::create_dir_all(&cache).unwrap();
    let image = cache.join("ok.png");
    std::fs::write(&image, b"png-bytes").unwrap();
    let uploaded = sensitive
        .send_media(
            "C1",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: image.to_string_lossy().into_owned(),
                mime_type: Some("image/png".into()),
                file_name: Some("ok.png".into()),
            },
            Some("caption here"),
        )
        .await;
    assert!(uploaded.success, "{:?}", uploaded.error);
    assert_eq!(uploaded.message_id.as_deref(), Some("F1"));
    let get_url = fake.bodies("files.getUploadURLExternal").pop().unwrap();
    assert_eq!(get_url["filename"], "ok.png");
    assert_eq!(get_url["length"], 9);
    let upload_body = fake.uploads.lock().unwrap().last().unwrap().clone();
    assert!(upload_body.windows(9).any(|window| window == b"png-bytes"));
    assert!(upload_body.windows(7).any(|window| window == b"ok.png\""));
    let complete = fake.bodies("files.completeUploadExternal").pop().unwrap();
    assert_eq!(complete["channel_id"], "C1");
    assert_eq!(complete["initial_comment"], "caption here");

    // Unsafe remote URL is rejected before any network call (SSRF guard).
    let unsafe_result = platform(&base)
        .send_media(
            "C1",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: "http://169.254.169.254/latest/meta-data/".into(),
                mime_type: None,
                file_name: None,
            },
            None,
        )
        .await;
    assert!(!unsafe_result.success);
    assert!(unsafe_result.error.unwrap_or_default().contains("Blocked"));
}

#[test]
fn slack_cdn_allowlist_only_accepts_https_slack_hosts() {
    assert!(media::is_slack_cdn_url(
        "https://files.slack.com/files-pri/T1-F1/a.png"
    ));
    assert!(media::is_slack_cdn_url("https://files-origin.slack.com/x"));
    assert!(!media::is_slack_cdn_url(
        "https://files.slack.com.evil.example.com/x"
    ));
    assert!(!media::is_slack_cdn_url("http://files.slack.com/x"));
    assert!(!media::is_slack_cdn_url("https://169.254.169.254/x"));
}

#[tokio::test]
async fn inbound_media_files_cache_when_allowed_and_deny_ssrf_by_default() {
    let (fake, base) = server().await;
    let temp = tempfile::tempdir().unwrap();
    let adapter = platform(&base)
        .with_profile(temp.path())
        .with_allow_private_urls(true);
    let (sender, mut receiver) = mpsc::channel(4);
    let payload = json!({
        "team_id": "T1",
        "event": {
            "type": "message", "channel": "C1", "channel_type": "channel",
            "user": "U2", "text": "look <@UBOT>", "ts": "1900.000001",
            "files": [{
                "id": "F1", "name": "pic.png", "mimetype": "image/png", "size": 14,
                "url_private_download": format!("{base}/files/pic.png"),
            }]
        }
    });
    let adapter = adapter.with_env(|name| (name == "SLACK_ALLOWED_USERS").then(|| "U2".to_owned()));
    let _ = adapter.handle_event_payload(&payload, &sender).await;
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("event with media");
    assert_eq!(event.message_type, MessageType::Photo);
    assert_eq!(event.media.len(), 1);
    let cached = std::path::Path::new(&event.media[0].location);
    assert!(
        cached.is_file(),
        "expected cached file at {}",
        cached.display()
    );
    assert!(cached.starts_with(temp.path().join("cache").join("images")));
    assert_eq!(std::fs::read(cached).unwrap(), b"\x89PNG\r\n\x1a\npngbytes");

    // Default strict policy blocks loopback before touching the network.
    let strict = platform(&base).with_profile(temp.path());
    let (sender, mut receiver) = mpsc::channel(4);
    let payload2 = json!({
        "team_id": "T1",
        "event": {
            "type": "message", "channel": "C1", "channel_type": "channel",
            "user": "U2", "text": "look <@UBOT>", "ts": "1900.000002",
            "files": [{
                "id": "F2", "name": "evil.png", "mimetype": "image/png", "size": 5,
                "url_private_download": "http://169.254.169.254/latest/meta-data/",
            }]
        }
    });
    let _ = strict.handle_event_payload(&payload2, &sender).await;
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("event with denied media notice");
    assert!(
        event.text.contains("[Slack attachment notice]"),
        "{}",
        event.text
    );
    assert_eq!(
        event.media[0].location,
        "http://169.254.169.254/latest/meta-data/"
    );
    let _ = fake;
}

#[tokio::test]
async fn interactive_blocks_authorize_slash_confirms_clarify_and_slash_envelopes() {
    let (fake, base) = server().await;
    let adapter = Arc::new(
        platform(&base)
            .with_env(|name| (name == "SLACK_ALLOWED_USERS").then(|| "U_OWNER".to_owned())),
    );
    assert!(adapter.connect().await.unwrap());
    let posts = fake.bodies("chat.postMessage").len();
    let approval = adapter
        .send_exec_approval("C1", "rm -rf /important", "sess-1", Some("dangerous"))
        .await;
    assert!(approval.success);
    let approval_ts = approval.message_id.unwrap();
    let posted = fake.bodies("chat.postMessage").pop().unwrap();
    assert_eq!(posted["blocks"][0]["type"], "section");
    assert!(
        posted["blocks"][0]["text"]["text"]
            .as_str()
            .unwrap()
            .contains("rm -rf /important")
    );
    assert!(
        posted["blocks"][0]["text"]["text"]
            .as_str()
            .unwrap()
            .contains("dangerous")
    );
    let action_ids: Vec<String> = posted["blocks"][1]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|element| element["action_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(
        action_ids,
        vec![
            "hermes_approve_once",
            "hermes_approve_session",
            "hermes_approve_always",
            "hermes_deny"
        ]
    );

    // Smart-deny card hides persistent approvals.
    let smart = adapter
        .send_exec_approval_with("C1", "rm -rf /", "s", None, false, true, true, true, None)
        .await;
    assert!(smart.success);
    let posted = fake.bodies("chat.postMessage").pop().unwrap();
    let ids: Vec<&str> = posted["blocks"][1]["elements"]
        .as_array()
        .unwrap()
        .iter()
        .map(|element| element["action_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["hermes_approve_once", "hermes_deny"]);
    assert!(
        posted["blocks"][0]["text"]["text"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("one operation")
    );

    // Unauthorized click: no update, no recorded decision.
    let updates_before = fake.bodies("chat.update").len();
    let block_payload = json!({
        "type": "block_actions",
        "channel": {"id": "C1"},
        "user": {"id": "U_ATTACKER", "name": "mallory"},
        "message": {"ts": approval_ts, "blocks": posted["blocks"].clone()},
        "actions": [{"action_id": "hermes_approve_once", "value": "sess-1"}],
    });
    assert!(adapter.handle_block_actions(&block_payload).await.is_none());
    assert_eq!(fake.bodies("chat.update").len(), updates_before);
    assert!(adapter.interaction_decisions().is_empty());

    // Authorized click updates the card, removes buttons, records once, double-click ignored.
    let auth_payload = json!({
        "type": "block_actions",
        "channel": {"id": "C1"},
        "user": {"id": "U_OWNER", "name": "owner"},
        "message": {"ts": approval_ts, "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "Approve rm?"}}]},
        "actions": [{"action_id": "hermes_approve_once", "value": "sess-1"}],
    });
    let decision = adapter.handle_block_actions(&auth_payload).await.unwrap();
    assert_eq!(decision["choice"], "once");
    assert_eq!(decision["session_key"], "sess-1");
    assert_eq!(adapter.interaction_decisions().len(), 1);
    let update = fake.bodies("chat.update").pop().unwrap();
    assert_eq!(update["blocks"][1]["type"], "context");
    assert!(
        update["blocks"][1]["elements"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Approved once")
    );
    assert!(adapter.handle_block_actions(&auth_payload).await.is_none());
    assert_eq!(fake.bodies("chat.update").len(), updates_before + 1);

    // Slash-confirm and clarify cards.
    let confirm = adapter
        .send_slash_confirm("C1", "Reload MCP", "Proceed?", "sess-2", "conf-1", None)
        .await;
    assert!(confirm.success);
    let posted = fake.bodies("chat.postMessage").pop().unwrap();
    assert_eq!(
        posted["blocks"][1]["elements"][0]["action_id"],
        "hermes_confirm_once"
    );
    assert_eq!(posted["blocks"][1]["elements"][0]["value"], "sess-2|conf-1");

    let clarify = adapter
        .send_clarify(
            "C1",
            "Which environment?",
            &["staging".to_owned(), "production".to_owned()],
            "cid1",
            "sess-3",
            None,
        )
        .await;
    assert!(clarify.success);
    let posted = fake.bodies("chat.postMessage").pop().unwrap();
    let elements = posted["blocks"][1]["elements"].as_array().unwrap();
    assert_eq!(elements.len(), 3);
    assert_eq!(elements[0]["action_id"], "hermes_clarify_choice_0");
    assert_eq!(elements[0]["value"], "cid1|0");
    assert_eq!(elements[2]["action_id"], "hermes_clarify_other");
    let _ = posts;

    // Slash-request and interactive envelopes through Socket Mode.
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let adapter = adapter.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { adapter.listen(sender, shutdown).await })
    };
    wait_for_socket(&fake, 1).await;
    fake.push_envelope(
        "slash_commands",
        json!({
            "command": "/hermes", "text": "model sonnet", "channel_id": "C1",
            "user_id": "U_OWNER", "team_id": "T1",
            "response_url": format!("{base}/response"),
            "message": {"thread_ts": "123.4"},
        }),
    );
    let slash_event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("slash event");
    assert_eq!(slash_event.text, "/model sonnet");
    assert_eq!(slash_event.message_type, MessageType::Command);
    assert_eq!(slash_event.source.chat_id, "C1");
    assert_eq!(slash_event.source.thread_id.as_deref(), Some("123.4"));
    assert_eq!(slash_event.source.scope_id.as_deref(), Some("T1"));
    assert_eq!(slash_event.source.user_id.as_deref(), Some("U_OWNER"));

    // Envelope click goes through the socket handler too.
    fake.push_envelope("interactive", auth_payload);
    wait_for(|| adapter.interaction_decisions().len() == 1).await;
    shutdown.cancel();
    listener.await.unwrap().unwrap();
}

#[tokio::test]
async fn forwarded_messages_and_reaction_triggers_are_projected() {
    let (fake, base) = server().await;
    let adapter = Arc::new(
        platform(&base)
            .with_env(|name| (name == "SLACK_REACTIONS").then(|| "true".to_owned()))
            .with_extra(BTreeMap::from([(
                "reaction_triggers".to_owned(),
                json!(["eyes"]),
            )])),
    );
    assert!(adapter.connect().await.unwrap());
    let (sender, mut receiver) = mpsc::channel(4);
    let forward = json!({
        "team_id": "T1",
        "event": {
            "type": "message", "channel": "C1", "channel_type": "channel",
            "user": "U2", "text": "<@UBOT> look into this", "ts": "2000.000001",
            "attachments": [{
                "is_share": true, "is_msg_unfurl": true,
                "author_name": "Scout", "from_url": "https://acme.slack.com/archives/C1/p1",
                "text": "Original body text", "channel_name": "eng-ci",
                "files": [{"id": "F9", "name": "report.pdf", "mimetype": "application/pdf"}],
            }]
        }
    });
    let _ = adapter.handle_event_payload(&forward, &sender).await;
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("forwarded event");
    assert!(event.text.contains("look into this"));
    assert!(
        event
            .text
            .contains("Forwarded Slack message from Scout in #eng-ci")
    );
    assert!(event.text.contains("Original body text"));
    assert!(
        event
            .text
            .contains("Link: https://acme.slack.com/archives/C1/p1")
    );
    assert!(
        event
            .text
            .contains("Files: [file: report.pdf (application/pdf)] (not downloadable)")
    );
    assert!(event.text.contains("[End of forwarded message]"));

    // Reaction trigger produces a synthetic force-processed message.
    let payload = json!({
        "team_id": "T1",
        "event": {
            "type": "reaction_added", "user": "U2", "reaction": "eyes",
            "item": {"type": "message", "channel": "C1", "ts": "2000.000009"},
            "event_ts": "2000.000010",
        }
    });
    let _ = adapter.handle_event_payload(&payload, &sender).await;
    let reaction = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("reaction event");
    assert_eq!(reaction.text, "reaction:added:eyes");
    assert_eq!(reaction.message_id.as_deref(), Some("2000.000010"));
    assert_eq!(reaction.source.thread_id.as_deref(), Some("2000.000009"));
    let _ = fake;
}

#[tokio::test]
async fn clarify_block_action_resolves_live_registry_and_refuses_unauthorized() {
    use std::sync::Arc;

    let (_fake, base) = server().await;
    let adapter = Arc::new(
        platform(&base)
            .with_env(|name| (name == "SLACK_ALLOWED_USERS").then(|| "U_OWNER".to_owned())),
    );
    assert!(adapter.connect().await.unwrap());
    let registry = Arc::new(crate::clarify::ClarifyRegistry::new());
    registry.register(
        "cid1",
        "sess-3",
        "Which environment?",
        Some(vec!["staging".to_owned(), "production".to_owned()]),
        false,
        None,
    );
    adapter.attach_clarify_registry(registry.clone());
    let waiter = {
        let registry = registry.clone();
        tokio::spawn(async move {
            registry
                .wait_for_response("cid1", Some(Duration::from_secs(2)), None)
                .await
        })
    };
    let clarify = adapter
        .send_clarify(
            "C1",
            "Which environment?",
            &["staging".to_owned(), "production".to_owned()],
            "cid1",
            "sess-3",
            None,
        )
        .await;
    assert!(clarify.success);
    let ts = clarify.message_id.unwrap();
    let payload = |user: &str| {
        json!({
            "type": "block_actions",
            "channel": {"id": "C1"},
            "user": {"id": user, "name": "owner"},
            "message": {"ts": ts, "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": "Which?"}}]},
            "actions": [{"action_id": "hermes_clarify_choice_1", "value": "cid1|1"}],
        })
    };
    assert!(
        adapter
            .handle_block_actions(&payload("U_INTRUDER"))
            .await
            .is_none()
    );
    assert!(registry.get_pending("cid1").is_some());
    let decision = adapter
        .handle_block_actions(&payload("U_OWNER"))
        .await
        .unwrap();
    assert_eq!(decision["clarify_id"], "cid1");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .unwrap()
            .unwrap()
            .as_deref(),
        Some("production")
    );
    assert!(registry.get_pending("cid1").is_none());
}

#[tokio::test]
async fn shared_approval_blocks_authorize_resolve_and_retire_card() {
    let (fake, base) = server().await;
    let adapter =
        Arc::new(platform(&base).with_env(|name| {
            (name == "SLACK_ALLOWED_USERS").then(|| "U_OWNER,U_GUEST".to_owned())
        }));
    assert!(adapter.connect().await.unwrap());
    let registry = Arc::new(crate::approval::ApprovalRegistry::default());
    adapter.attach_approval_registry(registry.clone());
    let request_id = registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-shared",
        tool_name: "terminal",
        description: "rm -rf /important",
        allow_once: true,
        allow_session: true,
        allow_permanent: true,
        smart_denied: false,
        authority: crate::approval::ApprovalAuthority {
            requester_id: "U_OWNER".to_owned(),
            requester_name: "Owner".to_owned(),
            chat_type: "group".to_owned(),
            approvers: vec!["U_OWNER".to_owned()],
            ..Default::default()
        },
        source: None,
    });
    let card = crate::approval::ApprovalCard {
        request_id: request_id.clone(),
        session_key: "sess-shared".to_owned(),
        command: "rm -rf /important".to_owned(),
        description: Some("dangerous".to_owned()),
        allow_once: true,
        allow_session: true,
        allow_permanent: true,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    let approval = adapter.send_approval_card("C1", &card, None).await;
    assert!(approval.success);
    let ts = approval.message_id.unwrap();
    let posted = fake.bodies("chat.postMessage").pop().unwrap();
    let blocks = posted["blocks"].clone();
    let payload = |user: &str, name: &str| {
        json!({
            "type": "block_actions",
            "channel": {"id": "C1"},
            "user": {"id": user, "name": name},
            "message": {"ts": ts, "blocks": blocks.clone()},
            "actions": [{"action_id": "hermes_approve_once", "value": "sess-shared"}],
        })
    };
    // Allowed member but not the requester: ephemeral refusal, request stays pending.
    let updates_before = fake.bodies("chat.update").len();
    assert!(
        adapter
            .handle_block_actions(&payload("U_GUEST", "guest"))
            .await
            .is_none()
    );
    let ephemeral = fake.bodies("chat.postEphemeral").pop().unwrap();
    assert_eq!(ephemeral["channel"], json!("C1"));
    assert_eq!(ephemeral["user"], json!("U_GUEST"));
    assert!(
        ephemeral["text"]
            .as_str()
            .unwrap()
            .contains("Only Owner can answer this approval.")
    );
    assert_eq!(fake.bodies("chat.update").len(), updates_before);
    assert!(registry.get_pending(&request_id).is_some());
    assert!(adapter.interaction_decisions().is_empty());

    let decision = adapter
        .handle_block_actions(&payload("U_OWNER", "owner"))
        .await
        .unwrap();
    assert_eq!(decision["choice"], json!("once"));
    assert_eq!(decision["session_key"], json!("sess-shared"));
    assert!(registry.get_pending(&request_id).is_none());
    let update = fake.bodies("chat.update").pop().unwrap();
    assert!(
        update["blocks"]
            .to_string()
            .contains("Approved once by owner")
    );
    assert!(!update["blocks"].to_string().contains("hermes_approve_once"));

    // Retiring a timed-out card rewrites it with a context notice and no action buttons.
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
    assert!(adapter.send_approval_card("C1", &card, None).await.success);
    registry.settle_timeout(&second);
    adapter
        .retire_approval_card(&second, crate::approval::APPROVAL_CANCELLED_NOTICE)
        .await;
    let update = fake.bodies("chat.update").pop().unwrap();
    assert_eq!(update["blocks"][1]["type"], json!("context"));
    assert!(
        update["blocks"][1]["elements"][0]["text"]
            .as_str()
            .unwrap()
            .contains(crate::approval::APPROVAL_CANCELLED_NOTICE)
    );
}

#[tokio::test]
async fn approval_cards_make_truncated_commands_deny_only_and_show_shared_deadline() {
    let (fake, base) = server().await;
    let adapter = platform(&base);
    assert!(adapter.connect().await.unwrap());
    let long_command = format!("python deploy.py {}", "x".repeat(4000));
    let sent = adapter
        .send_exec_approval_with(
            "C1",
            &long_command,
            "sess-long",
            Some(&"r".repeat(1200)),
            true,
            true,
            true,
            false,
            None,
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let posted = fake.bodies("chat.postMessage").pop().unwrap();
    let section = posted["blocks"][0]["text"]["text"].as_str().unwrap();
    assert!(section.chars().count() <= MAX_SECTION_TEXT);
    assert!(section.contains("preview truncated"), "{section}");
    assert!(section.contains("only Deny"), "{section}");
    assert!(section.contains("xxxx"), "{section}");
    let actions = posted["blocks"][1]["elements"].as_array().unwrap();
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["action_id"], json!("hermes_deny"));

    let card = crate::approval::ApprovalCard {
        request_id: "req-deadline".to_owned(),
        session_key: "sess-deadline".to_owned(),
        command: "make check".to_owned(),
        description: Some("dangerous".to_owned()),
        allow_once: true,
        allow_session: true,
        allow_permanent: true,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    assert!(adapter.send_approval_card("C1", &card, None).await.success);
    let posted = fake.bodies("chat.postMessage").pop().unwrap();
    let section = posted["blocks"][0]["text"]["text"].as_str().unwrap();
    assert!(section.contains("within 90 seconds"), "{section}");
    assert!(section.contains("NOT run"), "{section}");
    assert_eq!(posted["blocks"][1]["elements"].as_array().unwrap().len(), 4);
}

#[test]
fn dedup_ttl_env_and_extra_are_configurable_and_fake_clock_expires() {
    let adapter = platform("http://127.0.0.1:1")
        .with_env(|name| (name == "SLACK_DEDUP_TTL_SECONDS").then(|| "120".to_owned()));
    assert_eq!(adapter.dedup_ttl(), Duration::from_secs(120));
    let t0 = std::time::Instant::now();
    assert!(!adapter.dedup_duplicate_at("T1:event", t0));
    assert!(adapter.dedup_duplicate_at("T1:event", t0 + Duration::from_secs(119)));
    assert!(!adapter.dedup_duplicate_at("T1:event", t0 + Duration::from_secs(121)));

    let extra_adapter = platform("http://127.0.0.1:1")
        .with_env(|_| None)
        .with_extra(BTreeMap::from([(
            "dedup_ttl_seconds".to_owned(),
            json!(300),
        )]));
    assert_eq!(extra_adapter.dedup_ttl(), Duration::from_secs(300));
    assert_eq!(
        parse_dedup_ttl_seconds(Some(60.0)),
        Some(Duration::from_secs(60))
    );
    assert!(parse_dedup_ttl_seconds(Some(f64::NAN)).is_none());
    assert!(parse_dedup_ttl_seconds(Some(0.0)).is_none());
    assert!(parse_dedup_ttl_seconds(Some(-5.0)).is_none());
    assert_eq!(
        parse_dedup_ttl_seconds(Some(1e12)),
        Some(Duration::from_secs(7 * 24 * 3600))
    );
}

#[tokio::test]
async fn assistant_lifecycle_sets_suggested_prompts_and_titles_thread() {
    let (fake, base) = server().await;
    let extra = BTreeMap::from([(
        "suggested_prompts".to_owned(),
        json!({
            "title": "Try these",
            "prompts": [
                {"title": "Summarize", "message": "Summarize this thread"},
                {"title": "", "message": "skip invalid"},
                {"title": "Plan", "message": "Plan the launch"}
            ]
        }),
    )]);
    let adapter = Arc::new(platform(&base).with_extra(extra));
    assert!(adapter.connect().await.unwrap());
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listener = {
        let adapter = adapter.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { adapter.listen(sender, shutdown).await })
    };
    wait_for_socket(&fake, 1).await;

    fake.push_event(json!({
        "type": "assistant_thread_started",
        "assistant_thread": {
            "channel_id": "D1",
            "thread_ts": "1710.000001",
            "user_id": "U1",
            "context": {"channel_id": "C9"}
        }
    }));
    for _ in 0..200 {
        if !fake
            .bodies("assistant.threads.setSuggestedPrompts")
            .is_empty()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let suggested = fake
        .bodies("assistant.threads.setSuggestedPrompts")
        .pop()
        .unwrap();
    assert_eq!(suggested["channel_id"], json!("D1"));
    assert_eq!(suggested["thread_ts"], json!("1710.000001"));
    assert_eq!(suggested["title"], json!("Try these"));
    assert_eq!(suggested["prompts"].as_array().unwrap().len(), 2);
    assert_eq!(suggested["prompts"][0]["title"], json!("Summarize"));

    fake.push_event(json!({
        "type": "message", "channel": "D1", "channel_type": "im",
        "user": "U1", "text": "Plan the launch   for Friday", "ts": "1710.000002",
        "thread_ts": "1710.000001", "team": "T1", "client_msg_id": "m-assistant"
    }));
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("assistant message");
    assert_eq!(event.text, "Plan the launch   for Friday");
    for _ in 0..200 {
        if !fake.bodies("assistant.threads.setTitle").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let title = fake.bodies("assistant.threads.setTitle").pop().unwrap();
    assert_eq!(title["channel_id"], json!("D1"));
    assert_eq!(title["thread_ts"], json!("1710.000001"));
    assert_eq!(title["title"], json!("Plan the launch for Friday"));

    // Slash commands never title the thread.
    fake.push_event(json!({
        "type": "message", "channel": "D1", "channel_type": "im",
        "user": "U1", "text": "/new", "ts": "1710.000003",
        "thread_ts": "1710.000001", "team": "T1", "client_msg_id": "m-cmd"
    }));
    let _ = recv_within(&mut receiver, Duration::from_secs(2)).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(fake.bodies("assistant.threads.setTitle").len(), 1);

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), listener).await;
}

// ----- Extension depth: hydration, model picker, vault code, app-token lock, workspaces -----

#[tokio::test]
async fn thread_hydration_prepends_context_and_caches_root_images() {
    let (fake, base) = server().await;
    let temp = tempfile::tempdir().unwrap();
    let adapter = platform(&base)
        .with_profile(temp.path())
        .with_allow_private_urls(true)
        .with_env(|name| (name == "SLACK_ALLOWED_USERS").then(|| "U1".to_owned()));
    assert!(adapter.connect().await.unwrap());
    fake.reply_threads.lock().unwrap().insert(
        "100.1".to_owned(),
        vec![
            json!({
                "ts": "100.1", "user": "U1", "text": "please see chart",
                "files": [{
                    "id": "F1", "name": "chart.png", "mimetype": "image/png",
                    "url_private_download": format!("{base}/files/chart.png"),
                }],
            }),
            json!({"ts": "100.2", "user": "U2", "text": "old note"}),
            json!({"ts": "100.25", "user": "U2", "text": "missed while offline"}),
        ],
    );
    let (sender, mut receiver) = mpsc::channel(4);
    let payload = json!({
        "team_id": "T1",
        "event": {
            "type": "message", "channel": "C1", "channel_type": "channel",
            "user": "U1", "text": "<@UBOT> explain", "ts": "100.3", "thread_ts": "100.1",
        }
    });
    assert!(adapter.handle_event_payload(&payload, &sender).await);
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("thread event");
    assert!(
        event
            .text
            .starts_with("[Thread context — prior messages in this thread"),
        "{}",
        event.text
    );
    assert!(
        event.text.contains("[thread parent] Ann: please see chart"),
        "{}",
        event.text
    );
    assert!(
        event
            .text
            .contains("[unverified] Bob: missed while offline"),
        "{}",
        event.text
    );
    assert!(event.text.ends_with("explain"));
    assert_eq!(event.media.len(), 1);
    assert_eq!(event.message_type, MessageType::Photo);
    let cached = std::path::Path::new(&event.media[0].location);
    assert!(cached.is_file(), "{}", cached.display());
    assert!(cached.starts_with(temp.path().join("cache").join("images")));
    assert_eq!(std::fs::read(cached).unwrap(), b"\x89PNG\r\n\x1a\npngbytes");
    assert_eq!(
        adapter.get_thread_watermark("C1", "100.1", "T1").as_deref(),
        Some("100.3")
    );
    assert_eq!(adapter.thread_rehydration_checked.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn thread_rehydration_uses_persisted_watermark_and_skips_repeat_fetches() {
    let (fake, base) = server().await;
    let extra = BTreeMap::from([("free_response_channels".to_owned(), json!(["C1"]))]);
    let adapter = platform(&base)
        .with_extra(extra)
        .with_env(|name| (name == "SLACK_ALLOWED_USERS").then(|| "U1".to_owned()));
    assert!(adapter.connect().await.unwrap());
    fake.reply_threads.lock().unwrap().insert(
        "100.1".to_owned(),
        vec![
            json!({"ts": "100.1", "user": "U1", "text": "root text"}),
            json!({"ts": "100.2", "user": "U1", "text": "old reply"}),
            json!({"ts": "100.25", "user": "U1", "text": "missed while offline"}),
        ],
    );
    adapter.set_thread_watermark("C1", "100.1", "T1", "100.2");
    let (sender, mut receiver) = mpsc::channel(8);

    // First ordinary reply after a restart: rehydrate only the delta past the persisted watermark.
    let first = json!({
        "team_id": "T1",
        "event": {
            "type": "message", "channel": "C1", "channel_type": "channel",
            "user": "U1", "text": "<@UBOT> continue", "ts": "100.3", "thread_ts": "100.1",
        }
    });
    assert!(adapter.handle_event_payload(&first, &sender).await);
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("rehydrated event");
    assert!(
        event.text.contains("missed while offline"),
        "{}",
        event.text
    );
    assert!(!event.text.contains("old reply"));
    assert!(!event.text.contains("root text"));
    assert!(event.text.ends_with("continue"));
    let replies_after_first = fake.bodies("conversations.replies").len();
    assert_eq!(replies_after_first, 1);
    assert_eq!(
        adapter.get_thread_watermark("C1", "100.1", "T1").as_deref(),
        Some("100.3")
    );

    // An active-thread @mention refreshes the delta (one more fetch), still with no new context.
    let second = json!({
        "team_id": "T1",
        "event": {
            "type": "message", "channel": "C1", "channel_type": "channel",
            "user": "U1", "text": "<@UBOT> second", "ts": "100.4", "thread_ts": "100.1",
        }
    });
    assert!(adapter.handle_event_payload(&second, &sender).await);
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("second event");
    assert_eq!(event.text, "second");
    assert_eq!(
        fake.bodies("conversations.replies").len(),
        replies_after_first + 1
    );
    assert_eq!(
        adapter.get_thread_watermark("C1", "100.1", "T1").as_deref(),
        Some("100.4")
    );

    // A later plain reply only advances the watermark; no further API fetch.
    let third = json!({
        "team_id": "T1",
        "event": {
            "type": "message", "channel": "C1", "channel_type": "channel",
            "user": "U1", "text": "plain follow up", "ts": "100.5", "thread_ts": "100.1",
        }
    });
    assert!(adapter.handle_event_payload(&third, &sender).await);
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("third event");
    assert_eq!(event.text, "plain follow up");
    assert_eq!(
        fake.bodies("conversations.replies").len(),
        replies_after_first + 1
    );
    assert_eq!(
        adapter.get_thread_watermark("C1", "100.1", "T1").as_deref(),
        Some("100.5")
    );
}

#[tokio::test]
async fn model_picker_drills_down_switches_models_and_handles_cancel_expiry_author() {
    let (fake, base) = server().await;
    let adapter = platform(&base)
        .with_env(|name| (name == "SLACK_ALLOW_ALL_USERS").then(|| "true".to_owned()));
    assert!(adapter.connect().await.unwrap());
    let calls = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
    let calls_clone = calls.clone();
    let callback: ModelSelectedCallback = Arc::new(move |chat, model, provider| {
        let calls = calls_clone.clone();
        Box::pin(async move {
            calls.lock().unwrap().push((chat, model, provider));
            Ok("Switched!".to_owned())
        })
    });
    let providers = vec![
        json!({"slug": "openrouter", "name": "OpenRouter", "models": ["anthropic/claude-sonnet-4", "openai/gpt-5"], "total_models": 2}),
        json!({"slug": "anthropic", "name": "Anthropic", "models": ["claude-sonnet-4-20250514"], "total_models": 1}),
    ];
    let sent = adapter
        .send_model_picker(
            "C1",
            &providers,
            "gpt-5-mini",
            "openrouter",
            "sess-1",
            Some(callback.clone()),
            Some(&json!({"team_id": "T1", "user_id": "U1", "thread_id": "100.1"})),
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let msg_ts = sent.message_id.clone().unwrap();
    let posted = fake.bodies("chat.postMessage").pop().unwrap();
    assert_eq!(posted["thread_ts"], json!("100.1"));
    assert_eq!(
        posted["blocks"][1]["elements"][0]["action_id"],
        json!("hermes_model_provider")
    );
    assert_eq!(
        posted["blocks"][1]["elements"][0]["options"][0]["value"],
        json!("0")
    );
    assert_eq!(
        posted["blocks"][1]["elements"][1]["action_id"],
        json!("hermes_model_cancel")
    );

    // Another user's click is refused privately without mutating the picker.
    let refused = json!({
        "type": "block_actions", "team": {"id": "T1"},
        "channel": {"id": "C1"}, "user": {"id": "U2", "name": "bob"},
        "message": {"ts": msg_ts, "thread_ts": "100.1"},
        "actions": [{"action_id": "hermes_model_provider", "selected_option": {"value": "1"}}],
    });
    assert!(adapter.handle_block_actions(&refused).await.is_none());
    assert!(
        fake.bodies("chat.postEphemeral").last().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("Only <@U1>")
    );
    assert!(
        adapter
            .model_picker_state
            .lock()
            .unwrap()
            .contains_key(&format!("T1:{msg_ts}"))
    );

    // Provider select advances to the model stage for that provider.
    let pick_provider = json!({
        "type": "block_actions", "team": {"id": "T1"},
        "channel": {"id": "C1"}, "user": {"id": "U1", "name": "owner"},
        "message": {"ts": msg_ts, "thread_ts": "100.1"},
        "actions": [{"action_id": "hermes_model_provider", "selected_option": {"value": "1"}}],
    });
    assert!(adapter.handle_block_actions(&pick_provider).await.is_none());
    let update = fake.bodies("chat.update").pop().unwrap();
    assert_eq!(
        update["blocks"][1]["elements"][0]["action_id"],
        json!("hermes_model_model")
    );
    assert_eq!(
        update["blocks"][1]["elements"][1]["action_id"],
        json!("hermes_model_back")
    );

    // Back returns to the provider stage; then model select runs the callback and records.
    let back = json!({
        "type": "block_actions", "team": {"id": "T1"},
        "channel": {"id": "C1"}, "user": {"id": "U1", "name": "owner"},
        "message": {"ts": msg_ts, "thread_ts": "100.1"},
        "actions": [{"action_id": "hermes_model_back", "value": "anthropic"}],
    });
    assert!(adapter.handle_block_actions(&back).await.is_none());
    let update = fake.bodies("chat.update").pop().unwrap();
    assert_eq!(
        update["blocks"][1]["elements"][0]["action_id"],
        json!("hermes_model_provider")
    );
    let pick_provider_again = pick_provider.clone();
    assert!(
        adapter
            .handle_block_actions(&pick_provider_again)
            .await
            .is_none()
    );
    let pick_model = json!({
        "type": "block_actions", "team": {"id": "T1"},
        "channel": {"id": "C1"}, "user": {"id": "U1", "name": "owner"},
        "message": {"ts": msg_ts, "thread_ts": "100.1"},
        "actions": [{"action_id": "hermes_model_model", "selected_option": {"value": "0"}}],
    });
    let decision = adapter.handle_block_actions(&pick_model).await.unwrap();
    assert_eq!(decision["kind"], json!("model_picker"));
    assert_eq!(decision["model_id"], json!("claude-sonnet-4-20250514"));
    assert_eq!(decision["provider_slug"], json!("anthropic"));
    assert_eq!(decision["success"], json!(true));
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        &[(
            "C1".to_owned(),
            "claude-sonnet-4-20250514".to_owned(),
            "anthropic".to_owned()
        )]
    );
    let updates = fake.bodies("chat.update");
    assert!(updates.iter().any(|body| {
        body["blocks"][0]["text"]["text"]
            .as_str()
            .is_some_and(|text| text.contains("Model switched"))
    }));
    assert!(
        !adapter
            .model_picker_state
            .lock()
            .unwrap()
            .contains_key(&format!("T1:{msg_ts}"))
    );

    // Stale controls visibly expire; Cancel dismisses a live picker.
    let stale = json!({
        "type": "block_actions", "team": {"id": "T1"},
        "channel": {"id": "C1"}, "user": {"id": "U1", "name": "owner"},
        "message": {"ts": "999.999"},
        "actions": [{"action_id": "hermes_model_cancel", "value": "cancel"}],
    });
    assert!(adapter.handle_block_actions(&stale).await.is_none());
    let update = fake.bodies("chat.update").pop().unwrap();
    assert!(
        update["blocks"][0]["text"]["text"]
            .as_str()
            .unwrap()
            .contains("expired")
    );

    let second = adapter
        .send_model_picker(
            "C1",
            &providers,
            "gpt-5-mini",
            "openrouter",
            "sess-1",
            Some(callback),
            Some(&json!({"team_id": "T1", "user_id": "U1"})),
        )
        .await;
    let second_ts = second.message_id.unwrap();
    let cancel = json!({
        "type": "block_actions", "team": {"id": "T1"},
        "channel": {"id": "C1"}, "user": {"id": "U1", "name": "owner"},
        "message": {"ts": second_ts},
        "actions": [{"action_id": "hermes_model_cancel", "value": "cancel"}],
    });
    assert!(adapter.handle_block_actions(&cancel).await.is_none());
    let update = fake.bodies("chat.update").pop().unwrap();
    assert!(
        update["blocks"][0]["text"]["text"]
            .as_str()
            .unwrap()
            .contains("cancelled")
    );
    assert!(adapter.model_picker_state.lock().unwrap().is_empty());
}

#[tokio::test]
async fn vault_code_modal_is_author_only_private_and_retires_the_card() {
    let (fake, base) = server().await;
    let adapter = platform(&base)
        .with_env(|name| (name == "SLACK_ALLOW_ALL_USERS").then(|| "true".to_owned()));
    assert!(adapter.connect().await.unwrap());
    let submitted = Arc::new(Mutex::new(None::<String>));
    let submitted_clone = submitted.clone();
    let submit: VaultCodeSubmit = Arc::new(move |code| {
        *submitted_clone.lock().unwrap() = Some(code);
        true
    });
    let sent = adapter
        .send_vault_code_prompt(
            "C1",
            "login.example.com",
            "one-time code",
            "U1",
            submit,
            60.0,
            Some(&json!({"team_id": "T1", "thread_id": "100.1"})),
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    let msg_ts = sent.message_id.unwrap();
    let posted = fake.bodies("chat.postMessage").pop().unwrap();
    assert_eq!(posted["thread_ts"], json!("100.1"));
    assert!(
        posted["blocks"][0]["text"]["text"]
            .as_str()
            .unwrap()
            .contains("login.example.com")
    );
    let elements = posted["blocks"][1]["elements"].as_array().unwrap();
    assert_eq!(elements[0]["action_id"], json!("hermes_vault_code_open"));
    let token = elements[0]["value"].as_str().unwrap().to_owned();

    // Another allowlisted member cannot open the modal; refused privately.
    let other_click = json!({
        "type": "block_actions", "team": {"id": "T1"},
        "channel": {"id": "C1"}, "user": {"id": "U2", "name": "bob"},
        "message": {"ts": msg_ts, "thread_ts": "100.1"},
        "actions": [{"action_id": "hermes_vault_code_open", "value": token}],
        "trigger_id": "trig-1",
    });
    assert!(adapter.handle_block_actions(&other_click).await.is_none());
    assert!(fake.bodies("views.open").is_empty());
    let ephemeral = fake.bodies("chat.postEphemeral").pop().unwrap();
    assert_eq!(ephemeral["user"], json!("U2"));
    assert!(
        ephemeral["text"]
            .as_str()
            .unwrap()
            .contains("Only the person who started")
    );

    // Author opens the private modal; the card token is opaque metadata.
    let author_click = json!({
        "type": "block_actions", "team": {"id": "T1"},
        "channel": {"id": "C1"}, "user": {"id": "U1", "name": "owner"},
        "message": {"ts": msg_ts, "thread_ts": "100.1"},
        "actions": [{"action_id": "hermes_vault_code_open", "value": token}],
        "trigger_id": "trig-1",
    });
    assert!(adapter.handle_block_actions(&author_click).await.is_none());
    let opened = fake.bodies("views.open").pop().unwrap();
    assert_eq!(opened["trigger_id"], json!("trig-1"));
    let view = opened["view"].clone();
    assert_eq!(view["callback_id"], json!("hermes_vault_code_submit"));
    assert_eq!(view["private_metadata"], json!(token));
    assert_eq!(
        view["blocks"][0]["block_id"],
        json!("hermes_vault_code_block")
    );
    assert_eq!(
        view["blocks"][0]["element"]["action_id"],
        json!("hermes_vault_code_value")
    );

    // A forged submitter from another user is refused with modal errors.
    let mut forged_view = view.clone();
    forged_view["state"] = json!({"values": {"hermes_vault_code_block": {"hermes_vault_code_value": {"value": "000000"}}}});
    let forged = json!({
        "type": "view_submission", "team": {"id": "T1"},
        "user": {"id": "U2"}, "view": forged_view,
    });
    let ack = adapter.handle_view_submission(&forged).await;
    assert_eq!(ack["response_action"], json!("errors"));
    assert!(submitted.lock().unwrap().is_none());

    // The author's submission reaches the callback, retires the card and is never recorded.
    let mut submit_view = view.clone();
    submit_view["state"] = json!({"values": {"hermes_vault_code_block": {"hermes_vault_code_value": {"value": " 123456 "}}}});
    let submission = json!({
        "type": "view_submission", "team": {"id": "T1"},
        "user": {"id": "U1"}, "view": submit_view,
    });
    let ack = adapter.handle_view_submission(&submission).await;
    assert_eq!(ack, json!({}));
    assert_eq!(submitted.lock().unwrap().as_deref(), Some("123456"));
    assert!(adapter.interaction_decisions().is_empty());
    let update = fake.bodies("chat.update").pop().unwrap();
    assert!(
        update["blocks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|block| block["type"] != json!("actions"))
    );
    assert!(
        update["blocks"][1]["elements"][0]["text"]
            .as_str()
            .unwrap()
            .contains("submitted")
    );
    assert!(!format!("{:?}", fake.bodies("views.open")).contains("123456"));
    assert!(!format!("{:?}", fake.bodies("chat.update")).contains("123456"));

    // Late/duplicate submit after retirement is refused.
    let late = adapter.handle_view_submission(&submission).await;
    assert_eq!(late["response_action"], json!("errors"));
    assert!(
        late["errors"]["hermes_vault_code_block"]
            .as_str()
            .unwrap()
            .contains("ended")
    );

    // An expired card refuses the author privately without opening a modal.
    let views_before = fake.bodies("views.open").len();
    let expired_submit: VaultCodeSubmit = Arc::new(|_| true);
    let expired = adapter
        .send_vault_code_prompt(
            "C1",
            "login.example.com",
            "",
            "U1",
            expired_submit,
            0.0,
            Some(&json!({"team_id": "T1"})),
        )
        .await;
    assert!(expired.success);
    let expired_ts = expired.message_id.unwrap();
    let expired_post = fake.bodies("chat.postMessage").pop().unwrap();
    let expired_token = expired_post["blocks"][1]["elements"][0]["value"]
        .as_str()
        .unwrap()
        .to_owned();
    let expired_click = json!({
        "type": "block_actions", "team": {"id": "T1"},
        "channel": {"id": "C1"}, "user": {"id": "U1", "name": "owner"},
        "message": {"ts": expired_ts},
        "actions": [{"action_id": "hermes_vault_code_open", "value": expired_token}],
        "trigger_id": "trig-2",
    });
    assert!(adapter.handle_block_actions(&expired_click).await.is_none());
    assert_eq!(fake.bodies("views.open").len(), views_before);
    assert!(
        fake.bodies("chat.postEphemeral").last().unwrap()["text"]
            .as_str()
            .unwrap()
            .contains("ended")
    );
}

#[tokio::test]
async fn app_token_lock_conflicts_release_on_disconnect_and_auth_failure() {
    let (fake, base) = server().await;
    let lock_dir = tempfile::tempdir().unwrap();
    let adapter = platform(&base).with_lock_dir(lock_dir.path());
    assert!(adapter.connect().await.unwrap());
    let lock_path = crate::platform_lock::scoped_lock_path(
        lock_dir.path(),
        crate::platform_lock::SLACK_APP_TOKEN_SCOPE,
        "xapp-test",
    );
    assert!(lock_path.is_file());
    adapter.disconnect().await.unwrap();
    assert!(!lock_path.exists());

    // Auth failure releases the acquired lock so a later retry can proceed.
    *fake.expect_bot_token.lock().unwrap() = "xoxb-other".into();
    let failing = platform(&base).with_lock_dir(lock_dir.path());
    assert!(failing.connect().await.is_err());
    assert!(!lock_path.exists());
    *fake.expect_bot_token.lock().unwrap() = "xoxb-test".into();

    #[cfg(unix)]
    {
        // A live foreign process holding the app token blocks connect before any auth call.
        let live_pid = 1u32;
        if hermes_config::gateway_pid::is_alive(live_pid) {
            let foreign = json!({
                "pid": live_pid,
                "start_time": hermes_config::gateway_pid::process_start_time(live_pid),
                "scope": "slack-app-token",
                "identity_hash": crate::platform_lock::scope_hash("xapp-test"),
            });
            std::fs::write(&lock_path, foreign.to_string()).unwrap();
            let auth_before = fake
                .token_calls
                .lock()
                .unwrap()
                .iter()
                .filter(|(method, _)| method == "auth.test")
                .count();
            let blocked = platform(&base).with_lock_dir(lock_dir.path());
            let error = blocked.connect().await.unwrap_err().to_string();
            assert!(error.contains("already in use"), "{error}");
            assert_eq!(
                fake.token_calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(method, _)| method == "auth.test")
                    .count(),
                auth_before
            );
        }
    }
}

#[tokio::test]
async fn multi_workspace_tokens_authenticate_route_events_and_sends() {
    let (fake, base) = server().await;
    let profile = tempfile::tempdir().unwrap();
    std::fs::write(
        profile.path().join("slack_tokens.json"),
        r#"{"T2": {"token": "xoxb-two", "team_name": "Team Two"}}"#,
    )
    .unwrap();
    fake.workspace_tokens.lock().unwrap().insert(
        "xoxb-two".to_owned(),
        (
            "T2".to_owned(),
            "UBOT2".to_owned(),
            "hermes2".to_owned(),
            "Team Two".to_owned(),
        ),
    );
    let adapter = platform(&base).with_profile(profile.path());
    assert!(adapter.connect().await.unwrap());
    assert_eq!(adapter.bot().unwrap().team_id.as_deref(), Some("T1"));
    assert_eq!(adapter.workspaces.lock().unwrap().len(), 2);
    let auth_tokens: Vec<String> = fake
        .token_calls
        .lock()
        .unwrap()
        .iter()
        .filter(|(method, _)| method == "auth.test")
        .map(|(_, token)| token.clone())
        .collect();
    assert!(auth_tokens.contains(&"xoxb-test".to_owned()));
    assert!(auth_tokens.contains(&"xoxb-two".to_owned()));

    // Event team resolution: authenticated install wins; foreign teams stay unscoped.
    assert_eq!(
        adapter.resolve_team_id(
            &json!({"team": "T2"}),
            &json!({"authorizations": [{"team_id": "T2"}]})
        ),
        "T2"
    );
    assert_eq!(
        adapter.resolve_team_id(&json!({"team": "T9"}), &json!({})),
        ""
    );
    assert_eq!(
        adapter.resolve_team_id(&json!({"team": "T2"}), &json!({"team_id": "T1"})),
        "T1"
    );
    assert_eq!(
        adapter.resolve_team_id(&json!({"team": "T2"}), &json!({})),
        "T2"
    );

    // Inbound T2 event uses the workspace bot identity and token for user/name lookups.
    let (sender, mut receiver) = mpsc::channel(4);
    let payload = json!({
        "team_id": "T2",
        "event": {
            "type": "message", "channel": "D2", "channel_type": "im",
            "user": "U1", "text": "<@UBOT2> hello two", "ts": "3000.1",
            "team": "T2", "client_msg_id": "mw1",
        }
    });
    assert!(adapter.handle_event_payload(&payload, &sender).await);
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("T2 event");
    assert_eq!(event.text, "hello two");
    assert_eq!(event.source.scope_id.as_deref(), Some("T2"));
    assert_eq!(event.source.user_name.as_deref(), Some("Ann"));
    assert!(
        fake.token_calls
            .lock()
            .unwrap()
            .iter()
            .any(|(method, token)| method == "users.info" && token == "xoxb-two")
    );

    // Outbound send with workspace metadata uses the owning workspace token.
    let sent = adapter
        .send(
            "C2",
            "hello workspace",
            None,
            Some(&json!({"team_id": "T2"})),
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    assert!(
        fake.token_calls
            .lock()
            .unwrap()
            .iter()
            .any(|(method, token)| method == "chat.postMessage" && token == "xoxb-two")
    );
    assert_eq!(
        fake.bodies("chat.postMessage").last().unwrap()["channel"],
        json!("C2")
    );
}

#[test]
fn stream_word_boundary_resume_helper_backs_up_and_handles_edge_cases() {
    // Mid-word cut backs up to the start of the broken word.
    assert_eq!(SlackPlatform::prose_resume_point("Hello world!", 8), 6);
    // Cut after a whole word with a following space keeps the cut.
    assert_eq!(SlackPlatform::prose_resume_point("Hello world!", 5), 5);
    // Exact word boundary with whitespace at the cut is preserved.
    assert_eq!(
        SlackPlatform::prose_resume_point("Here is the answer.", 19),
        19
    );
    // One long token with no whitespace keeps the original cut.
    let token = "y".repeat(120);
    let text = format!("{token}tail");
    assert_eq!(
        SlackPlatform::prose_resume_point(&text, token.len()),
        token.len()
    );
    // Fragment of the first word with a later word boundary asks for a full resend.
    assert_eq!(
        SlackPlatform::prose_resume_point("<<A-fin-stre then more", 10),
        0
    );
    // Out-of-range cuts clamp safely.
    assert_eq!(SlackPlatform::prose_resume_point("short", 99), 5);
    assert_eq!(SlackPlatform::prose_resume_point("short", 0), 0);
}

#[tokio::test]
async fn native_stream_expired_reopen_resumes_at_word_boundary() {
    let (fake, base) = server().await;
    let adapter = platform(&base);
    let meta = json!({"thread_id": "111.000", "user_id": "U123"});
    assert!(
        adapter
            .send_draft("D1", 11, "Hello wo", Some(&meta))
            .await
            .success
    );
    assert_eq!(
        fake.bodies("chat.startStream").last().unwrap()["markdown_text"],
        "Hello wo"
    );
    // Simulate the stream expiring mid-word: reopening must resend the whole broken word,
    // not start the new message at "rld!".
    fake.failures.lock().unwrap().push((
        "chat.appendStream".to_owned(),
        200,
        None,
        json!({"ok": false, "error": "message_not_in_streaming_state"}),
    ));
    let reopened = adapter
        .send_draft("D1", 11, "Hello world!", Some(&meta))
        .await;
    assert!(reopened.success, "{:?}", reopened.error);
    assert_eq!(
        fake.bodies("chat.startStream").last().unwrap()["markdown_text"],
        "world!"
    );
}

#[tokio::test]
async fn native_stream_rejected_finalize_posts_word_boundary_continuation_once() {
    let (fake, base) = server().await;
    let adapter = platform(&base);
    let meta = json!({"thread_id": "111.000", "user_id": "U123"});
    assert!(
        adapter
            .send_draft("D1", 12, "Hello wo", Some(&meta))
            .await
            .success
    );
    // Reject both the sealing append and the in-place update during finalize.
    fake.failures.lock().unwrap().push((
        "chat.stopStream".to_owned(),
        200,
        None,
        json!({"ok": false, "error": "restricted_action"}),
    ));
    fake.failures.lock().unwrap().push((
        "chat.update".to_owned(),
        200,
        None,
        json!({"ok": false, "error": "cant_update_message"}),
    ));
    let sent = adapter
        .send("D1", "Hello world, done now.", None, Some(&meta))
        .await;
    assert!(sent.success, "{:?}", sent.error);
    assert_eq!(fake.bodies("chat.stopStream").len(), 1);
    assert_eq!(fake.bodies("chat.update").len(), 1);
    let posts = fake.bodies("chat.postMessage");
    assert_eq!(posts.len(), 1);
    let text = posts[0]["text"].as_str().unwrap();
    // The continuation resumes at the word boundary (no mid-word seam, no duplicate full copy).
    assert_eq!(text, "world, done now.");
    assert!(!text.contains("Hello wo"));
}

#[tokio::test]
async fn slack_voice_clip_is_cached_as_audio_with_matching_extension_and_mime() {
    let (fake, base) = server().await;
    let temp = tempfile::tempdir().unwrap();
    let adapter = platform(&base)
        .with_profile(temp.path())
        .with_allow_private_urls(true)
        .with_env(|name| (name == "SLACK_ALLOWED_USERS").then(|| "U2".to_owned()));
    let (sender, mut receiver) = mpsc::channel(4);
    let payload = json!({
        "team_id": "T1",
        "event": {
            "type": "message", "channel": "D1", "channel_type": "im",
            "user": "U2", "text": "voice note", "ts": "1901.000001",
            "files": [{
                "id": "F1", "name": "audio_message.mp4", "mimetype": "video/mp4",
                "subtype": "slack_audio", "size": 24,
                "url_private_download": format!("{base}/files/audio_message.mp4"),
            }]
        }
    });
    assert!(adapter.handle_event_payload(&payload, &sender).await);
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("voice clip event");
    assert_eq!(event.message_type, MessageType::Voice);
    assert_eq!(event.media.len(), 1);
    let attachment = &event.media[0];
    assert_eq!(attachment.kind, MessageType::Voice);
    assert!(
        attachment
            .mime_type
            .as_deref()
            .unwrap_or("")
            .starts_with("audio/"),
        "{:?}",
        attachment.mime_type
    );
    let cached = std::path::Path::new(&attachment.location);
    assert!(cached.is_file(), "{}", cached.display());
    assert!(cached.starts_with(temp.path().join("cache").join("audio")));
    let extension = cached.extension().and_then(|ext| ext.to_str()).unwrap();
    assert!(extension == "m4a" || extension == "mp4", "{extension}");
    assert_ne!(extension, "ogg");
    assert_eq!(std::fs::read(cached).unwrap().len(), 24);
    let _ = fake;
}

#[tokio::test]
async fn workspace_scoped_caches_isolate_same_timestamp_and_threads_across_workspaces() {
    let (fake, base) = server().await;
    let adapter = platform(&base);
    // processed_ts cache is per workspace marker.
    adapter.remember_processed("T1", "2000.1");
    assert!(adapter.is_processed("T1", "2000.1"));
    assert!(!adapter.is_processed("T2", "2000.1"));

    // assistant thread cache is keyed/filtered by workspace.
    adapter.cache_assistant_thread(&json!({
        "channel_id": "C1", "thread_ts": "111.1", "team_id": "T1", "user_id": "U1",
    }));
    assert!(
        adapter
            .assistant_thread_for("T1", "C1", "111.1", Some("111.1"), "U1")
            .is_some()
    );
    assert!(
        adapter
            .assistant_thread_for("T2", "C1", "111.1", Some("111.1"), "U1")
            .is_none()
    );

    // Approval resolved/request caches are keyed by workspace marker.
    let approval = adapter
        .send_exec_approval_options(
            "D1",
            "rm -rf /tmp/x",
            "sess",
            None,
            false,
            true,
            true,
            false,
            Some("req-1"),
            Some(&json!({"team_id": "T1"})),
            None,
        )
        .await;
    assert!(approval.success);
    let ts = approval.message_id.unwrap();
    let key = adapter.marker("T1", &ts);
    assert!(adapter.approval_resolved.lock().unwrap().contains_key(&key));
    assert!(adapter.approval_requests.lock().unwrap().contains_key(&key));
    assert!(!adapter.approval_requests.lock().unwrap().contains_key(&ts));

    // last_thread and status_started caches include the workspace identity.
    let sent = adapter
        .send(
            "C1",
            "hello",
            None,
            Some(&json!({"team_id": "T1", "thread_id": "111.1"})),
        )
        .await;
    assert!(sent.success, "{:?}", sent.error);
    assert!(
        adapter
            .last_thread
            .lock()
            .unwrap()
            .contains_key(&adapter.marker("T1", "C1"))
    );
    adapter
        .send_typing_in("C1", Some(&json!({"team_id": "T1", "thread_id": "111.1"})))
        .await
        .unwrap();
    assert!(
        adapter
            .status_started
            .lock()
            .unwrap()
            .keys()
            .any(|key| key == "T1:C1:111.1")
    );
    adapter.clear_thread_status("C1", "111.1").await;
    assert!(adapter.status_started.lock().unwrap().is_empty());
    let _ = fake;
}

#[tokio::test]
async fn status_update_edits_same_bubble_and_falls_back_to_fresh_send() {
    let (fake, base) = server().await;
    let adapter = platform(&base);
    let metadata = json!({"thread_id": "100.1", "team_id": "T1"});
    let first = adapter
        .send_or_update_status("C1", "context_pressure", "compressing", Some(&metadata))
        .await;
    assert!(first.success, "{:?}", first.error);
    assert_eq!(fake.bodies("chat.postMessage").len(), 1);
    let posted = fake.bodies("chat.postMessage").pop().unwrap();
    assert_eq!(posted["thread_ts"], json!("100.1"));
    let first_ts = first.message_id.clone().unwrap();

    let second = adapter
        .send_or_update_status(
            "C1",
            "context_pressure",
            "still compressing",
            Some(&metadata),
        )
        .await;
    assert!(second.success);
    assert_eq!(fake.bodies("chat.postMessage").len(), 1);
    let update = fake.bodies("chat.update").pop().unwrap();
    assert_eq!(update["channel"], json!("C1"));
    assert_eq!(update["ts"], json!(first_ts));
    assert!(
        update["text"]
            .as_str()
            .unwrap()
            .contains("still compressing")
    );

    // Distinct status keys get independent bubbles in the same thread.
    let other = adapter
        .send_or_update_status("C1", "model_fallback", "falling back", Some(&metadata))
        .await;
    assert!(other.success);
    assert_eq!(fake.bodies("chat.postMessage").len(), 2);
    assert_eq!(fake.bodies("chat.update").len(), 1);

    // A rejected edit drops the cached ts and posts a fresh message.
    fake.failures.lock().unwrap().push((
        "chat.update".to_owned(),
        200,
        None,
        json!({"ok": false, "error": "message_not_found"}),
    ));
    let fallback = adapter
        .send_or_update_status("C1", "context_pressure", "recovered", Some(&metadata))
        .await;
    assert!(fallback.success);
    assert_eq!(fake.bodies("chat.postMessage").len(), 3);
    assert_ne!(fallback.message_id.as_deref(), Some(first_ts.as_str()));

    // Ignored channels stay suppressed.
    let extra = BTreeMap::from([("ignored_channels".to_owned(), json!(["C_IGN"]))]);
    let ignored = platform(&base).with_extra(extra);
    let blocked = ignored
        .send_or_update_status("C_IGN", "ctx", "nope", None)
        .await;
    assert!(!blocked.success);
    assert_eq!(blocked.error.as_deref(), Some("ignored_channel"));
}

#[tokio::test]
async fn native_task_card_progress_streams_reopens_on_seal_and_stops_on_disconnect() {
    let (fake, base) = server().await;
    let adapter = platform(&base);
    assert!(!adapter.native_task_cards_enabled());
    let enabled = platform(&base).with_extra(BTreeMap::from([(
        "native_task_cards".to_owned(),
        json!("true"),
    )]));
    assert!(enabled.native_task_cards_enabled());
    let metadata = json!({
        "thread_id": "thread-1",
        "slack_team_id": "T1",
        "recipient_team_id": "T1",
        "recipient_user_id": "U1",
    });
    assert!(adapter.native_task_card_destination_supported("C1", None, Some(&metadata)));
    assert!(!adapter.native_task_card_destination_supported("C1", None, None));

    let running = vec![json!({"id": "call-1", "title": "terminal", "status": "in_progress"})];
    let first = adapter
        .send_native_task_card_progress("C1", &running, None, None, Some(&metadata), None)
        .await;
    assert!(first.success, "{:?}", first.error);
    let first_ts = first.message_id.clone().unwrap();
    let start = fake.bodies("chat.startStream").pop().unwrap();
    assert_eq!(start["channel"], json!("C1"));
    assert_eq!(start["thread_ts"], json!("thread-1"));
    assert_eq!(start["task_display_mode"], json!("plan"));
    assert_eq!(start["recipient_team_id"], json!("T1"));
    assert_eq!(start["recipient_user_id"], json!("U1"));
    let append = fake.bodies("chat.appendStream").pop().unwrap();
    assert_eq!(append["channel"], json!("C1"));
    assert_eq!(append["ts"], json!(first_ts));
    assert_eq!(append["chunks"][0]["type"], json!("plan_update"));
    assert_eq!(append["chunks"][0]["title"], json!("Hermes is working"));
    assert_eq!(append["chunks"][1]["type"], json!("task_update"));
    assert_eq!(append["chunks"][1]["status"], json!("in_progress"));
    assert!(append.get("markdown_text").is_none());

    // Server-side seal reopens one fresh card carrying the full projection.
    fake.failures.lock().unwrap().push((
        "chat.appendStream".to_owned(),
        200,
        None,
        json!({"ok": false, "error": "message_not_in_streaming_state"}),
    ));
    let done = vec![
        json!({"id": "call-1", "title": "terminal", "status": "complete"}),
        json!({"id": "call-2", "title": "search", "status": "weird"}),
    ];
    let second = adapter
        .send_native_task_card_progress("C1", &done, None, None, Some(&metadata), Some("fallback"))
        .await;
    assert!(second.success, "{:?}", second.error);
    let second_ts = second.message_id.clone().unwrap();
    assert_ne!(second_ts, first_ts);
    assert_eq!(fake.bodies("chat.startStream").len(), 2);
    let appends = fake.bodies("chat.appendStream");
    assert_eq!(appends.len(), 3);
    let reopened = appends.last().unwrap();
    assert_eq!(reopened["ts"], json!(second_ts));
    let tasks: Vec<(String, String)> = reopened["chunks"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|chunk| chunk["type"] == "task_update")
        .map(|chunk| {
            (
                chunk["id"].as_str().unwrap().to_owned(),
                chunk["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        tasks,
        vec![
            ("call-1".to_owned(), "complete".to_owned()),
            ("call-2".to_owned(), "in_progress".to_owned())
        ]
    );

    // Disconnect finalizes the active native stream exactly once.
    adapter.disconnect().await.unwrap();
    let stops = fake.bodies("chat.stopStream");
    assert_eq!(stops.len(), 1);
    assert_eq!(stops[0]["ts"], json!(second_ts));
    assert!(adapter.native_task_card_streams.lock().unwrap().is_empty());
    // No tasks and no thread target fail closed without API calls.
    assert!(
        !adapter
            .send_native_task_card_progress("C1", &[], None, None, Some(&metadata), None)
            .await
            .success
    );
    assert!(
        !adapter
            .send_native_task_card_progress("C1", &running, None, None, None, None)
            .await
            .success
    );
}

#[tokio::test]
async fn native_task_card_updates_are_serialized_and_workspace_scoped() {
    let (fake, base) = server().await;
    let adapter = Arc::new(platform(&base));
    let metadata = json!({"thread_id": "thread-1", "slack_team_id": "T1"});
    let tasks = vec![json!({"id": "call-1", "title": "terminal", "status": "in_progress"})];
    let (a, b) = tokio::join!(
        adapter.send_native_task_card_progress("C1", &tasks, None, None, Some(&metadata), None),
        adapter.send_native_task_card_progress("C1", &tasks, None, None, Some(&metadata), None),
    );
    assert!(a.success && b.success);
    assert_eq!(fake.bodies("chat.startStream").len(), 1);
    assert_eq!(fake.bodies("chat.appendStream").len(), 2);
    adapter
        .stop_native_task_card_progress("C1", None, Some(&metadata))
        .await;
    assert!(adapter.native_task_card_streams.lock().unwrap().is_empty());

    let other = json!({"thread_id": "thread-1", "slack_team_id": "T2"});
    let c = adapter
        .send_native_task_card_progress("C1", &tasks, None, None, Some(&metadata), None)
        .await;
    let d = adapter
        .send_native_task_card_progress("C1", &tasks, None, None, Some(&other), None)
        .await;
    assert!(c.success && d.success);
    assert_eq!(fake.bodies("chat.startStream").len(), 3);
    assert_eq!(adapter.native_task_card_streams.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn slack_send_multiple_images_batches_uploads_in_tens() {
    let (fake, base) = server().await;
    let adapter = platform(&base);
    let temp = tempfile::tempdir().unwrap();
    let mut images = Vec::new();
    for index in 0..11 {
        let path = temp.path().join(format!("img{index}.png"));
        std::fs::write(&path, format!("png-{index}")).unwrap();
        images.push((path.to_string_lossy().into_owned(), format!("alt {index}")));
    }
    let result = Platform::send_multiple_images(
        &adapter,
        "C1",
        &images,
        Some(&json!({"thread_id": "100.1"})),
    )
    .await;
    assert!(result.success, "{:?}", result.error);
    assert_eq!(fake.bodies("files.getUploadURLExternal").len(), 11);
    assert_eq!(fake.uploads.lock().unwrap().len(), 11);
    let completes = fake.bodies("files.completeUploadExternal");
    assert_eq!(completes.len(), 2);
    assert_eq!(completes[0]["files"].as_array().unwrap().len(), 10);
    assert_eq!(completes[0]["channel_id"], json!("C1"));
    assert_eq!(completes[0]["thread_ts"], json!("100.1"));
    assert!(
        completes[0]["initial_comment"]
            .as_str()
            .unwrap()
            .contains("alt 0")
    );
    assert_eq!(completes[1]["files"].as_array().unwrap().len(), 1);
    assert!(
        completes[1]["initial_comment"]
            .as_str()
            .unwrap()
            .contains("alt 10")
    );

    let empty = Platform::send_multiple_images(&adapter, "C1", &[], None).await;
    assert!(!empty.success);
    assert_eq!(empty.error_kind, Some(SendErrorKind::BadFormat));
    let missing = Platform::send_multiple_images(
        &adapter,
        "C1",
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

#[tokio::test]
async fn channel_prompts_resolve_on_inbound_slack_messages_and_slash_events() {
    let (fake, base) = server().await;
    let adapter = platform(&base)
        .with_extra(BTreeMap::from([(
            "channel_prompts".to_owned(),
            json!({"C1": "Keep answers short."}),
        )]))
        .with_env(|name| (name == "SLACK_ALLOWED_USERS").then(|| "U2".to_owned()));
    let (sender, mut receiver) = mpsc::channel(4);
    let payload = json!({
        "team_id": "T1",
        "event": {
            "type": "message", "channel": "C1", "channel_type": "channel",
            "user": "U2", "text": "hello", "ts": "1950.000001",
        }
    });
    assert!(adapter.handle_event_payload(&payload, &sender).await);
    let event = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("slack event");
    assert_eq!(event.channel_prompt.as_deref(), Some("Keep answers short."));

    let slash = json!({
        "team_id": "T1", "channel_id": "C1", "channel_name": "general",
        "user_id": "U2", "user_name": "bob", "command": "/status",
        "text": "", "trigger_id": "trig-1", "response_url": "https://example.invalid/hook",
    });
    assert!(adapter.handle_slash_payload(&slash, &sender).await);
    let command = recv_within(&mut receiver, Duration::from_secs(2))
        .await
        .expect("slash event");
    assert_eq!(
        command.channel_prompt.as_deref(),
        Some("Keep answers short.")
    );
    let _ = fake;
}

#[tokio::test]
async fn sparse_auth_test_identity_falls_back_to_saved_token_metadata() {
    let (fake, base) = server().await;
    let profile = tempfile::tempdir().unwrap();
    std::fs::write(
        profile.path().join("slack_tokens.json"),
        r#"{"T_META": {"token": "xoxb-meta", "team_name": "Meta Team", "bot_user_id": "UBOT9"}}"#,
    )
    .unwrap();
    fake.workspace_tokens.lock().unwrap().insert(
        "xoxb-meta".to_owned(),
        (String::new(), String::new(), String::new(), String::new()),
    );
    let adapter = platform(&base).with_profile(profile.path());
    assert!(adapter.connect().await.unwrap());
    let workspaces = adapter.workspaces.lock().unwrap();
    let meta = workspaces
        .get("T_META")
        .expect("workspace keyed by saved team id");
    assert_eq!(meta.team_name.as_deref(), Some("Meta Team"));
    assert_eq!(meta.bot_user_id, "UBOT9");
    drop(workspaces);
    // The primary configured token remains the primary identity; the sparse saved token still
    // registers its workspace from saved metadata.
    let primary = adapter.bot().unwrap();
    assert_eq!(primary.team_id.as_deref(), Some("T1"));
    assert_eq!(primary.team.as_deref(), Some("Team"));
}
