use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router as AxumRouter;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::codec::base64_encode;
use crate::platform::{Platform, PlatformCapabilities, SendResult};
use crate::router::{GatewayRouter, TurnRunner};
use crate::routes::RouteIndex;
use crate::settings::GatewaySettings;

fn github_sig(secret: &str, body: &[u8]) -> String {
    format!("sha256={}", hex(&hmac_sha256(secret.as_bytes(), body)))
}

fn v2_headers(secret: &str, body: &[u8]) -> Vec<(&'static str, String)> {
    let timestamp = now_epoch() as i64;
    let mut signed = timestamp.to_string().into_bytes();
    signed.push(b'.');
    signed.extend_from_slice(body);
    vec![
        ("X-Webhook-Timestamp", timestamp.to_string()),
        (
            "X-Webhook-Signature-V2",
            hex(&hmac_sha256(secret.as_bytes(), &signed)),
        ),
    ]
}

fn headers_with(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.insert(
            axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    headers
}

#[test]
fn signature_families_verify_and_reject_legacy_v1() {
    let body = br#"{"ok":true}"#;
    let secret = "route-secret";
    let github = github_sig(secret, body);
    assert!(validate_signature(
        &headers_with(&[("X-Hub-Signature-256", &github)]),
        body,
        secret,
        None,
        "r"
    ));
    assert!(validate_signature(
        &headers_with(&[("X-Hub-Signature-256", &github)]),
        body,
        secret,
        Some("github"),
        "r"
    ));
    assert!(!validate_signature(
        &headers_with(&[("X-Hub-Signature-256", &github)]),
        body,
        secret,
        Some("generic"),
        "r"
    ));
    // Body-only V1 is rejected, and a V2 header never downgrades to V1.
    let v1 = hex(&hmac_sha256(secret.as_bytes(), body));
    assert!(!validate_signature(
        &headers_with(&[("X-Webhook-Signature", &v1)]),
        body,
        secret,
        None,
        "r"
    ));
    let timestamp = now_epoch() as i64;
    let mut signed = timestamp.to_string().into_bytes();
    signed.push(b'.');
    signed.extend_from_slice(body);
    let v2 = hex(&hmac_sha256(secret.as_bytes(), &signed));
    assert!(validate_signature(
        &headers_with(&[
            ("X-Webhook-Signature-V2", &v2),
            ("X-Webhook-Timestamp", &timestamp.to_string())
        ]),
        body,
        secret,
        Some("generic"),
        "r"
    ));
    assert!(!validate_signature(
        &headers_with(&[
            ("X-Webhook-Signature-V2", &v2),
            ("X-Webhook-Signature", &v1)
        ]),
        body,
        secret,
        None,
        "r"
    ));
    // Linear and GitLab.
    let linear = hex(&hmac_sha256(secret.as_bytes(), body));
    assert!(validate_signature(
        &headers_with(&[("linear-signature", &linear)]),
        body,
        secret,
        Some("linear"),
        "r"
    ));
    assert!(validate_signature(
        &headers_with(&[("X-Gitlab-Token", secret)]),
        body,
        secret,
        Some("gitlab"),
        "r"
    ));
    // Svix / Standard Webhooks with whsec_ key.
    let raw_key = b"k".repeat(32);
    let whsec = format!("whsec_{}", base64_encode(&raw_key));
    let msg_id = "msg_1";
    let timestamp = (now_epoch() as i64).to_string();
    let mut s = msg_id.as_bytes().to_vec();
    s.push(b'.');
    s.extend_from_slice(timestamp.as_bytes());
    s.push(b'.');
    s.extend_from_slice(body);
    let signature = format!("v1,{}", base64_encode(&hmac_sha256(&raw_key, &s)));
    assert!(validate_signature(
        &headers_with(&[
            ("svix-id", msg_id),
            ("svix-timestamp", &timestamp),
            ("svix-signature", &signature)
        ]),
        body,
        &whsec,
        Some("generic"),
        "r"
    ));
    // Stale timestamp rejected.
    let old = (now_epoch() as i64 - 1000).to_string();
    let mut old_signed = msg_id.as_bytes().to_vec();
    old_signed.push(b'.');
    old_signed.extend_from_slice(old.as_bytes());
    old_signed.push(b'.');
    old_signed.extend_from_slice(body);
    let old_sig = format!("v1,{}", base64_encode(&hmac_sha256(&raw_key, &old_signed)));
    assert!(!validate_signature(
        &headers_with(&[
            ("svix-id", msg_id),
            ("svix-timestamp", &old),
            ("svix-signature", &old_sig)
        ]),
        body,
        &whsec,
        None,
        "r"
    ));
    // No signature header with a configured secret fails closed.
    assert!(!validate_signature(
        &HeaderMap::new(),
        body,
        secret,
        None,
        "r"
    ));
}

#[test]
fn declarative_filters_and_prompt_rendering() {
    let headers = headers_with(&[("X-Trace", "abc")]);
    let payload = json!({
        "action": "opened",
        "pull_request": {"number": 7, "title": "Fix"},
        "labels": ["bug", "urgent"],
        "nested": {"present": true}
    });
    let route = json!({"filters": [
        {"field": "action", "equals": "opened"},
        {"all": [
            {"field": "pull_request.number", "in": [6, 7]},
            {"field": "labels", "contains": "urgent"},
            {"field": "pull_request.title", "regex": "^F"},
            {"not": {"field": "action", "equals": "closed"}},
            {"field": "nested.missing", "exists": false},
            {"field": "headers.X-Trace", "equals": "abc"}
        ]}
    ]});
    assert!(route_filters_match(
        &route, &payload, "push", &headers, None
    ));
    let failing = json!({"filters": {"field": "action", "equals": "closed"}});
    assert!(!route_filters_match(
        &failing, &payload, "push", &headers, None
    ));
    let missing = json!({"filters": [{"field": "nested.missing", "missing": true}]});
    assert!(route_filters_match(
        &missing, &payload, "push", &headers, None
    ));
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("values.json"), r#"["bug","other"]"#).unwrap();
    let in_file = json!({"filters": {"field": "labels.0", "in_file": "values.json"}});
    assert!(route_filters_match(
        &in_file,
        &payload,
        "push",
        &headers,
        Some(dir.path())
    ));
    let rendered = render_prompt(
        "PR {pull_request.number}: {action} event={event_type} missing={nope} raw={__raw__}",
        &payload,
        "push",
        "route",
    );
    assert!(rendered.starts_with("PR 7: opened event=push missing={nope} raw={"));
    assert!(rendered.contains("\"action\": \"opened\""));
    assert!(
        render_prompt("", &payload, "push", "route")
            .starts_with("Webhook event 'push' on route 'route'")
    );
    // Coalesce validation.
    assert!(
        validate_coalesce_config("r", &json!({"coalesce": {"key": "pull_request.number"}})).is_ok()
    );
    assert!(
        validate_coalesce_config("r", &json!({"coalesce": {"key": "x", "window_seconds": 0}}))
            .is_err()
    );
    assert!(
        validate_coalesce_config(
            "r",
            &json!({"coalesce": {"key": "x"}, "deliver_only": true})
        )
        .is_err()
    );
    assert!(validate_coalesce_config("r", &json!({"coalesce": "x"})).is_err());
}

struct CollectRunner {
    prompts: Mutex<Vec<String>>,
}

#[async_trait]
impl TurnRunner for CollectRunner {
    async fn run(&self, request: crate::router::TurnRequest) -> anyhow::Result<String> {
        self.prompts.lock().unwrap().push(request.text);
        Ok("done".to_owned())
    }
}

fn webhook_config(routes: Value, extra: Value) -> WebhookConfig {
    let mut map = BTreeMap::new();
    if let Some(route_map) = routes.as_object() {
        for (name, route) in route_map {
            map.insert(name.clone(), route.clone());
        }
    }
    let mut config = WebhookConfig {
        host: "127.0.0.1".to_owned(),
        port: 0,
        secret: "global-secret".to_owned(),
        routes: map,
        ..WebhookConfig::default()
    };
    if let Some(object) = extra.as_object() {
        if let Some(rate) = object.get("rate_limit").and_then(Value::as_u64) {
            config.rate_limit = rate as usize;
        }
        if let Some(root) = object.get("profile_root").and_then(Value::as_str) {
            config.profile_root = Some(PathBuf::from(root));
        }
    }
    config
}

async fn wait_bound(platform: &Arc<WebhookPlatform>) -> SocketAddr {
    for _ in 0..200 {
        if let Some(addr) = platform.bound_addr() {
            return addr;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("webhook server did not bind");
}

async fn start_router(
    platform: Arc<WebhookPlatform>,
    runner: Arc<CollectRunner>,
) -> (SocketAddr, tokio::task::JoinHandle<()>, CancellationToken) {
    let dir = tempfile::tempdir().unwrap();
    let routes = RouteIndex::open(dir.path()).unwrap();
    std::mem::forget(dir);
    let mut router = GatewayRouter::new(
        GatewaySettings::default(),
        None,
        None,
        routes,
        runner,
        Arc::new(|_: &str| None),
    );
    router.add_platform(platform.clone(), authz_names());
    let router = Arc::new(router);
    let shutdown = CancellationToken::new();
    let task = tokio::spawn({
        let shutdown = shutdown.clone();
        let router = Arc::clone(&router);
        async move {
            let _ = router.run(shutdown).await;
        }
    });
    let addr = wait_bound(&platform).await;
    (addr, task, shutdown)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loopback_ingress_auth_filter_dedupe_and_rate_limit() {
    let routes = json!({
        "pr": {
            "secret": "app-secret",
            "signature": "github",
            "events": ["push"],
            "prompt": "PR {pull_request.number}: {action}",
            "filters": [{"field": "action", "equals": "opened"}],
            "deliver": "log"
        }
    });
    let platform =
        Arc::new(WebhookPlatform::new(webhook_config(routes, json!({"rate_limit": 5}))).unwrap());
    let runner = Arc::new(CollectRunner {
        prompts: Mutex::default(),
    });
    let (addr, task, shutdown) = start_router(platform.clone(), runner.clone()).await;
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/webhooks/pr");
    let body = br#"{"action":"opened","pull_request":{"number":7}}"#;

    // Invalid signature gets the same 404 as an unknown route and does not consume rate limit.
    let response = client
        .post(&url)
        .header("X-GitHub-Event", "push")
        .header("X-GitHub-Delivery", "bad")
        .header("X-Hub-Signature-256", "sha256=bad")
        .body(body.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 404);
    assert_eq!(
        response.json::<Value>().await.unwrap()["error"],
        "Unknown route: pr"
    );

    // Event filter ignores unknown event types.
    let response = client
        .post(&url)
        .header("X-GitHub-Event", "issues")
        .header("X-GitHub-Delivery", "evt")
        .header("X-Hub-Signature-256", github_sig("app-secret", body))
        .body(body.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.json::<Value>().await.unwrap()["status"], "ignored");

    // Filter mismatch ignored.
    let closed = br#"{"action":"closed","pull_request":{"number":7}}"#;
    let response = client
        .post(&url)
        .header("X-GitHub-Event", "push")
        .header("X-GitHub-Delivery", "closed")
        .header("X-Hub-Signature-256", github_sig("app-secret", closed))
        .body(closed.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.json::<Value>().await.unwrap()["reason"], "filter");

    // Accepted delivery reaches the injectable router TurnRunner.
    let response = client
        .post(&url)
        .header("X-GitHub-Event", "push")
        .header("X-GitHub-Delivery", "d1")
        .header("X-Hub-Signature-256", github_sig("app-secret", body))
        .body(body.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    assert_eq!(
        response.json::<Value>().await.unwrap()["status"],
        "accepted"
    );
    for _ in 0..100 {
        if !runner.prompts.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(runner.prompts.lock().unwrap().as_slice(), ["PR 7: opened"]);
    // Ignored and duplicate requests still consume rate-limit tokens after auth.
    let response = client
        .post(&url)
        .header("X-GitHub-Event", "push")
        .header("X-GitHub-Delivery", "d1")
        .header("X-Hub-Signature-256", github_sig("app-secret", body))
        .body(body.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["status"],
        "duplicate"
    );
    // Next valid event is within the limit.
    let mut body2 = body.to_vec();
    body2.extend_from_slice(b" ");
    let response = client
        .post(&url)
        .header("X-GitHub-Event", "push")
        .header("X-GitHub-Delivery", "d2")
        .header("X-Hub-Signature-256", github_sig("app-secret", &body2))
        .body(body2.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    for _ in 0..100 {
        if runner.prompts.lock().unwrap().len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // Third accepted event is rate limited.
    let response = client
        .post(&url)
        .header("X-GitHub-Event", "push")
        .header("X-GitHub-Delivery", "d3")
        .header("X-Hub-Signature-256", github_sig("app-secret", &body2))
        .body(body2)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 429);

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    platform.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn coalescing_supersedes_latest_event_and_flushes_on_disconnect() {
    let routes = json!({
        "deploy": {
            "secret": "sec",
            "prompt": "Deploy {service}: {state}",
            "coalesce": {"key": "service", "window_seconds": 0.5, "max_wait_seconds": 2}
        }
    });
    let platform = Arc::new(WebhookPlatform::new(webhook_config(routes, json!({}))).unwrap());
    let runner = Arc::new(CollectRunner {
        prompts: Mutex::default(),
    });
    let (addr, task, shutdown) = start_router(platform.clone(), runner.clone()).await;
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/webhooks/deploy");
    let send = |body: String, delivery: &'static str| {
        let client = client.clone();
        let url = url.clone();
        async move {
            let bytes = body.clone().into_bytes();
            let mut headers = headers_with(
                &v2_headers("sec", &bytes)
                    .iter()
                    .map(|(k, v)| (*k, v.as_str()))
                    .collect::<Vec<_>>(),
            );
            headers.insert("X-Request-ID", delivery.parse().unwrap());
            let response = client
                .post(&url)
                .headers(headers)
                .body(bytes)
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            (status, response.json::<Value>().await.unwrap())
        }
    };
    for (index, state) in ["queued", "running", "finished"].into_iter().enumerate() {
        let (status, body) = send(
            json!({"service": "api", "state": state}).to_string(),
            Box::leak(format!("dep-{index}").into_boxed_str()),
        )
        .await;
        assert_eq!(status, 202);
        assert_eq!(body["status"], "coalesced");
    }
    // Unresolved coalesce key dispatches immediately.
    let (status, body) = send(json!({"state": "orphan"}).to_string(), "no-key").await;
    assert_eq!(status, 202);
    assert_eq!(body["status"], "accepted");
    for _ in 0..400 {
        if !runner.prompts.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        runner
            .prompts
            .lock()
            .unwrap()
            .first()
            .is_some_and(|prompt| prompt.contains("Deploy {service}: orphan"))
    );
    for _ in 0..400 {
        if runner.prompts.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let prompts = runner.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert!(prompts[1].contains("Deploy api: finished"));
    assert!(prompts[1].contains("3 webhook events"));
    // Buffered events are flushed on disconnect.
    platform.inner.release_delivery_id("default|deploy|flush-1");
    let (status, _) = send(
        json!({"service": "web", "state": "one"}).to_string(),
        "flush-1",
    )
    .await;
    assert_eq!(status, 202);
    platform.disconnect().await.unwrap();
    for _ in 0..400 {
        if runner.prompts.lock().unwrap().len() >= 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        runner
            .prompts
            .lock()
            .unwrap()
            .iter()
            .any(|p| p.contains("Deploy web: one"))
    );
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}

struct RecordingPlatform {
    id: PlatformId,
    sent: Mutex<Vec<(String, String)>>,
}

#[async_trait]
impl Platform for RecordingPlatform {
    fn id(&self) -> PlatformId {
        self.id.clone()
    }
    fn capabilities(&self) -> PlatformCapabilities {
        PlatformCapabilities::default()
    }
    async fn connect(&self) -> anyhow::Result<bool> {
        Ok(true)
    }
    async fn disconnect(&self) -> anyhow::Result<()> {
        Ok(())
    }
    async fn send(
        &self,
        chat_id: &str,
        content: &str,
        _reply_to: Option<&str>,
        _metadata: Option<&Value>,
    ) -> SendResult {
        self.sent
            .lock()
            .unwrap()
            .push((chat_id.to_owned(), content.to_owned()));
        SendResult::ok(Some("m1".to_owned()))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliver_only_routes_to_cross_platform_messenger() {
    let routes = json!({
        "notify": {
            "secret": "sec",
            "prompt": "Alert: {message}",
            "deliver": "telegram",
            "deliver_extra": {"chat_id": "42"},
            "deliver_only": true
        }
    });
    let platform = Arc::new(WebhookPlatform::new(webhook_config(routes, json!({}))).unwrap());
    let messenger = Arc::new(GatewayMessenger::new());
    let telegram = Arc::new(RecordingPlatform {
        id: PlatformId::new("telegram"),
        sent: Mutex::default(),
    });
    messenger.register(telegram.clone());
    platform.attach_messenger(messenger);
    assert!(platform.connect().await.unwrap());
    let (inbound_tx, _inbound_rx) = tokio::sync::mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let server = tokio::spawn({
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        async move {
            let _ = platform.listen(inbound_tx, shutdown).await;
        }
    });
    let addr = wait_bound(&platform).await;
    let body = json!({"message": "disk full"}).to_string();
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/webhooks/notify"))
        .headers(headers_with(
            &v2_headers("sec", body.as_bytes())
                .iter()
                .map(|(k, v)| (*k, v.as_str()))
                .collect::<Vec<_>>(),
        ))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["status"],
        "delivered"
    );
    assert_eq!(
        telegram.sent.lock().unwrap().as_slice(),
        [("42".to_owned(), "Alert: disk full".to_owned())]
    );
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    platform.disconnect().await.unwrap();
}

#[tokio::test]
async fn mcp_event_control_and_dynamic_routes() {
    let dir = tempfile::tempdir().unwrap();
    let route_name = "mcp-feed";
    std::fs::write(
        dir.path().join(DYNAMIC_ROUTES_FILENAME),
        json!({
            route_name: {
                "secret": "whsec_test",
                "prompt": "Event {eventId}: {data.feed_id}",
                "mcp_event": {"server": "ambush", "name": "feed.created"}
            }
        })
        .to_string(),
    )
    .unwrap();
    let platform = WebhookPlatform::new(webhook_config(
        json!({}),
        json!({"profile_root": dir.path()}),
    ))
    .unwrap();
    let inner = Arc::clone(&platform.inner);
    let post = |payload: Value| {
        let inner = Arc::clone(&inner);
        let route_name = route_name.to_owned();
        async move {
            let body = payload.to_string();
            let mut headers = HeaderMap::new();
            headers.insert("X-Request-ID", "del-1".parse().unwrap());
            let response =
                handle_webhook(inner, None, route_name, headers, Bytes::from(body)).await;
            (response.status(), response_body(response).await)
        }
    };
    // Wait: signature needed unless route has secret; dynamic route requires signature. Use whsec_ svix.
    // Simpler: direct signed helper via replacing secret with INSECURE_NO_AUTH is rejected non-loopback default host;
    // config host is 127.0.0.1 so loopback allows INSECURE_NO_AUTH dynamic.
    std::fs::write(
        dir.path().join(DYNAMIC_ROUTES_FILENAME),
        json!({
            route_name: {
                "secret": INSECURE_NO_AUTH,
                "prompt": "Event {eventId}: {data.feed_id}",
                "mcp_event": {"server": "ambush", "name": "feed.created"}
            }
        })
        .to_string(),
    )
    .unwrap();
    let (status, body) = post(json!({"type": "verification", "challenge": "nonce-1"})).await;
    assert_eq!(status, 200);
    assert_eq!(body["challenge"], "nonce-1");
    let (status, body) = post(json!({"type": "gap", "cursor": "c-9"})).await;
    assert_eq!(status, 200);
    assert_eq!(body["status"], "gap");
    let state: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join(MCP_STATE_FILENAME)).unwrap(),
    )
    .unwrap();
    assert_eq!(state[route_name]["cursor"], "c-9");
    let (status, body) = post(json!({"eventId": "e-1", "data": {"feed_id": "f-1"}})).await;
    // No inbound listener in this unit test -> admission 503, but prompt renders and control paths work.
    assert_eq!(status, 503, "{body}");
    assert_eq!(body["error"], "Admission unavailable; retry this delivery");
    let (status, body) =
        post(json!({"type": "terminated", "error": {"code": -1, "message": "bye"}})).await;
    assert_eq!(status, 200);
    assert_eq!(body["status"], "terminated");
    let routes: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join(DYNAMIC_ROUTES_FILENAME)).unwrap(),
    )
    .unwrap();
    assert!(routes.get(route_name).is_none());
}

async fn response_body(response: Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

#[test]
fn outbound_config_parsing_and_matcher() {
    let config = json!({"hooks": {"outbound": [
        {"url": "https://example.com/hook", "events": ["on_session_end", "bogus"], "name": "ci", "timeout": 999, "secret_env": "MY_SECRET"},
        {"url": "http://127.0.0.1/x", "events": ["post_tool_call"], "matcher": "terminal|delegate_task", "timeout": 0},
        {"url": "ftp://bad", "events": ["on_session_end"]},
        {"url": "https://example.com/empty", "events": []},
        {"url": "https://example.com/matcher", "events": ["on_session_end"], "matcher": "terminal"}
    ]}});
    let env = |name: &str| (name == "MY_SECRET").then(|| "s3cret".to_owned());
    let targets = iter_configured_targets(&config, &env);
    assert_eq!(targets.len(), 3);
    assert_eq!(targets[0].events, vec!["on_session_end"]);
    assert_eq!(targets[0].timeout, 60);
    assert_eq!(targets[0].secret.as_deref(), Some("s3cret"));
    assert_eq!(targets[1].timeout, 1);
    assert!(targets[1].matches_tool(Some("terminal")));
    assert!(!targets[1].matches_tool(Some("terminal_extra")));
    assert!(targets[2].matcher.is_none());
    let invalid = json!({"hooks": {"outbound": [
        {"url": "https://example.com", "events": ["post_tool_call"], "matcher": "terminal("}
    ]}});
    let targets = iter_configured_targets(&invalid, &|_| None);
    assert!(targets[0].matches_tool(Some("terminal(")));
    assert!(!targets[0].matches_tool(Some("terminal")));
}

#[derive(Default)]
#[allow(clippy::type_complexity)]
struct OutboundCapture {
    calls: Mutex<Vec<(String, Vec<(String, String)>, Vec<u8>)>>,
    statuses: Mutex<std::collections::VecDeque<u16>>,
}

async fn outbound_server(
    State(capture): State<Arc<OutboundCapture>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let header_map: Vec<(String, String)> = headers
        .iter()
        .filter_map(|(name, value)| {
            Some((name.as_str().to_owned(), value.to_str().ok()?.to_owned()))
        })
        .collect();
    capture
        .calls
        .lock()
        .unwrap()
        .push(("POST".to_owned(), header_map, body.to_vec()));
    let status = capture.statuses.lock().unwrap().pop_front().unwrap_or(200);
    let mut response = StatusCode::from_u16(status).unwrap().into_response();
    if (300..400).contains(&status) {
        response
            .headers_mut()
            .insert("location", "/elsewhere".parse().unwrap());
    }
    response
}

async fn start_outbound_server() -> (Arc<OutboundCapture>, String) {
    let capture = Arc::new(OutboundCapture::default());
    let app = AxumRouter::new()
        .fallback(any(outbound_server))
        .with_state(capture.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (capture, format!("http://{addr}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbound_webhooks_sign_payload_and_retry_rules() {
    let (capture, base) = start_outbound_server().await;
    let config = json!({"hooks": {"outbound": [
        {"url": format!("{base}/hook"), "events": ["post_tool_call", "on_session_end"], "name": "audit", "secret": "s3cret"},
        {"url": format!("{base}/filtered"), "events": ["post_tool_call"], "matcher": "terminal"}
    ]}});
    let targets = iter_configured_targets(&config, &|_| None);
    let dispatcher = OutboundWebhookDispatcher::new(targets, "default", false);
    let mut kwargs = Map::new();
    kwargs.insert(
        "tool_name".to_owned(),
        Value::String("web_search".to_owned()),
    );
    kwargs.insert("args".to_owned(), json!({"query": "x"}));
    kwargs.insert("session_id".to_owned(), Value::String("sess-1".to_owned()));
    kwargs.insert("status".to_owned(), Value::String("ok".to_owned()));
    // enqueue + flush worker path.
    assert_eq!(dispatcher.enqueue_event("post_tool_call", &kwargs), 1);
    dispatcher.flush().await;
    let calls = capture.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    let (_, headers, body) = &calls[0];
    let find = |name: &str| {
        headers
            .iter()
            .find(|(header, _)| header.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    };
    assert_eq!(find("X-Hermes-Event").as_deref(), Some("post_tool_call"));
    assert!(find("X-Hermes-Delivery").is_some());
    let payload: Value = serde_json::from_slice(body).unwrap();
    assert_eq!(payload["hook_event_name"], "post_tool_call");
    assert_eq!(payload["profile"], "default");
    assert_eq!(payload["tool_name"], "web_search");
    assert_eq!(payload["tool_input"], json!({"query": "x"}));
    assert_eq!(payload["session_id"], "sess-1");
    assert_eq!(payload["extra"]["status"], "ok");
    let expected = format!("sha256={}", hex(&hmac_sha256(b"s3cret", body)));
    assert_eq!(
        find("X-Hermes-Signature-256").as_deref(),
        Some(expected.as_str())
    );

    // 4xx is final; 5xx retries once; 3xx is not followed.
    capture.calls.lock().unwrap().clear();
    capture.statuses.lock().unwrap().push_back(400);
    let outcomes = dispatcher.dispatch_now("on_session_end", &Map::new()).await;
    assert_eq!(outcomes.len(), 1);
    assert!(!outcomes[0].success);
    assert_eq!(outcomes[0].attempts, 1);
    capture.statuses.lock().unwrap().push_back(500);
    capture.statuses.lock().unwrap().push_back(200);
    let outcomes = tokio::time::timeout(
        Duration::from_secs(5),
        dispatcher.dispatch_now("on_session_end", &Map::new()),
    )
    .await
    .unwrap();
    assert!(outcomes[0].success, "{:?}", outcomes[0]);
    assert_eq!(outcomes[0].attempts, 2);
    capture.statuses.lock().unwrap().push_back(302);
    let outcomes = tokio::time::timeout(
        Duration::from_secs(5),
        dispatcher.dispatch_now("on_session_end", &Map::new()),
    )
    .await
    .unwrap();
    assert!(!outcomes[0].success);
    assert_eq!(outcomes[0].attempts, 1);
    assert_eq!(outcomes[0].status, Some(302));

    // Safe mode skips all deliveries.
    let safe = OutboundWebhookDispatcher::new(
        iter_configured_targets(&config, &|_| None),
        "default",
        true,
    );
    assert!(
        safe.dispatch_now("on_session_end", &Map::new())
            .await
            .is_empty()
    );
}

#[test]
fn route_profile_matching_and_validation() {
    let route = json!({"secret": "s", "profile": "alpha", "deliver": "log"});
    assert!(route_matches_profile(&route, Some("alpha")));
    assert!(!route_matches_profile(&route, None));
    assert!(!route_matches_profile(
        &json!({"secret": "s", "profile": ""}),
        None
    ));
    assert!(route_matches_profile(&json!({"secret": "s"}), None));
    assert!(validate_route("r", &json!({"secret": "s"}), "", "0.0.0.0").is_ok());
    assert!(validate_route("r", &json!({"secret": "   "}), "", "0.0.0.0").is_err());
    assert!(validate_route("r", &json!({"secret": INSECURE_NO_AUTH}), "", "0.0.0.0").is_err());
    assert!(validate_route("r", &json!({"secret": INSECURE_NO_AUTH}), "", "127.0.0.1").is_ok());
    assert!(
        validate_route(
            "r",
            &json!({"secret": "s", "signature": "bogus"}),
            "",
            "127.0.0.1"
        )
        .is_err()
    );
    assert!(
        validate_route(
            "r",
            &json!({"secret": "s", "deliver_only": true, "deliver": "log"}),
            "",
            "127.0.0.1"
        )
        .is_err()
    );
    assert!(
        validate_route(
            "r",
            &json!({"secret": "s", "deliver": "nope"}),
            "",
            "127.0.0.1"
        )
        .is_err()
    );
}

#[allow(dead_code)]
fn _assert_request_type(_: crate::router::TurnRequest) {}

#[test]
fn route_skills_inject_profile_skill_content_and_fall_back() {
    let dir = tempfile::tempdir().unwrap();
    let skill_dir = dir.path().join("skills/demo");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(dir.path().join("config.yaml"), "{}\n").unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo\ndescription: Demo webhook skill\n---\n# Demo\nFollow these steps carefully.\n",
    )
    .unwrap();
    let route = json!({"skills": ["missing", "demo"]});
    let rendered =
        crate::webhook::filters::apply_route_skills(Some(dir.path()), "Handle disk full", &route);
    assert!(
        rendered.contains("The user has invoked the \"demo\" skill"),
        "{rendered}"
    );
    assert!(rendered.contains("Follow these steps carefully."));
    assert!(rendered.ends_with("User instruction: Handle disk full"));
    let fallback = crate::webhook::filters::apply_route_skills(
        Some(dir.path()),
        "Raw prompt",
        &json!({"skills": ["missing"]}),
    );
    assert_eq!(fallback, "Raw prompt");
    let no_profile = crate::webhook::filters::apply_route_skills(None, "Raw prompt", &route);
    assert_eq!(no_profile, "Raw prompt");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliver_only_falls_back_to_profile_home_channel() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.yaml"),
        "platforms:\n  telegram:\n    home_channel:\n      chat_id: '42'\n",
    )
    .unwrap();
    let routes = json!({
        "notify": {
            "secret": "sec",
            "prompt": "Alert: {message}",
            "deliver": "telegram",
            "deliver_only": true
        }
    });
    let platform = Arc::new(
        WebhookPlatform::new(webhook_config(
            routes,
            json!({"profile_root": dir.path().to_string_lossy()}),
        ))
        .unwrap(),
    );
    let messenger = Arc::new(GatewayMessenger::new());
    let telegram = Arc::new(RecordingPlatform {
        id: PlatformId::new("telegram"),
        sent: Mutex::default(),
    });
    messenger.register(telegram.clone());
    platform.attach_messenger(messenger);
    assert!(platform.connect().await.unwrap());
    let (inbound_tx, _inbound_rx) = tokio::sync::mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let server = tokio::spawn({
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        async move {
            let _ = platform.listen(inbound_tx, shutdown).await;
        }
    });
    let addr = wait_bound(&platform).await;
    let body = json!({"message": "disk full"}).to_string();
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/webhooks/notify"))
        .headers(headers_with(
            &v2_headers("sec", body.as_bytes())
                .iter()
                .map(|(k, v)| (*k, v.as_str()))
                .collect::<Vec<_>>(),
        ))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["status"],
        "delivered"
    );
    assert_eq!(
        telegram.sent.lock().unwrap().as_slice(),
        [("42".to_owned(), "Alert: disk full".to_owned())]
    );
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
    platform.disconnect().await.unwrap();
}
