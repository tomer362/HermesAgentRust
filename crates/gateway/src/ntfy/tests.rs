use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use futures_util::stream;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::delivery::DeliveryTarget;

#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    query: String,
    headers: BTreeMap<String, String>,
    body: String,
}

type Scripted = (u16, String, Option<String>);

#[derive(Default)]
struct FakeNtfy {
    calls: Mutex<Vec<Call>>,
    publish_queue: Mutex<VecDeque<Scripted>>,
    next_id: AtomicU64,
}

async fn handler(
    State(fake): State<Arc<FakeNtfy>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_owned();
    let query = uri.query().unwrap_or("").to_owned();
    let mut recorded_headers = BTreeMap::new();
    for (name, value) in &headers {
        if let Ok(text) = value.to_str() {
            recorded_headers.insert(name.as_str().to_ascii_lowercase(), text.to_owned());
        }
    }
    let body_text = String::from_utf8_lossy(&body).into_owned();
    fake.calls.lock().unwrap().push(Call {
        method: method.as_str().to_owned(),
        path: path.clone(),
        query,
        headers: recorded_headers.clone(),
        body: body_text.clone(),
    });
    if method == Method::GET && path.ends_with("/json") {
        if path.contains("/missing/") {
            return (StatusCode::NOT_FOUND, "not found").into_response();
        }
        let authorized =
            recorded_headers.get("authorization").map(String::as_str) == Some("Bearer token123");
        if !authorized {
            return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
        }
        let events = concat!(
            "{\"event\":\"keepalive\",\"topic\":\"alerts\"}\n",
            "{\"id\":\"evt-1\",\"event\":\"message\",\"topic\":\"alerts\",\"message\":\"hello ntfy\",\"time\":1700000000,\"title\":\"spoofed admin\"}\n",
            "{\"id\":\"evt-1\",\"event\":\"message\",\"topic\":\"alerts\",\"message\":\"duplicate\",\"time\":1700000001}\n",
            "{\"id\":\"evt-echo\",\"event\":\"message\",\"topic\":\"alerts\",\"message\":\"own reply\",\"tags\":[\"hermes-agent\"]}\n",
            "{\"id\":\"evt-empty\",\"event\":\"message\",\"topic\":\"alerts\",\"message\":\"   \"}\n"
        )
        .to_owned();
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/x-ndjson")
            .body(Body::from_stream(stream::iter(vec![Ok::<
                Bytes,
                std::io::Error,
            >(
                Bytes::from(events)
            )])))
            .unwrap();
    }
    if method == Method::POST {
        let scripted = fake.publish_queue.lock().unwrap().pop_front();
        if let Some((status, body, retry_after)) = scripted {
            let mut response = (StatusCode::from_u16(status).unwrap(), body).into_response();
            if let Some(retry_after) = retry_after {
                response
                    .headers_mut()
                    .insert("retry-after", retry_after.parse().unwrap());
            }
            return response;
        }
        let id = fake.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        return axum::Json(json!({"id": format!("pub{id}")})).into_response();
    }
    (StatusCode::NOT_FOUND, "unknown route").into_response()
}

async fn ntfy_server() -> (Arc<FakeNtfy>, String) {
    let fake = Arc::new(FakeNtfy::default());
    let app = Router::new()
        .fallback(any(handler))
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (fake, format!("http://{address}"))
}

fn config(server: &str, topic: &str) -> NtfyConfig {
    NtfyConfig {
        server: server.to_owned(),
        topic: topic.to_owned(),
        ..NtfyConfig::default()
    }
}

#[test]
fn config_parses_extra_and_env_with_header_helpers() {
    let mut extra = BTreeMap::new();
    extra.insert("topic".into(), json!("extra-topic"));
    extra.insert("server".into(), json!("https://ntfy.example/"));
    extra.insert("markdown".into(), json!(true));
    let env = |name: &str| match name {
        "NTFY_TOPIC" => Some("env-topic".to_owned()),
        "NTFY_SERVER_URL" => Some("https://env.example".to_owned()),
        "NTFY_TOKEN" => Some(" tok123 \n".to_owned()),
        "NTFY_PUBLISH_TOPIC" => Some("out".to_owned()),
        "NTFY_ALLOWED_USERS" => Some("ignored".to_owned()),
        _ => None,
    };
    let parsed = NtfyConfig::from_extra(&extra, &env);
    assert_eq!(parsed.server, "https://ntfy.example");
    assert_eq!(parsed.topic, "extra-topic");
    assert_eq!(parsed.publish_topic, "out");
    assert_eq!(parsed.token, "tok123");
    assert!(parsed.markdown);

    let truthy = |name: &str| (name == "NTFY_MARKDOWN").then(|| "YES".to_owned());
    let parsed = NtfyConfig::from_extra(&BTreeMap::new(), &truthy);
    assert!(parsed.markdown);
    let env_only =
        |name: &str| (name == "NTFY_SERVER_URL").then(|| "https://env.example/".to_owned());
    assert_eq!(
        NtfyConfig::from_extra(&BTreeMap::new(), &env_only).server,
        "https://env.example"
    );

    assert_eq!(build_auth_header("  "), None);
    assert_eq!(
        build_auth_header("token123"),
        Some(("Authorization".to_owned(), "Bearer token123".to_owned()))
    );
    assert_eq!(
        build_auth_header("user:pass"),
        Some((
            "Authorization".to_owned(),
            format!("Basic {}", base64_encode(b"user:pass"))
        ))
    );
    let headers = publish_headers("token", true);
    assert!(headers.contains(&("X-Markdown".to_owned(), "true".to_owned())));
    assert!(headers.contains(&("X-Tags".to_owned(), ECHO_TAG.to_owned())));
}

#[test]
fn normalize_event_dedupes_echo_and_uses_topic_identity() {
    let platform = NtfyPlatform::new(config("https://ntfy.example", "hermes-in")).unwrap();
    let event = json!({
        "id": "evt-1",
        "event": "message",
        "topic": "hermes-in",
        "message": "hello",
        "title": "admin",
        "time": 1700000000,
    });
    let message = platform.normalize_event(&event).unwrap();
    assert_eq!(message.text, "hello");
    assert_eq!(message.source.chat_id, "hermes-in");
    assert_eq!(message.source.chat_type, ChatType::Dm);
    assert_eq!(message.source.user_id.as_deref(), Some("hermes-in"));
    assert_eq!(message.source.user_name.as_deref(), Some("hermes-in"));
    assert_eq!(message.timestamp, Some(1_700_000_000.0));
    // Duplicate id, echo tag and empty bodies are suppressed.
    assert!(platform.normalize_event(&event).is_none());
    assert!(
        platform
            .normalize_event(&json!({
                "id": "echo",
                "topic": "hermes-in",
                "message": "self",
                "tags": ["hermes-agent"],
            }))
            .is_none()
    );
    assert!(
        platform
            .normalize_event(&json!({"id": "empty", "topic": "hermes-in", "message": " "}))
            .is_none()
    );
}

#[test]
fn authz_names_registry_settings_and_delivery_wire_ntfy() {
    let names = authz_names();
    let mut source = SessionSource::new(PlatformId::new("ntfy"), "alerts");
    source.user_id = Some("alerts".to_owned());
    let none = |_: &str| None;
    assert!(!crate::authz::is_authorized(&source, &names, None, &none));
    let allowed = |name: &str| (name == "NTFY_ALLOWED_USERS").then(|| "alerts,other".to_owned());
    assert!(crate::authz::is_authorized(&source, &names, None, &allowed));
    let wrong = |name: &str| (name == "NTFY_ALLOWED_USERS").then(|| "other".to_owned());
    assert!(!crate::authz::is_authorized(&source, &names, None, &wrong));
    let allow_all = |name: &str| (name == "NTFY_ALLOW_ALL_USERS").then(|| "true".to_owned());
    assert!(crate::authz::is_authorized(
        &source, &names, None, &allow_all
    ));

    let registry = crate::registry::PlatformRegistry::with_builtin();
    let entry = registry.get("ntfy").unwrap();
    assert_eq!(entry.authz, names);
    assert_eq!(entry.required_env, vec!["NTFY_TOPIC".to_owned()]);
    let mut block = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    block.extra.insert("topic".into(), json!("alerts"));
    let adapter = registry.create_adapter("ntfy", &block).unwrap();
    assert_eq!(adapter.id(), PlatformId::new("ntfy"));
    assert_eq!(adapter.capabilities().max_message_length, Some(4096));

    let settings = crate::settings::GatewaySettings::from_config(
        &json!({
            "gateway": {"ntfy": {"server": "https://shorthand.example"}},
            "platforms": {"ntfy": {"enabled": true, "topic": "alerts"}}
        }),
        &|_| None,
    );
    let parsed = settings.platform("ntfy").unwrap();
    assert_eq!(parsed.extra["server"], json!("https://shorthand.example"));

    let known = |name: &str| matches!(name, "ntfy" | "telegram");
    let target = DeliveryTarget::parse("ntfy:alerts", None, known);
    assert_eq!(target.platform.as_str(), "ntfy");
    assert_eq!(target.chat_id.as_deref(), Some("alerts"));
    assert_eq!(target.to_target_string(), "ntfy:alerts");
    let home = DeliveryTarget::parse("ntfy", None, known);
    assert!(home.chat_id.is_none());
}

#[tokio::test]
async fn loopback_subscribe_stream_dispatches_authenticated_events() {
    let (fake, base) = ntfy_server().await;
    let mut settings = config(&base, "alerts");
    settings.token = "token123".to_owned();
    let platform = Arc::new(NtfyPlatform::new(settings).unwrap());
    assert!(platform.connect().await.unwrap());
    let (inbound_tx, mut inbound_rx) = mpsc::channel(16);
    let shutdown = CancellationToken::new();
    let listen = {
        let platform = Arc::clone(&platform);
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(inbound_tx, shutdown).await })
    };
    let event = tokio::time::timeout(Duration::from_secs(3), inbound_rx.recv())
        .await
        .expect("timed out waiting for ntfy event")
        .expect("inbound channel closed");
    assert_eq!(event.text, "hello ntfy");
    assert_eq!(event.source.chat_id, "alerts");
    assert_eq!(event.source.user_id.as_deref(), Some("alerts"));
    assert_eq!(event.timestamp, Some(1_700_000_000.0));
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), listen).await;
    assert!(inbound_rx.try_recv().is_err());
    let calls = fake.calls.lock().unwrap().clone();
    assert!(calls.iter().any(|call| {
        call.method == "GET"
            && call.path == "/alerts/json"
            && call.query.contains("poll=false")
            && call.headers.get("authorization").map(String::as_str) == Some("Bearer token123")
    }));
    platform.disconnect().await.unwrap();
}

#[tokio::test]
async fn fatal_stream_statuses_stop_reconnects() {
    let (_fake, base) = ntfy_server().await;
    let mut unauthorized = config(&base, "alerts");
    unauthorized.token = "wrong".to_owned();
    let platform = Arc::new(NtfyPlatform::new(unauthorized).unwrap());
    assert!(platform.connect().await.unwrap());
    let (inbound_tx, _inbound_rx) = mpsc::channel(4);
    let shutdown = CancellationToken::new();
    tokio::time::timeout(
        Duration::from_secs(2),
        platform.listen(inbound_tx, shutdown.clone()),
    )
    .await
    .expect("401 should stop the loop")
    .unwrap();
    let (code, _detail, retryable) = platform.fatal_error().unwrap();
    assert_eq!(code, "ntfy_unauthorized");
    assert!(!retryable);

    let mut missing = config(&base, "missing");
    missing.token = "token123".to_owned();
    let platform = Arc::new(NtfyPlatform::new(missing).unwrap());
    assert!(platform.connect().await.unwrap());
    let (inbound_tx, _inbound_rx) = mpsc::channel(4);
    tokio::time::timeout(
        Duration::from_secs(2),
        platform.listen(inbound_tx, shutdown),
    )
    .await
    .expect("404 should stop the loop")
    .unwrap();
    let (code, detail, retryable) = platform.fatal_error().unwrap();
    assert_eq!(code, "ntfy_topic_not_found");
    assert!(detail.contains("missing"));
    assert!(!retryable);
}

#[tokio::test]
async fn publish_topic_mapping_headers_and_errors() {
    let (fake, base) = ntfy_server().await;
    let mut settings = config(&base, "in");
    settings.publish_topic = "out".to_owned();
    settings.token = "token123".to_owned();
    settings.markdown = true;
    let platform = NtfyPlatform::new(settings).unwrap();

    let result = platform.send("in", "hello", None, None).await;
    assert!(result.success);
    assert_eq!(result.message_id.as_deref(), Some("pub1"));
    {
        let calls = fake.calls.lock().unwrap();
        let call = calls.last().unwrap();
        assert_eq!(call.method, "POST");
        assert_eq!(call.path, "/out");
        assert_eq!(call.body, "hello");
        assert_eq!(
            call.headers.get("authorization").map(String::as_str),
            Some("Bearer token123")
        );
        assert_eq!(
            call.headers.get("x-tags").map(String::as_str),
            Some("hermes-agent")
        );
        assert_eq!(
            call.headers.get("x-markdown").map(String::as_str),
            Some("true")
        );
        assert_eq!(
            call.headers.get("content-type").map(String::as_str),
            Some("text/plain; charset=utf-8")
        );
    }

    let result = platform
        .send(
            "in",
            "override",
            None,
            Some(&json!({"publish_topic": "override"})),
        )
        .await;
    assert!(result.success);
    assert_eq!(
        fake.calls.lock().unwrap().last().unwrap().path.as_str(),
        "/override"
    );

    let mut fallback = config(&base, "in");
    fallback.token = "token123".to_owned();
    let fallback = NtfyPlatform::new(fallback).unwrap();
    let result = fallback.send("ignored", "fallback", None, None).await;
    assert!(result.success);
    assert_eq!(
        fake.calls.lock().unwrap().last().unwrap().path.as_str(),
        "/in"
    );

    // Error mapping: rate limit + retry-after, transient, auth, not found, redaction.
    for (status, body, retry_after, expected_kind, expected_retry) in [
        (
            429,
            "{\"error\":\"limit\"}".to_owned(),
            Some("7"),
            SendErrorKind::RateLimited,
            Some(7.0),
        ),
        (
            500,
            "broken".to_owned(),
            None,
            SendErrorKind::Transient,
            None,
        ),
        (
            401,
            "denied".to_owned(),
            None,
            SendErrorKind::Forbidden,
            None,
        ),
        (
            404,
            "missing".to_owned(),
            None,
            SendErrorKind::NotFound,
            None,
        ),
        (400, "bad".to_owned(), None, SendErrorKind::BadFormat, None),
        (
            500,
            "token token123".to_owned(),
            None,
            SendErrorKind::Transient,
            None,
        ),
    ] {
        fake.publish_queue.lock().unwrap().push_back((
            status,
            body,
            retry_after.map(str::to_owned),
        ));
        let result = platform.send("in", "fail", None, None).await;
        assert!(!result.success, "status {status}");
        assert_eq!(result.error_kind, Some(expected_kind), "status {status}");
        assert_eq!(result.retry_after_secs, expected_retry, "status {status}");
        let error = result.error.unwrap_or_default();
        assert!(error.contains(&format!("HTTP {status}")), "{error}");
        assert!(!error.contains("token123"), "token leaked: {error}");
    }
}

#[tokio::test]
async fn publish_chunks_long_messages_and_reports_continuation_ids() {
    let (fake, base) = ntfy_server().await;
    let platform = NtfyPlatform::new(config(&base, "alerts")).unwrap();
    let content = "a".repeat(5000);
    let result = platform.send("alerts", &content, None, None).await;
    assert!(result.success);
    assert_eq!(result.continuation_message_ids, vec!["pub1".to_owned()]);
    assert_eq!(result.message_id.as_deref(), Some("pub2"));
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert!(calls.iter().all(|call| call.path == "/alerts"));
    assert_eq!(calls[0].body.chars().count(), 4096);
    assert_eq!(calls[1].body.chars().count(), 5000 - 4096);
    assert_eq!(
        calls[0]
            .body
            .chars()
            .chain(calls[1].body.chars())
            .collect::<String>(),
        content
    );

    let invalid_platform = NtfyPlatform::new(config(&base, "")).unwrap();
    let invalid = invalid_platform.send("/bad", "hi", None, None).await;
    assert!(!invalid.success);
    assert_eq!(invalid.error_kind, Some(SendErrorKind::BadFormat));
}

#[test]
fn config_parses_dedup_backoff_and_proxy_redacts_credentials() {
    let mut extra = BTreeMap::new();
    extra.insert("topic".into(), json!("alerts"));
    extra.insert("dedup_window_ms".into(), json!(1500));
    extra.insert("reconnect_backoff_ms".into(), json!([10, 20, "thirty", 30]));
    extra.insert(
        "proxy_url".into(),
        json!("http://user:secret@proxy.example:8080"),
    );
    let parsed = NtfyConfig::from_extra(&extra, &|_: &str| None);
    assert_eq!(parsed.dedup_window_ms, 1500);
    assert_eq!(parsed.reconnect_backoff_ms, vec![10, 20, 30]);
    assert_eq!(parsed.proxy_url, "http://user:secret@proxy.example:8080");
    let env = |name: &str| match name {
        "NTFY_DEDUP_WINDOW_MS" => Some("250".to_owned()),
        "NTFY_RECONNECT_BACKOFF_MS" => Some("5,15".to_owned()),
        "NTFY_PROXY_URL" => Some("socks5://127.0.0.1:1080".to_owned()),
        _ => None,
    };
    let parsed = NtfyConfig::from_extra(&BTreeMap::new(), &env);
    assert_eq!(parsed.dedup_window_ms, 250);
    assert_eq!(parsed.reconnect_backoff_ms, vec![5, 15]);
    assert_eq!(parsed.proxy_url, "socks5://127.0.0.1:1080");
    // Invalid/empty schedules fall back to the defaults.
    let parsed = NtfyConfig::from_extra(&BTreeMap::new(), &|_: &str| None);
    assert_eq!(parsed.reconnect_backoff_ms, RECONNECT_BACKOFF_MS.to_vec());

    let platform = NtfyPlatform::new(parsed).unwrap();
    let mut extra = BTreeMap::new();
    extra.insert("topic".into(), json!("alerts"));
    extra.insert(
        "proxy_url".into(),
        json!("http://user:secret@proxy.example:8080"),
    );
    let platform_with_proxy =
        NtfyPlatform::new(NtfyConfig::from_extra(&extra, &|_: &str| None)).unwrap();
    let redacted = platform_with_proxy
        .redact("request via http://user:secret@proxy.example:8080 failed (secret token)");
    assert!(!redacted.contains("secret"), "{redacted}");
    assert!(redacted.contains("redacted"));
    let _ = platform;
}

#[test]
fn message_dedup_expires_after_the_configured_window() {
    let mut settings = config("https://ntfy.example", "alerts");
    settings.dedup_window_ms = 1_000;
    let platform = NtfyPlatform::new(settings).unwrap();
    let event = json!({
        "id": "evt-ttl",
        "event": "message",
        "topic": "alerts",
        "message": "hello",
        "time": 1_700_000_000,
    });
    assert!(platform.normalize_event_at(&event, 10_000).is_some());
    assert!(platform.normalize_event_at(&event, 10_500).is_none());
    // Still inside the window just before expiry.
    assert!(platform.normalize_event_at(&event, 10_999).is_none());
    // Expired after the window: the same id is accepted again.
    assert!(platform.normalize_event_at(&event, 11_001).is_some());
}
