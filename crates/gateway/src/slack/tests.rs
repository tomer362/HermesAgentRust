use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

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
    ts_seq: AtomicUsize,
    failures: Mutex<Vec<Fault>>,
    open_failures: AtomicUsize,
    expect_bot_token: Mutex<String>,
    expect_app_token: Mutex<String>,
    ws_url: String,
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
    let expected = if method == "apps.connections.open" {
        fake.expect_app_token.lock().unwrap().clone()
    } else {
        fake.expect_bot_token.lock().unwrap().clone()
    };
    if token != expected {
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
        "auth.test" => json!({
            "ok": true, "team_id": "T1", "team": "Team",
            "user_id": "UBOT", "bot_id": "B1", "user": "hermes"
        }),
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
        "conversations.replies" => {
            let ts = body.get("ts").and_then(Value::as_str).unwrap_or("");
            let message = fake
                .reply_parents
                .lock()
                .unwrap()
                .get(ts)
                .cloned()
                .unwrap_or_else(|| json!({"ts": ts, "user": "U2", "text": ""}));
            json!({"ok": true, "messages": [message], "has_more": false})
        }
        "chat.postMessage" => {
            let n = fake.ts_seq.fetch_add(1, Ordering::SeqCst);
            let channel = body.get("channel").and_then(Value::as_str).unwrap_or("");
            json!({"ok": true, "channel": channel, "ts": format!("900.{n:06}")})
        }
        "chat.update" => json!({"ok": true, "ts": body.get("ts").cloned().unwrap_or(json!("1"))}),
        "reactions.add" | "assistant.threads.setStatus" => json!({"ok": true}),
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
    let fake = Arc::new(Fake::new(format!("ws://{ws_address}/ws")));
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
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("http://{address}/api"))
}

fn platform(base: &str) -> SlackPlatform {
    SlackPlatform::new("xoxb-test", "xapp-test", Some(base))
        .unwrap()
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
