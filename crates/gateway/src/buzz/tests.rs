use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{Message as WsMessage, WebSocket, WebSocketUpgrade};
use axum::response::Response;
use axum::routing::get;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Notify, broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use super::*;

const SELF_PUBKEY: &str = "9fd5c7ba6d3ef224da78f541e0fcb9c50f72cc63edb19aae76ac6a0474dfa860";
const OTHER_PUBKEY: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const CHANNEL: &str = "ccc2bc1a-7a82-5a8f-8c4e-57a070cbe7cd";
const ROOT_EVT: &str = "1111111111111111111111111111111111111111111111111111111111111111";
const MID_EVT: &str = "2222222222222222222222222222222222222222222222222222222222222222";
const TEST_PRIVATE_KEY: &str = "0000000000000000000000000000000000000000000000000000000000000003";

fn write_script(dir: &Path, body: &str) -> String {
    let path = dir.join("buzz");
    std::fs::write(&path, format!("#!/bin/sh\n{body}")).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path.to_string_lossy().into_owned()
}

fn default_script(dir: &Path, events_json: &str) -> String {
    let log = dir.join("cli.log");
    let counter = dir.join("poll-counter");
    let body = format!(
        r#"LOG="{log}"
CNT="{counter}"
EVENTS='{events_json}'
printf '%s\n' "$*" >> "$LOG"
if [ "$1" = users ] && [ "$2" = get ]; then
  if [ "$3" = --pubkey ]; then
    if [ "$4" = "{other}" ]; then echo '[{{"pubkey":"{other}","display_name":"Alice"}}]'; else echo '[]'; fi
  else
    echo '[{{"pubkey":"{self_pk}","display_name":"Chip"}}]'
  fi
  exit 0
fi
if [ "$1" = channels ] && [ "$2" = list ]; then
  echo '[{{"channel_id":"{channel}","name":"General","description":"chat"}}]'
  exit 0
fi
if [ "$1" = dms ] && [ "$2" = list ]; then echo '[]'; exit 0; fi
if [ "$1" = channels ] && [ "$2" = members ]; then
  echo '[{{"pubkey":"{other}"}}]'
  exit 0
fi
if [ "$1" = messages ] && [ "$2" = get ]; then
  if [ -f "$CNT" ]; then echo "$EVENTS"; else touch "$CNT"; echo '[]'; fi
  exit 0
fi
if [ "$1" = messages ] && [ "$2" = send ]; then
  input=$(cat)
  printf 'STDIN:%s\n' "$input" >> "$LOG"
  case "$input" in
    *FAIL_MENTION*)
      case "$*" in
        *--mention*) echo '{{"error":"invalid","message":"not channel members"}}' >&2; exit 1;;
      esac
      ;;
  esac
  echo '{{"accepted":true,"event_id":"out-1"}}'
  exit 0
fi
if [ "$1" = messages ] && [ "$2" = edit ]; then echo '{{"accepted":true,"event_id":"edit-1"}}'; exit 0; fi
if [ "$1" = messages ] && [ "$2" = delete ]; then echo '{{"accepted":true,"event_id":"del-1"}}'; exit 0; fi
if [ "$1" = reactions ]; then echo '{{}}'; exit 0; fi
echo '[]'
exit 0
"#,
        log = log.display(),
        counter = counter.display(),
        other = OTHER_PUBKEY,
        self_pk = SELF_PUBKEY,
        channel = CHANNEL,
    );
    write_script(dir, &body)
}

fn buzz_config(script: &str, profile: &Path, extra: Value) -> BuzzConfig {
    let mut map = BTreeMap::from([
        ("relay_url".to_owned(), json!("https://relay.example")),
        ("private_key".to_owned(), json!(SELF_PRIVATE_KEY_TEST)),
        ("cli_path".to_owned(), json!(script)),
        ("channels".to_owned(), json!([CHANNEL])),
        ("transport".to_owned(), json!("poll")),
        ("allowed_users".to_owned(), json!([OTHER_PUBKEY])),
        ("profile_root".to_owned(), json!(profile)),
    ]);
    if let Some(object) = extra.as_object() {
        for (key, value) in object {
            map.insert(key.clone(), value.clone());
        }
    }
    BuzzConfig::from_extra(&map, &|_| None)
}

// A valid 32-byte hex secret (Chip's public identity above is unrelated to the private key; the
// CLI fixture returns the matching self pubkey through the script, so only range validation runs).
const SELF_PRIVATE_KEY_TEST: &str =
    "0000000000000000000000000000000000000000000000000000000000000003";

fn event(id: &str, pubkey: &str, content: &str, kind: i64, tags: Value) -> Value {
    let tag_list = tags.get("tags").cloned().unwrap_or(tags);
    json!({
        "id": id,
        "pubkey": pubkey,
        "content": content,
        "created_at": 1000,
        "kind": kind,
        "tags": tag_list,
    })
}

#[test]
fn config_helpers_and_event_parsing() {
    let dir = tempfile::tempdir().unwrap();
    let script = default_script(dir.path(), "[]");
    let parsed = BuzzConfig::from_extra(
        &BTreeMap::from([
            ("relay_url".to_owned(), json!("https://config.relay")),
            ("private_key".to_owned(), json!(SELF_PRIVATE_KEY_TEST)),
            ("cli_path".to_owned(), json!(script)),
        ]),
        &|name| match name {
            "BUZZ_RELAY_URL" => Some("https://env.relay".to_owned()),
            "BUZZ_CHANNELS" => Some("a, b".to_owned()),
            "BUZZ_REQUIRE_MENTION" => Some("false".to_owned()),
            _ => None,
        },
    );
    assert_eq!(parsed.relay_url, "https://env.relay");
    assert_eq!(parsed.channels, vec!["a", "b"]);
    assert!(!parsed.require_mention);
    assert_eq!(parsed.poll_interval, DEFAULT_POLL_INTERVAL);

    let creds = dir.path().join("creds.json");
    std::fs::write(
        &creds,
        json!({"nsec": "nsec1test", "auth_tag": ["auth", "b", "", "c"]}).to_string(),
    )
    .unwrap();
    let from_file = BuzzConfig::from_extra(
        &BTreeMap::from([("credentials_file".to_owned(), json!(creds))]),
        &|_| None,
    );
    assert_eq!(from_file.private_key, "nsec1test");
    assert_eq!(from_file.auth_tag.unwrap()[0], "auth");

    assert_eq!(
        cli_error_message(r#"{"error":"invalid","message":"bad thing"}"#, 2),
        "invalid: bad thing (exit 2)"
    );
    assert_eq!(
        parse_send_receipt(r#"{"accepted":true,"event_id":"e1"}"#).unwrap(),
        "e1"
    );
    assert!(parse_send_receipt(r#"{"accepted":false,"message":"no"}"#).is_err());
    assert_eq!(
        event_reply_parent_id(&js_tags(vec![
            vec!["e", ROOT_EVT, "", "root"],
            vec!["e", MID_EVT, "", "reply"]
        ])),
        Some(MID_EVT.to_owned())
    );
    assert_eq!(
        extract_thread_root(&js_tags(vec![
            vec!["e", ROOT_EVT, "", "root"],
            vec!["e", MID_EVT, "", "reply"]
        ])),
        Some(ROOT_EVT.to_owned())
    );
    assert_eq!(
        extract_thread_root(&js_tags(vec![vec!["e", MID_EVT]])),
        Some(MID_EVT.to_owned())
    );
    let p_event = js_tags(vec![vec!["p", OTHER_PUBKEY]]);
    assert!(p_tagged(&p_event, OTHER_PUBKEY));
    assert!(!p_tagged(&p_event, SELF_PUBKEY));

    let imeta_event = json!({"tags": [
        ["imeta",
          format!("url https://relay.example/media/{}", "a".repeat(64)),
          format!("x {}", &"b".repeat(64)),
          "size 12",
          "filename ../evil.bin",
          "m application/octet-stream"],
        ["imeta", "url http://relay.example/x", "x abc", "size 1"],
        ["imeta",
          format!("url https://relay.example/media/{}", "c".repeat(64)),
          format!("x {}", "d".repeat(64)),
          "size 40000000"]
    ]});
    let (accepted, rejected) = parse_imeta_attachments(&imeta_event);
    assert_eq!(accepted.len(), 1);
    assert_eq!(rejected, 2);
    assert_eq!(accepted[0]["filename"], "evil.bin");
    assert_eq!(accepted[0]["size"], 12);
}

fn js_tags(entries: Vec<Vec<&str>>) -> Value {
    let mut tags: Vec<Value> = entries.into_iter().map(|row| json!(row)).collect();
    tags.push(json!(["h", CHANNEL]));
    json!({"tags": tags})
}

#[tokio::test]
async fn poll_dispatch_mention_allowlist_thread_and_dedupe() {
    let dir = tempfile::tempdir().unwrap();
    let events = json!([
        event(
            "evt-1",
            OTHER_PUBKEY,
            "@Chip hello there",
            9,
            js_tags(vec![
                vec!["e", ROOT_EVT, "", "root"],
                vec!["e", MID_EVT, "", "reply"]
            ])
        ),
        event(
            "evt-self",
            SELF_PUBKEY,
            "@Chip own echo",
            9,
            js_tags(vec![])
        ),
        event(
            "evt-unauth",
            &"b".repeat(64),
            "@Chip ignored",
            9,
            js_tags(vec![])
        ),
        event("evt-plain", OTHER_PUBKEY, "unaddressed", 9, js_tags(vec![])),
        event(
            "evt-forum",
            OTHER_PUBKEY,
            "@Chip forum post",
            45001,
            js_tags(vec![])
        )
    ]);
    let script = default_script(dir.path(), &events.to_string());
    let config = buzz_config(&script, dir.path(), json!({"require_mention": true}));
    let platform = BuzzPlatform::new(config, None).unwrap();
    assert!(platform.connect().await.unwrap());
    assert_eq!(platform.self_pubkey(), SELF_PUBKEY);
    let (tx, mut rx) = mpsc::channel(16);
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let listen = BuzzPlatform {
        inner: platform.inner.clone(),
    };
    let listener = tokio::spawn(async move { listen.listen(tx, stop).await });
    tokio::task::yield_now().await;

    platform.poll_once().await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.text, "hello there");
    assert_eq!(first.source.platform.as_str(), "buzz");
    assert_eq!(first.source.chat_id, CHANNEL);
    assert_eq!(first.source.user_id.as_deref(), Some(OTHER_PUBKEY));
    assert_eq!(first.source.user_name.as_deref(), Some("Alice"));
    assert_eq!(first.source.thread_id.as_deref(), Some(ROOT_EVT));
    assert_eq!(first.reply_to_message_id.as_deref(), Some(MID_EVT));
    assert_eq!(first.message_id.as_deref(), Some("evt-1"));
    let second = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.text, "forum post");
    assert_eq!(second.message_id.as_deref(), Some("evt-forum"));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    // Second poll returns the same events but dedupe suppresses them.
    platform.poll_once().await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    shutdown.cancel();
    let _ = listener.await;
    platform.disconnect().await.unwrap();
}

#[tokio::test]
async fn send_edit_delete_reactions_thread_anchor_and_retry_ladder() {
    let dir = tempfile::tempdir().unwrap();
    let script = default_script(dir.path(), "[]");
    let config = buzz_config(&script, dir.path(), json!({}));
    let platform = BuzzPlatform::new(config, None).unwrap();
    assert!(platform.connect().await.unwrap());
    let result = platform.send(CHANNEL, "hello @Alice", None, None).await;
    assert!(result.success, "{:?}", result.error);
    assert_eq!(result.message_id.as_deref(), Some("out-1"));
    let log = std::fs::read_to_string(dir.path().join("cli.log")).unwrap();
    assert!(log.contains("messages send --channel"));
    assert!(
        log.contains("--mention aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
    );
    assert!(log.contains("STDIN:hello @Alice"));

    let edited = platform.edit_message(CHANNEL, "out-1", "new text").await;
    assert!(edited.success);
    assert_eq!(edited.message_id.as_deref(), Some("out-1"));
    assert!(platform.delete_message(CHANNEL, "out-1").await);
    assert!(platform.react(CHANNEL, "out-1", "👍").await.success);
    assert!(
        platform
            .remove_reaction(CHANNEL, "out-1", "👍")
            .await
            .success
    );

    // Retry without explicit mentions on "not channel members".
    let result = platform
        .send(CHANNEL, "FAIL_MENTION @Alice", None, None)
        .await;
    assert!(result.success, "{:?}", result.error);
    let log = std::fs::read_to_string(dir.path().join("cli.log")).unwrap();
    let send_lines: Vec<&str> = log
        .lines()
        .filter(|line| line.starts_with("messages send --channel"))
        .collect();
    assert_eq!(send_lines.len(), 3);
    assert!(send_lines[1].contains("--mention"));
    assert!(!send_lines[2].contains("--mention"));

    // Local media upload rejects unsafe/missing paths and accepts local files.
    let missing = platform
        .send_media(
            CHANNEL,
            &MediaAttachment {
                kind: MessageType::Document,
                location: "/missing/file.bin".into(),
                mime_type: None,
                file_name: None,
            },
            None,
        )
        .await;
    assert!(!missing.success);
    let local = dir.path().join("file.txt");
    std::fs::write(&local, b"hello").unwrap();
    let result = platform
        .send_media(
            CHANNEL,
            &MediaAttachment {
                kind: MessageType::Document,
                location: local.to_string_lossy().into_owned(),
                mime_type: Some("text/plain".into()),
                file_name: Some("file.txt".into()),
            },
            Some("caption"),
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    let log = std::fs::read_to_string(dir.path().join("cli.log")).unwrap();
    assert!(log.contains("--file"));
    platform.disconnect().await.unwrap();
}

#[derive(Clone)]
struct FakeRelay {
    auth_events: Arc<Mutex<Vec<Value>>>,
    requests: Arc<Mutex<Vec<Value>>>,
    events: broadcast::Sender<String>,
    subscribed: Arc<Notify>,
}

impl FakeRelay {
    fn new() -> Self {
        let (events, _) = broadcast::channel(16);
        Self {
            auth_events: Arc::new(Mutex::new(Vec::new())),
            requests: Arc::new(Mutex::new(Vec::new())),
            events,
            subscribed: Arc::new(Notify::new()),
        }
    }
}

async fn relay_socket(
    socket: WebSocket,
    relay: FakeRelay,
    mut events: broadcast::Receiver<String>,
) {
    let (mut sink, mut stream) = socket.split();
    let _ = sink
        .send(WsMessage::Text(
            json!(["AUTH", "challenge-1"]).to_string().into(),
        ))
        .await;
    loop {
        tokio::select! {
            incoming = stream.next() => match incoming {
                Some(Ok(WsMessage::Text(text))) => {
                    let Ok(frame) = serde_json::from_str::<Value>(&text) else { continue };
                    let Some(items) = frame.as_array() else { continue };
                    match items.first().and_then(Value::as_str).unwrap_or("") {
                        "AUTH" => {
                            let event = items.get(1).cloned().unwrap_or(Value::Null);
                            let id = event.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                            relay.auth_events.lock().unwrap().push(event);
                            let _ = sink
                                .send(WsMessage::Text(json!(["OK", id, true, "authenticated"]).to_string().into()))
                                .await;
                        }
                        "REQ" => {
                            relay.requests.lock().unwrap().push(frame);
                            relay.subscribed.notify_one();
                        }
                        _ => {}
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

async fn upgrade(State(relay): State<FakeRelay>, ws: WebSocketUpgrade) -> Response {
    let events = relay.events.subscribe();
    ws.on_upgrade(move |socket| relay_socket(socket, relay, events))
}

async fn fake_relay() -> (FakeRelay, String) {
    let relay = FakeRelay::new();
    let app = Router::new()
        .route("/", get(upgrade))
        .with_state(relay.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (relay, format!("http://{address}"))
}

#[tokio::test]
async fn buzz_attachment_fetch_pins_dns_at_connect_time_and_blocks_rebinding() {
    use crate::media::FetchPolicy;
    use hermes_tools::web::safety::DnsLookup;
    use sha2::{Digest, Sha256};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_server() -> (
        SocketAddr,
        Arc<AtomicUsize>,
        tokio::task::JoinHandle<Vec<u8>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            counter.fetch_add(1, Ordering::SeqCst);
            let mut buffer = vec![0u8; 2048];
            let read = stream.read(&mut buffer).await.unwrap_or(0);
            let request = buffer[..read].to_vec();
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: 16\r\nConnection: close\r\n\r\n\x89PNG\r\n\x1a\n01234567",
                )
                .await;
            request
        });
        (address, accepted, handle)
    }

    fn attachment_metadata(port: u16, body: &[u8]) -> Value {
        let digest = Sha256::digest(body);
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        json!({
            "url": format!("http://pinned.test:{port}/attachment.png"),
            "sha256": hex,
            "size": body.len(),
            "filename": "attachment.png",
            "mime_type": "image/png"
        })
    }

    let body = b"\x89PNG\r\n\x1a\n01234567";
    let profile = tempfile::tempdir().unwrap();
    let script_dir = tempfile::tempdir().unwrap();
    let script = write_script(script_dir.path(), "exit 0\n");

    // Rejection: the allowed host resolves to loopback and is refused before connect.
    let (address, accepted, handle) = spawn_server().await;
    let config = BuzzConfig {
        relay_url: "https://relay.test".to_owned(),
        private_key: TEST_PRIVATE_KEY.to_owned(),
        cli_path: script.clone(),
        attachment_hosts: vec![format!("pinned.test:{}", address.port())],
        profile_root: Some(profile.path().to_path_buf()),
        ..BuzzConfig::default()
    };
    let lookup: DnsLookup =
        Arc::new(move |_host: &str| Ok(vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))]));
    let platform = BuzzPlatform::new(config, None)
        .unwrap()
        .with_download_policy(FetchPolicy {
            allow_private: false,
            dns_lookup: Some(lookup),
            ..FetchPolicy::default()
        });
    let metadata = attachment_metadata(address.port(), body);
    assert!(platform.download_attachment(&metadata).await.is_none());
    assert_eq!(accepted.load(Ordering::SeqCst), 0);
    handle.abort();

    // Control: explicit allow_private dials the vetted loopback answer with the original Host.
    let (address, accepted, handle) = spawn_server().await;
    let config = BuzzConfig {
        relay_url: "https://relay.test".to_owned(),
        private_key: TEST_PRIVATE_KEY.to_owned(),
        cli_path: script,
        attachment_hosts: vec![format!("pinned.test:{}", address.port())],
        profile_root: Some(profile.path().to_path_buf()),
        ..BuzzConfig::default()
    };
    let lookup: DnsLookup =
        Arc::new(move |_host: &str| Ok(vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))]));
    let platform = BuzzPlatform::new(config, None)
        .unwrap()
        .with_download_policy(FetchPolicy {
            allow_private: true,
            dns_lookup: Some(lookup),
            ..FetchPolicy::default()
        });
    let metadata = attachment_metadata(address.port(), body);
    let attachment = platform
        .download_attachment(&metadata)
        .await
        .expect("pinned loopback answer is dialed and cached");
    assert_eq!(attachment.kind, MessageType::Photo);
    assert!(Path::new(&attachment.location).is_file());
    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    let request = handle.await.unwrap();
    let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
    assert!(
        request.contains(&format!("host: pinned.test:{}", address.port())),
        "{request}"
    );
}

#[tokio::test]
async fn websocket_nip42_auth_subscribes_and_dispatches_events() {
    let dir = tempfile::tempdir().unwrap();
    let self_pubkey = nostr::public_key_hex(TEST_PRIVATE_KEY).unwrap();
    let script_body = format!(
        r#"if [ "$1" = users ] && [ "$2" = get ]; then
  if [ "$3" = --pubkey ]; then echo '[{{"pubkey":"{other}","display_name":"Alice"}}]'; else echo '[{{"pubkey":"{self_pk}","display_name":"Chip"}}]'; fi
  exit 0
fi
if [ "$1" = channels ] && [ "$2" = list ]; then echo '[{{"channel_id":"{channel}","name":"General","description":"chat"}}]'; exit 0; fi
if [ "$1" = dms ] && [ "$2" = list ]; then echo '[]'; exit 0; fi
if [ "$1" = messages ] && [ "$2" = get ]; then echo '[]'; exit 0; fi
if [ "$1" = channels ] && [ "$2" = members ]; then echo '[]'; exit 0; fi
echo '[]'
"#,
        other = OTHER_PUBKEY,
        self_pk = self_pubkey,
        channel = CHANNEL
    );
    let script = write_script(dir.path(), &script_body);
    let (relay, url) = fake_relay().await;
    let config = BuzzConfig {
        relay_url: url,
        private_key: TEST_PRIVATE_KEY.to_owned(),
        cli_path: script,
        channels: vec![CHANNEL.to_owned()],
        transport: "websocket".to_owned(),
        allowed_pubkeys: vec![OTHER_PUBKEY.to_owned()],
        profile_root: Some(dir.path().to_path_buf()),
        ..BuzzConfig::default()
    };
    let platform = BuzzPlatform::new(config, None).unwrap();
    assert!(platform.connect().await.unwrap());
    let auth_events = relay.auth_events.lock().unwrap().clone();
    assert_eq!(auth_events.len(), 1);
    assert_eq!(auth_events[0]["kind"], json!(22242));
    assert_eq!(auth_events[0]["pubkey"], json!(self_pubkey));
    assert_eq!(auth_events[0]["sig"].as_str().unwrap().len(), 128);
    assert_eq!(auth_events[0]["tags"][1][0], json!("challenge"));
    assert_eq!(auth_events[0]["tags"][1][1], json!("challenge-1"));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let channel_req = loop {
        if let Some(found) = relay
            .requests
            .lock()
            .unwrap()
            .iter()
            .find(|frame| frame.get(2).and_then(|filter| filter.get("#h")).is_some())
            .cloned()
        {
            break found;
        }
        assert!(tokio::time::Instant::now() < deadline, "channel REQ frame");
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let kinds = channel_req[2]["kinds"].as_array().unwrap();
    assert!(kinds.contains(&json!(9)));
    assert!(kinds.contains(&json!(45001)));
    assert!(kinds.contains(&json!(45003)));
    let sub_id = channel_req[1].as_str().unwrap().to_owned();

    let (tx, mut rx) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let listen = BuzzPlatform {
        inner: platform.inner.clone(),
    };
    let listener = tokio::spawn(async move { listen.listen(tx, stop).await });
    tokio::task::yield_now().await;
    let event = event(
        "ws-evt-1",
        OTHER_PUBKEY,
        "@Chip hello over ws",
        9,
        js_tags(vec![]),
    );
    let _ = relay
        .events
        .send(json!(["EVENT", sub_id, event]).to_string());
    let inbound = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(inbound.text, "hello over ws");
    assert_eq!(inbound.message_id.as_deref(), Some("ws-evt-1"));

    shutdown.cancel();
    let _ = listener.await;
    platform.disconnect().await.unwrap();
}
