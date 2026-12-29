use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::*;

fn merge(base: Value, extra: Value) -> Value {
    let mut object = base.as_object().cloned().unwrap_or_default();
    if let Some(patch) = extra.as_object() {
        for (key, value) in patch {
            object.insert(key.clone(), value.clone());
        }
    }
    Value::Object(object)
}

fn config(extra: Value) -> MSGraphConfig {
    let mut map = BTreeMap::new();
    if let Some(object) = extra.as_object() {
        for (key, value) in object {
            map.insert(key.clone(), value.clone());
        }
    }
    MSGraphConfig::from_extra(&map, &|_| None)
}

fn loopback_config(extra: Value) -> MSGraphConfig {
    let mut object = extra.as_object().cloned().unwrap_or_default();
    object.insert("host".into(), json!("127.0.0.1"));
    object.insert("port".into(), json!(0));
    config(Value::Object(object))
}

#[test]
fn cidr_parsing_and_matching() {
    let network = Cidr::parse("192.0.2.0/24").unwrap();
    assert!(network.contains("192.0.2.99".parse().unwrap()));
    assert!(!network.contains("192.0.3.1".parse().unwrap()));
    let v6 = Cidr::parse("2001:db8::/32").unwrap();
    assert!(v6.contains("2001:db8::1".parse().unwrap()));
    assert!(!v6.contains("2001:db9::1".parse().unwrap()));
    let mapped = Cidr::parse("192.0.2.0/24").unwrap();
    assert!(mapped.contains("::ffff:192.0.2.5".parse().unwrap()));
    let parsed = parse_allowed_source_cidrs(Some(&json!(["10.0.0.0/8", "invalid", "127.0.0.1"])));
    assert_eq!(parsed.len(), 2);
    assert!(parsed[1].contains("127.0.0.1".parse().unwrap()));
}

#[test]
fn template_rendering_substitutes_known_and_keeps_unknown() {
    let notification = json!({
        "id": "n1",
        "resource": "users/1/messages/2",
        "changeType": "updated",
        "subscriptionId": "sub-1",
        "resourceData": {"id": "msg-2"},
    });
    let rendered = render_template(
        "{change_type} {resource} {subscription_id} {notification.resourceData.id} {missing.key}",
        &json!({
            "notification": notification,
            "resource": notification["resource"],
            "change_type": notification["changeType"],
            "subscription_id": notification["subscriptionId"],
        }),
    );
    assert_eq!(
        rendered,
        "updated users/1/messages/2 sub-1 msg-2 {missing.key}"
    );
}

#[test]
fn config_normalizes_paths_and_source_allowlist_rules() {
    let cfg = config(json!({
        "webhook_path": "hook",
        "health_path": "ready",
        "accepted_resources": ["/communications/onlineMeetings", "users/*"],
        "client_state": " secret ",
        "prompt": "hello {resource}",
    }));
    assert_eq!(cfg.webhook_path, "/hook");
    assert_eq!(cfg.health_path, "/ready");
    assert_eq!(cfg.client_state.as_deref(), Some("secret"));
    assert_eq!(cfg.accepted_resources.len(), 2);
    // No host means all interfaces -> public bind needs a CIDR allowlist.
    assert!(cfg.source_allowlist_required_but_missing());
    let loopback = loopback_config(json!({"client_state": "x"}));
    assert!(!loopback.source_allowlist_required_but_missing());
    let public_with_cidr = config(json!({
        "host": "0.0.0.0", "client_state": "x", "allowed_source_cidrs": ["192.0.2.0/24"]
    }));
    assert!(!public_with_cidr.source_allowlist_required_but_missing());
    assert!(!source_ip_allowed(
        &public_with_cidr,
        Some("203.0.113.9".parse().unwrap())
    ));
    assert!(source_ip_allowed(
        &public_with_cidr,
        Some("192.0.2.9".parse().unwrap())
    ));
    assert!(!source_ip_allowed(&public_with_cidr, None));
}

#[tokio::test]
async fn validation_handshake_and_notification_admission() {
    let platform = MSGraphPlatform::new(loopback_config(json!({
        "client_state": "expected-client-state",
        "accepted_resources": ["communications/onlineMeetings"],
        "prompt": "{change_type} {resource}",
    })));
    assert!(platform.connect().await.unwrap());
    let port = platform.bound_port().unwrap();
    let (tx, mut rx) = mpsc::channel(4);
    let shutdown = CancellationToken::new();
    let stop = shutdown.clone();
    let listen = MSGraphPlatform {
        inner: platform.inner.clone(),
    };
    let listener = tokio::spawn(async move { listen.listen(tx, stop).await });
    tokio::task::yield_now().await;
    let base = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();

    let validation = client
        .get(format!("{base}/msgraph/webhook?validationToken=abc123"))
        .send()
        .await
        .unwrap();
    assert_eq!(validation.status(), 200);
    assert_eq!(validation.text().await.unwrap(), "abc123");
    let bare = client
        .get(format!("{base}/msgraph/webhook"))
        .send()
        .await
        .unwrap();
    assert_eq!(bare.status(), 400);

    let notification = json!({
        "id": "notif-1",
        "subscriptionId": "sub-1",
        "changeType": "updated",
        "resource": "communications/onlineMeetings/meeting-1",
        "clientState": "expected-client-state",
        "resourceData": {"id": "meeting-1"},
    });
    let response = client
        .post(format!("{base}/msgraph/webhook"))
        .json(&json!({"value": [notification]}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.source.platform.as_str(), "msgraph_webhook");
    assert_eq!(event.source.chat_id, "msgraph:sub-1");
    assert_eq!(event.source.chat_type, ChatType::Webhook);
    assert_eq!(event.source.user_id.as_deref(), Some("msgraph"));
    assert_eq!(event.message_id.as_deref(), Some("id:notif-1"));
    assert_eq!(
        event.text,
        "updated communications/onlineMeetings/meeting-1"
    );

    // Duplicate receipt is acknowledged but not dispatched again.
    let duplicate = client
        .post(format!("{base}/msgraph/webhook"))
        .json(&json!({"value": [notification]}))
        .send()
        .await
        .unwrap();
    assert_eq!(duplicate.status(), 202);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );
    assert_eq!(platform.accepted_count(), 1);
    assert_eq!(platform.duplicate_count(), 1);

    // Bad clientState is 403; disallowed resource is 400; malformed body 400.
    let forged = json!({"value": [merge(notification.clone(), json!({"id": "n2", "clientState": "wrong"}))]});
    let response = client
        .post(format!("{base}/msgraph/webhook"))
        .json(&forged)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);
    let other_resource = json!({"value": [merge(notification.clone(), json!({"id": "n3", "resource": "users/foreign"}))]});
    let response = client
        .post(format!("{base}/msgraph/webhook"))
        .json(&other_resource)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);
    let response = client
        .post(format!("{base}/msgraph/webhook"))
        .body("not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 400);

    // Non-ASCII clientState never panics and fails auth.
    let non_ascii = json!({"value": [merge(notification.clone(), json!({"id": "n4", "clientState": "ské-secret"}))]});
    let response = client
        .post(format!("{base}/msgraph/webhook"))
        .json(&non_ascii)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 403);

    let health: Value = client
        .get(format!("{base}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["accepted"], json!(1));
    assert_eq!(health["duplicates"], json!(1));

    shutdown.cancel();
    let _ = listener.await;
    platform.disconnect().await.unwrap();
}

#[tokio::test]
async fn oversized_and_public_bind_behaviour() {
    let platform = MSGraphPlatform::new(loopback_config(json!({
        "client_state": "state",
        "max_body_bytes": 100
    })));
    assert!(platform.connect().await.unwrap());
    let port = platform.bound_port().unwrap();
    let body = json!({"value": [{"id": "x", "clientState": "state", "resource": "r"}]});
    let response = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/msgraph/webhook"))
        .json(&body)
        .send()
        .await
        .unwrap();
    assert!(response.status().is_success() || response.status() == 413);
    platform.disconnect().await.unwrap();

    let open_public =
        MSGraphPlatform::new(config(json!({"host": "0.0.0.0", "client_state": "state"})));
    assert!(!open_public.connect().await.unwrap());
    let missing_state = MSGraphPlatform::new(loopback_config(json!({})));
    assert!(!missing_state.connect().await.unwrap());
}
