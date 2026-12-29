use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::Bytes;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::*;

fn activity_event(id: &str) -> Value {
    json!({
        "schema": ACTIVITY_EVENT_SCHEMA,
        "eventId": id,
        "sessionId": "session-1",
        "hookEventName": "PreToolUse",
        "status": "ok",
        "occurredAt": "2026-06-16T06:00:00Z",
        "toolName": "execute_code",
    })
}

fn merge(base: Value, extra: Value) -> Value {
    let mut object = base.as_object().cloned().unwrap_or_default();
    if let Some(patch) = extra.as_object() {
        for (key, value) in patch {
            object.insert(key.clone(), value.clone());
        }
    }
    Value::Object(object)
}

#[test]
fn content_detection_recurses_and_scalars_validate() {
    assert!(has_content_field(&json!({"text": "hello"})));
    assert!(has_content_field(&json!({"nested": {"messages": []}})));
    assert!(!has_content_field(
        &json!({"eventId": "evt-1", "messageId": "msg-1"})
    ));
    assert_eq!(
        validate_activity_event(&json!({"schema": "wrong"})).unwrap_err(),
        "unsupported activity event schema"
    );
    assert!(
        validate_activity_event(&merge(
            activity_event("1"),
            json!({"transcript_path": "/tmp/x"})
        ))
        .unwrap_err()
        .contains("not allowed")
    );
    assert!(
        validate_activity_event(&merge(activity_event("1"), json!({"durationMs": -1}))).is_err()
    );
    assert!(
        validate_activity_event(&merge(activity_event("1"), json!({"status": "weird"}))).is_err()
    );
    let truncated = validate_activity_event(&merge(
        activity_event("2"),
        json!({"toolInput": "x".repeat(ACTIVITY_CONTENT_CAP + 10)}),
    ))
    .unwrap();
    assert_eq!(truncated["truncated"], json!(true));
    assert_eq!(
        truncated["toolInput"].as_str().unwrap().chars().count(),
        ACTIVITY_CONTENT_CAP
    );
}

#[test]
fn activity_queue_bounds_drops_and_drains_schema() {
    let queue = ActivityQueue::new(2);
    for id in ["evt-1", "evt-2", "evt-3"] {
        queue.push(&activity_event(id)).unwrap();
    }
    assert_eq!(queue.size(), 2);
    let drained = queue.drain(10);
    assert_eq!(drained["schema"], json!(ACTIVITY_DRAIN_SCHEMA));
    assert_eq!(drained["dropped"], json!(1));
    assert_eq!(drained["events"].as_array().unwrap().len(), 2);
    assert_eq!(drained["events"][0]["eventId"], json!("evt-2"));
    assert_eq!(queue.size(), 0);
}

#[test]
fn config_uses_extra_then_env_and_auto_generates_token() {
    let mut extra = BTreeMap::new();
    extra.insert("runtime_session".into(), json!("sess"));
    extra.insert("port".into(), json!(0));
    extra.insert("max_body_bytes".into(), json!(2048));
    let env = |name: &str| (name == "RAFT_PATH").then(|| "wake".to_owned());
    let parsed = RaftConfig::from_extra(&extra, &env);
    assert_eq!(parsed.path, "/wake");
    assert_eq!(parsed.runtime_session, "sess");
    assert_eq!(parsed.max_body_bytes, 2048);
    let platform = RaftPlatform::new(parsed);
    assert!(platform.bridge_token().len() >= 32);
    let blank = RaftConfig {
        bridge_token: "   ".into(),
        ..RaftConfig::default()
    };
    let platform = RaftPlatform::new(blank);
    assert!(!platform.bridge_token().is_empty());
    assert_ne!(platform.bridge_token(), "None");
}

#[tokio::test]
async fn wake_and_activity_endpoints_enforce_auth_content_and_size() {
    let platform = RaftPlatform::new(RaftConfig::from_extra(
        &BTreeMap::from([
            ("bridge_token".to_owned(), json!("bridge-secret")),
            ("port".to_owned(), json!(0)),
            ("max_body_bytes".to_owned(), json!(512)),
        ]),
        &|_| None,
    ));
    assert!(platform.connect().await.unwrap());
    let port = platform.bound_port().unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let listen = RaftPlatform {
        inner: platform.inner.clone(),
    };
    let listener = tokio::spawn(async move { listen.listen(tx, stop).await });
    tokio::task::yield_now().await;
    let client = reqwest::Client::new();
    let base = format!("http://127.0.0.1:{port}");
    let health: Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], json!("ok"));
    assert_eq!(health["runtimeSession"], json!("default"));

    let unauthorized = client
        .post(format!("{base}/wake"))
        .json(&json!({"eventId": "wake-1"}))
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), 401);

    let content = client
        .post(format!("{base}/wake"))
        .header(BRIDGE_TOKEN_HEADER, "bridge-secret")
        .json(&json!({"eventId": "wake-1", "text": "do work"}))
        .send()
        .await
        .unwrap();
    assert_eq!(content.status(), 400);
    assert_eq!(
        content.json::<Value>().await.unwrap()["error"],
        json!("content_not_allowed")
    );

    let accepted = client
        .post(format!("{base}/wake"))
        .header(BRIDGE_TOKEN_HEADER, "bridge-secret")
        .json(&json!({"eventId": "wake-2"}))
        .send()
        .await
        .unwrap();
    assert_eq!(accepted.status(), 202);
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.source.platform.as_str(), "raft");
    assert_eq!(event.source.chat_id, "default");
    assert_eq!(event.text, WAKE_PROMPT);
    assert_eq!(event.message_id.as_deref(), Some("wake-2"));

    let oversized = client
        .post(format!("{base}/wake"))
        .header(BRIDGE_TOKEN_HEADER, "bridge-secret")
        .body(Bytes::from(vec![b'x'; 1024]))
        .send()
        .await
        .unwrap();
    assert_eq!(oversized.status(), 413);

    let bad_activity = client
        .post(format!("{base}/activity"))
        .header(BRIDGE_TOKEN_HEADER, "bridge-secret")
        .json(&merge(
            activity_event("evt-1"),
            json!({"transcript_path": "/tmp/session.jsonl"}),
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_activity.status(), 400);

    for id in ["evt-1", "evt-2"] {
        let response = client
            .post(format!("{base}/activity"))
            .header(BRIDGE_TOKEN_HEADER, "bridge-secret")
            .json(&activity_event(id))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 202);
    }
    let drain = client
        .get(format!("{base}/activity/drain?max=1"))
        .header(BRIDGE_TOKEN_HEADER, "bridge-secret")
        .send()
        .await
        .unwrap();
    assert_eq!(drain.status(), 200);
    let body: Value = drain.json().await.unwrap();
    assert_eq!(body["schema"], json!(ACTIVITY_DRAIN_SCHEMA));
    assert_eq!(body["events"].as_array().unwrap().len(), 1);

    shutdown.cancel();
    let _ = listener.await;
    platform.disconnect().await.unwrap();
}
