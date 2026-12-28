use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::platform::ChatType as PlatformChatType;

type Failure = (String, u16, Value, Option<String>);

#[derive(Clone, Debug)]
struct Call {
    method: String,
    params: Value,
}

#[derive(Default)]
struct FakeSignal {
    calls: Mutex<Vec<Call>>,
    receive: Mutex<VecDeque<Value>>,
    failures: Mutex<Vec<Failure>>,
    next_timestamp: AtomicI64,
    attachment_hits: AtomicU64,
    send_results: Mutex<VecDeque<Value>>,
    sse_body: Mutex<String>,
}

impl FakeSignal {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn calls_named(&self, method: &str) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| call.method == method)
            .collect()
    }

    fn push_envelope(&self, envelope: Value) {
        let mut queue = self.receive.lock().unwrap();
        match queue.pop_front() {
            Some(Value::Array(mut existing)) => {
                existing.push(envelope);
                queue.push_front(Value::Array(existing));
            }
            Some(other) => {
                queue.push_front(Value::Array(vec![other, envelope]));
            }
            None => queue.push_front(Value::Array(vec![envelope])),
        }
    }

    fn fail(&self, method: &str, status: u16, body: Value, retry_after: Option<&str>) {
        self.failures.lock().unwrap().push((
            method.to_owned(),
            status,
            body,
            retry_after.map(str::to_owned),
        ));
    }
}

async fn handler(State(fake): State<Arc<FakeSignal>>, body: Bytes) -> Response {
    if body.is_empty() {
        return Json(json!({"status": 200})).into_response();
    }
    let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let params = request.get("params").cloned().unwrap_or(Value::Null);
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    fake.calls.lock().unwrap().push(Call {
        method: method.clone(),
        params: params.clone(),
    });
    {
        let mut failures = fake.failures.lock().unwrap();
        if let Some(index) = failures.iter().position(|(name, ..)| *name == method) {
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
    match method.as_str() {
        "receive" => {
            let envelopes = fake
                .receive
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(json!([]));
            Json(json!({"jsonrpc": "2.0", "id": id, "result": envelopes})).into_response()
        }
        "send" | "sendReaction" | "sendTyping" => {
            if method == "send"
                && let Some(result) = fake.send_results.lock().unwrap().pop_front()
            {
                return Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response();
            }
            let timestamp = fake.next_timestamp.fetch_add(1, Ordering::Relaxed);
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"timestamp": timestamp, "results": [{"type": "SUCCESS"}]},
            }))
            .into_response()
        }
        "getAttachment" => {
            fake.attachment_hits.fetch_add(1, Ordering::Relaxed);
            let _ = params;
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"data": base64_encode(b"%PDF-1.4 fake")},
            }))
            .into_response()
        }
        "listContacts" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": [{"number": "+15551234567", "uuid": "uuid-123"}],
        }))
        .into_response(),
        "getContact" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"name": "Alice", "profileName": "Alice"},
        }))
        .into_response(),
        _ => Json(json!({"jsonrpc": "2.0", "id": id, "result": Value::Null})).into_response(),
    }
}

fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map(u32::from).unwrap_or(0);
        let b2 = chunk.get(2).copied().map(u32::from).unwrap_or(0);
        let combined = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((combined >> 18) & 63) as usize] as char);
        out.push(TABLE[((combined >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((combined >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(combined & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

async fn signal_server() -> (Arc<FakeSignal>, String) {
    let fake = Arc::new(FakeSignal::default());
    let app = Router::new()
        .route("/api/v1/check", get(|| async { Json(json!({"ok": true})) }))
        .route("/api/v1/rpc", post(handler))
        .route(
            "/api/v1/events",
            get(|State(fake): State<Arc<FakeSignal>>| async move {
                let body = fake.sse_body.lock().unwrap().clone();
                ([("content-type", "text/event-stream")], body).into_response()
            }),
        )
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("http://{address}"))
}

fn config(base: &str) -> SignalConfig {
    SignalConfig {
        http_url: base.to_owned(),
        account: "+15550000001".to_owned(),
        poll_interval_ms: 10,
        ..SignalConfig::default()
    }
}

fn allow_all_env() -> AuthzEnv {
    Arc::new(|name: &str| {
        (name == "SIGNAL_ALLOW_ALL_USERS" || name == "GATEWAY_ALLOW_ALL_USERS")
            .then(|| "true".to_owned())
    })
}

#[test]
fn config_parses_extra_with_env_fallback() {
    let mut extra = BTreeMap::new();
    extra.insert("http_url".into(), json!("http://localhost:9000/"));
    extra.insert("require_mention".into(), json!(true));
    extra.insert("poll_interval_ms".into(), json!(50));
    let env = |name: &str| match name {
        "SIGNAL_ACCOUNT" => Some("+15551234567".to_owned()),
        "SIGNAL_GROUP_ALLOWED_USERS" => Some("g1,*".to_owned()),
        "SIGNAL_IGNORE_STORIES" => Some("false".to_owned()),
        _ => None,
    };
    let parsed = SignalConfig::from_extra(&extra, &env);
    assert_eq!(parsed.http_url, "http://localhost:9000");
    assert_eq!(parsed.account, "+15551234567");
    assert!(parsed.require_mention);
    assert!(!parsed.ignore_stories);
    assert_eq!(parsed.poll_interval_ms, 50);
    assert!(parsed.group_allow_from.contains("g1"));
    assert!(parsed.group_allow_from.contains("*"));
    assert!(parsed.configured());
    let missing_url = SignalConfig::from_extra(&BTreeMap::new(), &|name: &str| {
        (name == "SIGNAL_ACCOUNT").then(|| "+15551234567".to_owned())
    });
    assert!(!missing_url.configured());
}

#[test]
fn markdown_formatting_produces_plain_text_and_styles() {
    let (text, styles) = markdown_to_signal("hello **world** and *italic* ~~gone~~ `code`");
    assert_eq!(text, "hello world and italic gone code");
    assert!(styles.iter().any(|style| style.ends_with(":BOLD")));
    assert!(styles.iter().any(|style| style.ends_with(":ITALIC")));
    assert!(styles.iter().any(|style| style.ends_with(":STRIKETHROUGH")));
    assert!(styles.iter().any(|style| style.ends_with(":MONOSPACE")));

    let (text, styles) = markdown_to_signal("- item one\n- item two");
    assert_eq!(text, "• item one\n• item two");
    assert!(styles.is_empty());

    let (text, styles) = markdown_to_signal("the config_file is ready");
    assert_eq!(text, "the config_file is ready");
    assert!(!styles.iter().any(|style| style.ends_with(":ITALIC")));

    let (text, styles) = markdown_to_signal("# Main Title\n\nSome **bold** text");
    assert!(text.starts_with("Main Title"));
    assert_eq!(
        styles
            .iter()
            .filter(|style| style.ends_with(":BOLD"))
            .count(),
        2
    );

    let (text, styles) = markdown_to_signal("```\nline1\nline2\n```");
    assert_eq!(text, "line1\nline2");
    assert_eq!(styles, vec!["0:11:MONOSPACE"]);

    // UTF-16 offsets for astral characters.
    let (text, styles) = markdown_to_signal("😀 **bold**");
    assert_eq!(text, "😀 bold");
    assert_eq!(styles, vec!["3:4:BOLD"]);
}

#[test]
fn signal_chunking_translates_styles_across_boundaries() {
    let content = format!("**{}** plain", "a".repeat(30));
    let (plain, styles) = markdown_to_signal(&content);
    let chunks = split_signal_chunks(&plain, &styles, 20);
    assert!(chunks.len() > 1);
    for (text, _) in &chunks {
        assert!(text.encode_utf16().count() <= 20);
    }
    assert!(chunks[0].0.contains("(1/"));
    assert!(
        chunks
            .iter()
            .any(|(_, chunk_styles)| chunk_styles.iter().any(|style| style.ends_with(":BOLD")))
    );
}

#[test]
fn authz_names_deny_unknown_and_allow_configured_users() {
    let mut source = SessionSource::new(PlatformId::new("signal"), "+15551234567");
    source.user_id = Some("+15551234567".to_owned());
    let names = authz_names();
    let none = |_: &str| None;
    assert!(!crate::authz::is_authorized(&source, &names, None, &none));
    let allowed = |name: &str| (name == "SIGNAL_ALLOWED_USERS").then(|| "+15551234567".to_owned());
    assert!(crate::authz::is_authorized(&source, &names, None, &allowed));
    let allow_all = |name: &str| (name == "SIGNAL_ALLOW_ALL_USERS").then(|| "yes".to_owned());
    assert!(crate::authz::is_authorized(
        &source, &names, None, &allow_all
    ));
}

#[tokio::test]
async fn connect_checks_daemon_health_and_polling_normalizes_and_dedupes() {
    let (fake, base) = signal_server().await;
    let profile = tempfile::tempdir().unwrap();
    let mut settings = config(&base);
    settings.group_allow_from.insert("group-1".to_owned());
    settings.require_mention = true;
    let platform = Arc::new(
        SignalPlatform::new(settings)
            .unwrap()
            .with_profile(profile.path())
            .with_allow_private_urls(true)
            .with_env(allow_all_env()),
    );
    assert!(platform.connect().await.unwrap());

    let envelope = json!({"envelope": {
        "sourceNumber": "+15551234567",
        "sourceName": "Alice",
        "sourceUuid": "uuid-a",
        "timestamp": 1_700_000_000_000i64,
        "dataMessage": {
            "timestamp": 1_700_000_000_000i64,
            "message": "\u{FFFC} see attached",
            "mentions": [{"start": 0, "length": 1, "number": "+15550000001"}],
            "groupInfo": {"groupId": "group-1", "groupName": "Team"},
            "quote": {"id": 1234, "author": "+15559999999", "text": "quoted"},
            "attachments": [{"id": "att1", "contentType": "application/pdf", "size": 12}],
        }
    }});
    fake.push_envelope(envelope.clone());
    fake.push_envelope(envelope);
    fake.push_envelope(json!({"envelope": {
        "sourceNumber": "+15551234567",
        "timestamp": 1_700_000_001_000i64,
        "dataMessage": {"timestamp": 1_700_000_001_000i64, "message": "no mention",
                        "groupInfo": {"groupId": "group-1"}},
    }}));
    fake.push_envelope(json!({"envelope": {
        "sourceNumber": "+15551234567",
        "timestamp": 1_700_000_002_000i64,
        "dataMessage": {"timestamp": 1_700_000_002_000i64, "message": "story"},
        "storyMessage": {"text": "story"},
    }}));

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
    assert_eq!(event.source.chat_id, "group:group-1");
    assert_eq!(event.source.chat_type, PlatformChatType::Group);
    assert_eq!(event.source.user_id.as_deref(), Some("+15551234567"));
    assert_eq!(event.source.chat_name.as_deref(), Some("Team"));
    assert_eq!(event.text, "see attached");
    assert_eq!(event.message_type, MessageType::Document);
    assert_eq!(event.reply_to_message_id.as_deref(), Some("1234"));
    assert_eq!(event.reply_to_text.as_deref(), Some("quoted"));
    assert_eq!(event.message_id.as_deref(), Some("1700000000000"));
    assert_eq!(event.media.len(), 1);
    assert!(std::path::Path::new(&event.media[0].location).is_file());
    assert!(
        std::path::Path::new(&event.media[0].location)
            .starts_with(profile.path().join("cache/documents"))
    );

    // Duplicate, unmentioned group message and stories are dropped; only one event arrives.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(receiver.try_recv().is_err());
    assert_eq!(fake.calls_named("getAttachment").len(), 1);
    assert!(
        fake.calls_named("receive")
            .iter()
            .any(|call| call.params["account"] == json!("+15550000001"))
    );
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
}

#[tokio::test]
async fn inbound_filters_self_unauthorized_attachments_and_disallowed_groups() {
    let (fake, base) = signal_server().await;
    let profile = tempfile::tempdir().unwrap();
    let mut settings = config(&base);
    settings.group_allow_from.insert("allowed".to_owned());
    let denied_env: AuthzEnv =
        Arc::new(|name: &str| (name == "SIGNAL_ALLOWED_USERS").then(|| "+15550000001".to_owned()));
    let platform = SignalPlatform::new(settings)
        .unwrap()
        .with_profile(profile.path())
        .with_env(denied_env);

    // Self message is ignored unless sync Note-to-Self.
    assert!(
        platform
            .normalize_envelope(&json!({"envelope": {
                "sourceNumber": "+15550000001",
                "timestamp": 1,
                "dataMessage": {"message": "self"},
            }}))
            .await
            .is_none()
    );
    // Disallowed group is ignored.
    assert!(
        platform
            .normalize_envelope(&json!({"envelope": {
                "sourceNumber": "+15551234567",
                "timestamp": 2,
                "dataMessage": {"message": "hi", "groupInfo": {"groupId": "other"}},
            }}))
            .await
            .is_none()
    );
    // Unauthorized sender's attachment is not fetched, but text still dispatches.
    let event = platform
        .normalize_envelope(&json!({"envelope": {
            "sourceNumber": "+15551234567",
            "timestamp": 3,
            "dataMessage": {
                "message": "see attached",
                "attachments": [{"id": "att1", "contentType": "application/pdf"}],
            },
        }}))
        .await
        .unwrap();
    assert_eq!(event.text, "see attached");
    assert!(event.media.is_empty());
    assert_eq!(fake.attachment_hits.load(Ordering::Relaxed), 0);

    // Note-to-self is allowed.
    let note = platform
        .normalize_envelope(&json!({"envelope": {
            "sourceNumber": "+15550000001",
            "timestamp": 4,
            "syncMessage": {"sentMessage": {
                "destinationNumber": "+15550000001",
                "timestamp": 100,
                "message": "note to self",
            }},
        }}))
        .await
        .unwrap();
    assert_eq!(note.text, "note to self");
}

#[tokio::test]
async fn outbound_chunking_quotes_errors_reactions_and_media_policy() {
    let (fake, base) = signal_server().await;
    let profile = tempfile::tempdir().unwrap();
    let platform = SignalPlatform::new(config(&base))
        .unwrap()
        .with_profile(profile.path())
        .with_media_policy(MediaPolicy::from_profile(profile.path()))
        .with_allow_private_urls(true)
        .with_env(allow_all_env());

    let long = format!("**{}**", "word ".repeat(1800));
    let metadata = json!({"reply_author": "+15551234567", "reply_text": "quoted"});
    let result = platform
        .send(
            "+15551234567",
            &long,
            Some("1700000000000"),
            Some(&metadata),
        )
        .await;
    assert!(result.success, "{result:?}");
    let sends = fake.calls_named("send");
    assert!(sends.len() >= 2);
    for call in &sends {
        let text = call.params["message"].as_str().unwrap();
        assert!(text.encode_utf16().count() <= MAX_MESSAGE_LENGTH);
        assert_eq!(call.params["account"], json!("+15550000001"));
        assert_eq!(call.params["recipient"], json!(["uuid-123"]));
    }
    assert_eq!(
        sends[0].params["quoteTimestamp"],
        json!(1_700_000_000_000i64)
    );
    assert_eq!(sends[0].params["quoteAuthor"], json!("+15551234567"));
    assert_eq!(sends[0].params["quoteMessage"], json!("quoted"));

    // Failure result surfaces as SendResult failure.
    fake.send_results.lock().unwrap().push_back(json!({
        "results": [{"type": "NETWORK_FAILURE", "success": false}]
    }));
    let failed = platform.send("+15551234567", "hi", None, None).await;
    assert!(!failed.success);
    assert!(failed.error.unwrap().contains("NETWORK_FAILURE"));

    // Rate limit error carries retry_after.
    fake.fail(
        "send",
        429,
        json!({"error": {"code": -5, "message": "RateLimitException retry after 7 seconds"}}),
        Some("7"),
    );
    let limited = platform.send("+15551234567", "hi", None, None).await;
    assert_eq!(limited.error_kind, Some(SendErrorKind::RateLimited));
    assert_eq!(limited.retry_after_secs, Some(7.0));
    assert!(limited.retryable);

    // Local media policy denial for a credential/system path.
    let blocked = profile.path().join(".env");
    std::fs::write(&blocked, "SECRET=1\n").unwrap();
    let denied = platform
        .send_media(
            "+15551234567",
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

    // Allowed local file sends an attachments RPC.
    let file = profile.path().join("report.pdf");
    std::fs::write(&file, b"%PDF-1.4").unwrap();
    let sent = platform
        .send_media(
            "group:g1",
            &MediaAttachment {
                kind: MessageType::Document,
                location: file.to_string_lossy().into_owned(),
                mime_type: Some("application/pdf".to_owned()),
                file_name: Some("report.pdf".to_owned()),
            },
            Some("caption"),
        )
        .await;
    assert!(sent.success, "{sent:?}");
    let media_call = fake.calls_named("send").pop().unwrap();
    assert_eq!(media_call.params["groupId"], json!("g1"));
    assert_eq!(
        media_call.params["attachments"][0],
        json!(file.to_string_lossy())
    );
    assert_eq!(media_call.params["message"], json!("caption"));

    // URL media over SSRF-safe local fetch gets cached and attached.

    // Reactions: normalize an inbound message to track author/timestamp, then react.
    let event = platform
        .normalize_envelope(&json!({"envelope": {
            "sourceNumber": "+15551234567",
            "timestamp": 1_700_000_000_500i64,
            "dataMessage": {"message": "react to me"},
        }}))
        .await
        .unwrap();
    platform.on_processing_start(&event).await;
    let reaction = fake.calls_named("sendReaction").pop().unwrap();
    assert_eq!(reaction.params["targetAuthor"], json!("+15551234567"));
    assert_eq!(
        reaction.params["targetTimestamp"],
        json!(1_700_000_000_500i64)
    );
    assert_eq!(reaction.params["emoji"], json!("👀"));
    platform.on_processing_complete(&event, true).await;
    let reactions = fake.calls_named("sendReaction");
    assert!(reactions.iter().any(|call| {
        call.params.get("remove") == Some(&json!(true)) && call.params["emoji"] == json!("")
    }));
    assert!(
        reactions
            .iter()
            .any(|call| call.params["emoji"] == json!("✅"))
    );

    // Typing / chat info.
    platform.send_typing("+15551234567").await.unwrap();
    assert!(!fake.calls_named("sendTyping").is_empty());
    let info = platform.chat_info("+15551234567").await;
    assert_eq!(info["name"], json!("Alice"));
    assert_eq!(info["type"], json!("dm"));
}

#[tokio::test]
async fn uuid_resolution_lists_contacts_once() {
    let (fake, base) = signal_server().await;
    let platform = SignalPlatform::new(config(&base)).unwrap();
    let result = platform.send("+15551234567", "hello", None, None).await;
    assert!(result.success);
    assert_eq!(fake.calls_named("listContacts").len(), 1);
    let send = fake.calls_named("send").pop().unwrap();
    assert_eq!(send.params["recipient"], json!(["uuid-123"]));
    let result = platform.send("+15551234567", "again", None, None).await;
    assert!(result.success);
    assert_eq!(fake.calls_named("listContacts").len(), 1);
}

#[tokio::test]
async fn registry_entry_and_delivery_target_wire_signal() {
    let registry = crate::registry::PlatformRegistry::with_builtin();
    let entry = registry.get("signal").unwrap();
    assert_eq!(entry.authz, authz_names());
    assert_eq!(
        entry.required_env,
        vec!["SIGNAL_HTTP_URL".to_owned(), "SIGNAL_ACCOUNT".to_owned()]
    );
    let mut block = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    block
        .extra
        .insert("http_url".into(), json!("http://127.0.0.1:8080"));
    block.extra.insert("account".into(), json!("+15550000001"));
    let adapter = registry.create_adapter("signal", &block).unwrap();
    assert_eq!(adapter.id(), PlatformId::new("signal"));
    assert_eq!(adapter.capabilities().length_unit, LengthUnit::Utf16);

    let known = |name: &str| matches!(name, "signal" | "matrix" | "telegram");
    let target = crate::delivery::DeliveryTarget::parse("signal:group:abc123", None, known);
    assert_eq!(target.platform.as_str(), "signal");
    assert_eq!(target.chat_id.as_deref(), Some("group:abc123"));
    assert!(target.thread_id.is_none());
    assert_eq!(target.to_target_string(), "signal:group:abc123");
    assert_eq!(
        crate::delivery::classify_send_error(
            "Signal RPC failed (HTTP 429): RateLimitException retry after 7 seconds"
        ),
        "rate_limited"
    );
    assert!(PlatformChatType::Group.as_str() == "group");
}

#[tokio::test]
async fn multiple_images_batch_chunks_at_signal_limit_and_skips_invalid() {
    let (fake, base) = signal_server().await;
    let dir = tempfile::tempdir().unwrap();
    let platform = SignalPlatform::new(config(&base))
        .unwrap()
        .with_env(allow_all_env());
    let mut images = Vec::new();
    for index in 0..33 {
        let path = dir.path().join(format!("img{index}.png"));
        std::fs::write(&path, b"\x89PNG\r\n\x1a\nimg").unwrap();
        images.push((format!("file://{}", path.display()), format!("alt {index}")));
    }
    images.push((
        format!("file://{}", dir.path().join("missing.png").display()),
        "missing".to_owned(),
    ));
    let result = platform
        .send_multiple_images("+15551234567", &images, None)
        .await;
    assert!(result.success, "{result:?}");
    let sends = fake.calls_named("send");
    assert_eq!(sends.len(), 2, "{sends:?}");
    assert_eq!(sends[0].params["attachments"].as_array().unwrap().len(), 32);
    assert_eq!(sends[1].params["attachments"].as_array().unwrap().len(), 1);
    assert_eq!(sends[0].params["recipient"], json!(["uuid-123"]));
    assert_eq!(sends[0].params["message"], json!(""));

    let empty = platform
        .send_multiple_images("+15551234567", &[], None)
        .await;
    assert!(!empty.success);
    assert_eq!(empty.error_kind, Some(SendErrorKind::BadFormat));
    let invalid = platform
        .send_multiple_images(
            "+15551234567",
            &[(
                format!("file://{}", dir.path().join("nope.png").display()),
                "x".to_owned(),
            )],
            None,
        )
        .await;
    assert!(!invalid.success);
}

#[test]
fn config_parses_sse_mode_and_health_timings() {
    let mut extra = BTreeMap::new();
    extra.insert("http_url".into(), json!("http://localhost:8080"));
    extra.insert("account".into(), json!("+15550000001"));
    extra.insert("receive_mode".into(), json!("SSE"));
    extra.insert("health_check_interval_ms".into(), json!(500));
    extra.insert("health_stale_ms".into(), json!(9000));
    extra.insert("sse_retry_initial_ms".into(), json!(25));
    extra.insert("sse_retry_max_ms".into(), json!(10));
    let parsed = SignalConfig::from_extra(&extra, &|_: &str| None);
    assert_eq!(parsed.receive_mode, "sse");
    assert_eq!(parsed.health_check_interval_ms, 500);
    assert_eq!(parsed.health_stale_ms, 9000);
    assert_eq!(parsed.sse_retry_initial_ms, 25);
    // max is clamped up to the initial retry delay.
    assert_eq!(parsed.sse_retry_max_ms, 25);
    let default = SignalConfig::from_extra(&BTreeMap::new(), &|_: &str| None);
    assert_eq!(default.receive_mode, "polling");
    let invalid = SignalConfig::from_extra(
        &BTreeMap::from([("receive_mode".to_owned(), json!("carrier-pigeon"))]),
        &|_: &str| None,
    );
    assert_eq!(invalid.receive_mode, "polling");
}

#[tokio::test]
async fn sse_listener_decodes_keepalive_and_dispatches_envelopes() {
    let (fake, base) = signal_server().await;
    let envelope = json!({"envelope": {
        "sourceNumber": "+15551234567",
        "sourceName": "Alice",
        "timestamp": 1_700_000_010_000i64,
        "dataMessage": {"timestamp": 1_700_000_010_000i64, "message": "over sse"},
    }});
    *fake.sse_body.lock().unwrap() = format!(
        ": keepalive\n\ndata: {}\n\n",
        serde_json::to_string(&envelope).unwrap()
    );
    let mut settings = config(&base);
    settings.receive_mode = "sse".to_owned();
    settings.health_check_interval_ms = 600_000;
    settings.health_stale_ms = 600_000;
    settings.sse_retry_initial_ms = 5;
    settings.sse_retry_max_ms = 5;
    let platform = Arc::new(
        SignalPlatform::new(settings)
            .unwrap()
            .with_env(allow_all_env()),
    );
    assert!(platform.connect().await.unwrap());
    let (sender, mut receiver) = mpsc::channel(4);
    let shutdown = CancellationToken::new();
    let task = {
        let platform = Arc::clone(&platform);
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(sender, shutdown).await })
    };
    let event = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "over sse");
    assert_eq!(event.source.chat_id, "+15551234567");
    assert_eq!(event.message_id.as_deref(), Some("1700000010000"));
    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn inbound_attachment_failures_append_a_notice() {
    let (fake, base) = signal_server().await;
    let profile = tempfile::tempdir().unwrap();
    let mut settings = config(&base);
    settings.max_attachment_bytes = 1;
    let platform = SignalPlatform::new(settings)
        .unwrap()
        .with_profile(profile.path())
        .with_env(allow_all_env());
    let event = platform
        .normalize_envelope(&json!({"envelope": {
            "sourceNumber": "+15551234567",
            "timestamp": 1_700_000_020_000i64,
            "dataMessage": {
                "timestamp": 1_700_000_020_000i64,
                "message": "",
                "attachments": [{"id": "att1", "fileName": "report.pdf", "size": 12}],
            }
        }}))
        .await
        .expect("notice-only event");
    assert_eq!(
        event.text,
        "[Signal attachment notice]\n- report.pdf: could not be downloaded"
    );
    assert!(event.media.is_empty());
    assert!(fake.calls_named("getAttachment").is_empty());
}
