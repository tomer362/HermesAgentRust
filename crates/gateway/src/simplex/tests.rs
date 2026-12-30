use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::get;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use super::*;

#[derive(Clone)]
struct FakeDaemon {
    commands: Arc<Mutex<Vec<Value>>>,
    raw: Arc<Mutex<Vec<String>>>,
    events: broadcast::Sender<String>,
}

impl FakeDaemon {
    fn new() -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            commands: Arc::new(Mutex::new(Vec::new())),
            raw: Arc::new(Mutex::new(Vec::new())),
            events,
        }
    }
}

async fn socket_handler(
    socket: WebSocket,
    daemon: FakeDaemon,
    mut events: broadcast::Receiver<String>,
) {
    let (mut sink, mut stream) = socket.split();
    loop {
        tokio::select! {
            incoming = stream.next() => match incoming {
                Some(Ok(WsMessage::Text(text))) => {
                    let raw = text.to_string();
                    daemon.raw.lock().unwrap().push(raw.clone());
                    if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                        daemon.commands.lock().unwrap().push(parsed.clone());
                        if let Some(corr_id) = parsed.get("corrId").cloned() {
                            let is_query = parsed
                                .get("cmd")
                                .and_then(Value::as_str)
                                .is_some_and(|cmd| !cmd.starts_with("/_send @") && !cmd.starts_with("/_send #"));
                            if !is_query {
                                let reply = json!({"corrId": corr_id, "resp": {"type": "sent"}}).to_string();
                                let _ = sink.send(WsMessage::Text(reply.into())).await;
                            }
                        }
                    }
                }
                Some(Ok(WsMessage::Close(_))) | None => break,
                Some(Err(_)) => break,
                _ => {}
            },
            event = events.recv() => match event {
                Ok(text) => {
                    if sink.send(WsMessage::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(_) => break,
            }
        }
    }
}

async fn upgrade(State(daemon): State<FakeDaemon>, ws: WebSocketUpgrade) -> Response {
    let events = daemon.events.subscribe();
    ws.on_upgrade(move |socket| socket_handler(socket, daemon, events))
}

async fn fake_daemon() -> (FakeDaemon, String) {
    let daemon = FakeDaemon::new();
    let app = Router::new()
        .route("/", get(upgrade))
        .with_state(daemon.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (daemon, format!("ws://{address}"))
}

fn reqwest_test_ws_url(url: &str) -> String {
    url.replace("http://", "ws://")
}

#[test]
fn config_helpers_and_send_commands() {
    let mut extra = BTreeMap::new();
    extra.insert("ws_url".into(), json!("ws://127.0.0.1:5225/"));
    extra.insert("auto_accept".into(), json!(false));
    extra.insert("group_allowed".into(), json!("7, 8"));
    extra.insert("allowed_users".into(), json!(["42"]));
    let parsed = SimplexConfig::from_extra(&extra, &|_| None);
    assert_eq!(parsed.ws_url, "ws://127.0.0.1:5225");
    assert!(!parsed.auto_accept);
    assert_eq!(parsed.group_allowed, vec!["7", "8"]);
    assert_eq!(parsed.allowed_users, vec!["42"]);
    let env = |name: &str| match name {
        "SIMPLEX_WS_URL" => Some("ws://env:1".to_owned()),
        "SIMPLEX_GROUP_ALLOWED" => Some("*".to_owned()),
        "SIMPLEX_AUTO_ACCEPT" => Some("false".to_owned()),
        _ => None,
    };
    let parsed = SimplexConfig::from_extra(&BTreeMap::new(), &env);
    assert_eq!(parsed.ws_url, "ws://env:1");
    assert_eq!(parsed.group_allowed, vec!["*"]);
    assert!(!parsed.auto_accept);

    assert_eq!(
        send_cmd(
            "contact-42",
            &[json!({"msgContent": {"type": "text", "text": "hi"}})]
        ),
        "/_send @contact-42 json [{\"msgContent\":{\"text\":\"hi\",\"type\":\"text\"}}]"
    );
    assert_eq!(
        send_cmd(
            "group:7",
            &[json!({"msgContent": {"type": "text", "text": "hi"}})]
        ),
        "/_send #7 json [{\"msgContent\":{\"text\":\"hi\",\"type\":\"text\"}}]"
    );
    assert!(is_image_ext(".PNG"));
    assert!(is_audio_ext(".ogg"));
    assert_eq!(mime_for_ext(".m4a"), "audio/m4a");
    assert_eq!(mime_for_ext(".png"), "image/png");
    assert_eq!(
        display_name(&json!({"localDisplayName": "Alice"}), "profile", "x"),
        "Alice"
    );
    assert_eq!(
        display_name(&json!({"profile": {"displayName": "Bob"}}), "profile", "x"),
        "Bob"
    );
}

fn item(_chat_type: &str, msg_type: &str, text: &str) -> Value {
    json!({
        "chatInfo": {"type": "direct", "contact": {"contactId": 42, "localDisplayName": "Alice"}},
        "chatItem": {
            "chatDir": {"type": "directRcv"},
            "meta": {"itemTs": "2026-01-01T00:00:00Z"},
            "content": {"type": "rcvMsgContent", "msgContent": {"type": msg_type, "text": text}},
        }
    })
}

fn file_item(contact_id: i64, file_id: i64, file_path: Option<&str>, file_name: &str) -> Value {
    let mut file = json!({"fileId": file_id, "fileName": file_name});
    if let Some(path) = file_path {
        file["fileSource"] = json!({"filePath": path});
    }
    json!({
        "chatInfo": {"type": "direct", "contact": {"contactId": contact_id, "localDisplayName": "someone"}},
        "chatItem": {
            "chatDir": {"type": "directRcv"},
            "meta": {"itemTs": "2026-01-01T00:00:00Z"},
            "content": {"type": "rcvMsgContent", "msgContent": {"type": "file", "text": "hi"}},
            "file": file,
        }
    })
}

#[tokio::test]
async fn sends_structured_commands_and_awaits_media_replies() {
    let (daemon, url) = fake_daemon().await;
    let config = SimplexConfig {
        ws_url: url.clone(),
        ..SimplexConfig::default()
    };
    let platform = SimplexPlatform::new(config);
    assert!(platform.connect().await.unwrap());
    let result = platform.send("contact-42", "Hello", None, None).await;
    assert!(result.success);
    let result = platform.send("group:7", "Group hello", None, None).await;
    assert!(result.success);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let commands = daemon.commands.lock().unwrap().clone();
    assert!(
        commands[0]["corrId"]
            .as_str()
            .unwrap()
            .starts_with("hermes-")
    );
    assert!(
        commands[0]["cmd"]
            .as_str()
            .unwrap()
            .starts_with("/_send @contact-42 json ")
    );
    assert!(
        commands[1]["cmd"]
            .as_str()
            .unwrap()
            .starts_with("/_send #7 json ")
    );

    let dir = tempfile::tempdir().unwrap();
    let doc = dir.path().join("note.txt");
    std::fs::write(&doc, b"hello").unwrap();
    let result = platform
        .send_media(
            "contact-42",
            &MediaAttachment {
                kind: MessageType::Document,
                location: doc.to_string_lossy().into_owned(),
                mime_type: Some("text/plain".into()),
                file_name: Some("note.txt".into()),
            },
            Some("caption"),
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let voice = dir.path().join("clip.ogg");
    std::fs::write(&voice, b"ogg").unwrap();
    let result = platform
        .send_voice("contact-42", &voice.to_string_lossy(), Some("voice"), 12)
        .await;
    assert!(result.success);
    let missing = platform
        .send_document("contact-42", "/does/not/exist", None)
        .await;
    assert!(!missing.success);
    platform.disconnect().await.unwrap();
    let _ = reqwest_test_ws_url(&url);
}

#[tokio::test]
async fn inbound_direct_group_and_file_receive_authorization() {
    let dir = tempfile::tempdir().unwrap();
    let (daemon, url) = fake_daemon().await;
    let mut extra = BTreeMap::new();
    extra.insert("ws_url".into(), json!(url));
    extra.insert("allowed_users".into(), json!(["42"]));
    extra.insert("group_allowed".into(), json!(["group-1"]));
    let platform = SimplexPlatform::new(SimplexConfig::from_extra(&extra, &|_| None));
    assert!(platform.connect().await.unwrap());
    let (tx, mut rx) = mpsc::channel(16);
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let listen = SimplexPlatform {
        inner: platform.inner.clone(),
    };
    let listener = tokio::spawn(async move { listen.listen(tx, stop).await });
    tokio::task::yield_now().await;

    // Direct text item.
    let _ = daemon.events.send(
        json!({"resp": {"type": "newChatItems", "chatItems": [item("direct", "text", "hello simplex")]}})
            .to_string(),
    );
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "hello simplex");
    assert_eq!(event.source.platform.as_str(), "simplex");
    assert_eq!(event.source.chat_id, "42");
    assert_eq!(event.source.user_id.as_deref(), Some("42"));
    assert_eq!(event.source.chat_type, ChatType::Dm);

    // Corr echo and own messages are ignored.
    let _ = daemon.events.send(
        json!({"corrId": "hermes-99", "resp": {"type": "newChatItems", "chatItems": [item("direct", "text", "echo")]}})
            .to_string(),
    );
    let mut own = item("direct", "text", "own");
    own["chatItem"]["chatDir"] = json!({"type": "directSnd"});
    let _ = daemon
        .events
        .send(json!({"resp": {"type": "newChatItems", "chatItems": [own]}}).to_string());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    // Group ingress gated by group allowlist.
    let group_item = json!({
        "chatInfo": {"type": "group", "groupInfo": {"groupId": "group-1", "groupProfile": {"displayName": "Team"}}},
        "chatItem": {
            "chatDir": {"type": "groupRcv", "groupMember": {"memberId": 77, "memberProfile": {"displayName": "Sam"}}},
            "meta": {"itemTs": "2026-01-01T00:00:00Z"},
            "content": {"type": "rcvMsgContent", "msgContent": {"type": "text", "text": "group hi"}},
        }
    });
    let _ = daemon
        .events
        .send(json!({"resp": {"type": "newChatItems", "chatItems": [group_item]}}).to_string());
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.source.chat_id, "group:group-1");
    assert_eq!(event.source.chat_type, ChatType::Group);
    assert_eq!(event.source.user_id.as_deref(), Some("77"));
    assert_eq!(event.source.user_name.as_deref(), Some("Sam"));

    // Unknown group is dropped.
    let other_group = json!({
        "chatInfo": {"type": "group", "groupInfo": {"groupId": "other"}},
        "chatItem": {
            "chatDir": {"type": "groupRcv", "groupMember": {"memberId": 77}},
            "content": {"type": "rcvMsgContent", "msgContent": {"type": "text", "text": "drop"}},
        }
    });
    let _ = daemon
        .events
        .send(json!({"resp": {"type": "newChatItems", "chatItems": [other_group]}}).to_string());
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    // /freceive is only sent for authorized senders.
    let _ = daemon.events.send(
        json!({"resp": {
            "type": "rcvFileDescrReady",
            "rcvFileTransfer": {"fileId": 11},
            "chatItem": file_item(9, 11, None, "doc.pdf"),
        }})
        .to_string(),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    let commands = daemon.commands.lock().unwrap().clone();
    assert!(
        !commands
            .iter()
            .any(|command| command.get("cmd").and_then(Value::as_str) == Some("/freceive 11"))
    );
    let _ = daemon.events.send(
        json!({"resp": {
            "type": "rcvFileDescrReady",
            "rcvFileTransfer": {"fileId": 12},
            "chatItem": file_item(42, 12, None, "doc.pdf"),
        }})
        .to_string(),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    let commands = daemon.commands.lock().unwrap().clone();
    assert!(
        commands
            .iter()
            .any(|command| command.get("cmd").and_then(Value::as_str) == Some("/freceive 12"))
    );

    // Contact request auto-accept sends /accept.
    let _ = daemon.events.send(
        json!({"resp": {"type": "contactRequest", "contactRequest": {"contactRequestId": "req-5"}}})
            .to_string(),
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    let commands = daemon.commands.lock().unwrap().clone();
    assert!(
        commands
            .iter()
            .any(|command| command.get("cmd").and_then(Value::as_str) == Some("/accept req-5"))
    );

    // Deferred voice file: authorized sender gets /freceive and a completed transfer dispatches.
    let voice = file_item(42, 22, None, "note.m4a");
    let _ = daemon
        .events
        .send(json!({"resp": {"type": "newChatItems", "chatItems": [voice]}}).to_string());
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        daemon
            .commands
            .lock()
            .unwrap()
            .iter()
            .any(|command| command.get("cmd").and_then(Value::as_str) == Some("/freceive 22"))
    );
    let audio_path = dir.path().join("note.m4a");
    std::fs::write(&audio_path, b"audio").unwrap();
    let complete = json!({"resp": {
        "type": "rcvFileComplete",
        "chatItem": {"chatItem": {"file": {"fileId": 22, "fileSource": {"filePath": audio_path.to_string_lossy()}}}}
    }});
    let _ = daemon.events.send(complete.to_string());
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.message_type, MessageType::Voice);
    assert_eq!(event.media.len(), 1);
    assert_eq!(event.media[0].kind, MessageType::Voice);
    assert!(
        event.media[0]
            .mime_type
            .as_deref()
            .unwrap()
            .starts_with("audio/")
    );

    shutdown.cancel();
    let _ = listener.await;
    platform.disconnect().await.unwrap();
}
