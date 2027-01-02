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

async fn start_router_with_runner(
    platform: Arc<WebhookPlatform>,
    runner: Arc<dyn TurnRunner>,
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

async fn start_router(
    platform: Arc<WebhookPlatform>,
    runner: Arc<CollectRunner>,
) -> (SocketAddr, tokio::task::JoinHandle<()>, CancellationToken) {
    let runner: Arc<dyn TurnRunner> = runner;
    start_router_with_runner(platform, runner).await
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
    for _ in 0..1000 {
        let ready = {
            let prompts = runner.prompts.lock().unwrap();
            prompts
                .iter()
                .any(|prompt| prompt.contains("Deploy {service}: orphan"))
                && prompts.len() >= 2
        };
        if ready {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let prompts = runner.prompts.lock().unwrap().clone();
    assert_eq!(prompts.len(), 2, "{prompts:?}");
    assert!(
        prompts
            .iter()
            .any(|prompt| prompt.contains("Deploy {service}: orphan")),
        "{prompts:?}"
    );
    let coalesced = prompts
        .iter()
        .find(|prompt| prompt.contains("Deploy api: finished"))
        .unwrap_or_else(|| panic!("missing coalesced prompt: {prompts:?}"));
    assert!(coalesced.contains("3 webhook events"));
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
async fn route_script_transforms_payload_and_vetoes_in_loopback_pipeline() {
    let directory = tempfile::tempdir().unwrap();
    let scripts = directory.path().join("scripts");
    std::fs::create_dir_all(&scripts).unwrap();
    std::fs::write(
        scripts.join("upper.sh"),
        "python3 -c 'import json,sys; p=json.load(sys.stdin); p[\"title\"]=p[\"title\"].upper(); print(json.dumps(p))'\n",
    )
    .unwrap();
    std::fs::write(scripts.join("veto.sh"), "exit 4\n").unwrap();
    let routes = json!({
        "transform": {
            "secret": "sec",
            "script": "upper.sh",
            "prompt": "Title: {title}"
        },
        "veto": {
            "secret": "sec",
            "script": "veto.sh",
            "prompt": "Never {title}"
        }
    });
    let platform = Arc::new(
        WebhookPlatform::new(webhook_config(
            routes,
            json!({"profile_root": directory.path().to_string_lossy()}),
        ))
        .unwrap(),
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    struct ChannelRunner {
        tx: tokio::sync::mpsc::UnboundedSender<String>,
    }
    #[async_trait]
    impl TurnRunner for ChannelRunner {
        async fn run(&self, request: crate::router::TurnRequest) -> anyhow::Result<String> {
            let _ = self.tx.send(request.text);
            Ok("done".to_owned())
        }
    }
    let runner: Arc<dyn TurnRunner> = Arc::new(ChannelRunner { tx });
    let (addr, task, shutdown) = start_router_with_runner(platform.clone(), runner).await;
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/webhooks/transform");
    let body = br#"{"title":"hello"}"#;
    let response = client
        .post(&url)
        .headers(headers_with(
            &v2_headers("sec", body)
                .iter()
                .map(|(k, v)| (*k, v.as_str()))
                .collect::<Vec<_>>(),
        ))
        .header("X-Request-ID", "script-1")
        .body(body.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let prompt = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(prompt, "Title: HELLO");

    let veto_body = br#"{"title":"ignored"}"#;
    let response = client
        .post(format!("http://{addr}/webhooks/veto"))
        .headers(headers_with(
            &v2_headers("sec", veto_body)
                .iter()
                .map(|(k, v)| (*k, v.as_str()))
                .collect::<Vec<_>>(),
        ))
        .header("X-Request-ID", "script-2")
        .body(veto_body.to_vec())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let payload = response.json::<Value>().await.unwrap();
    assert_eq!(payload["status"], "ignored");
    assert_eq!(payload["reason"], "script");
    assert!(rx.try_recv().is_err());

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    platform.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cron_trigger_route_returns_202_and_hands_off_context() {
    let routes = json!({
        "pr-feedback": {
            "secret": INSECURE_NO_AUTH,
            "cron_job": "review-sweeper",
            "prompt": "PR #{number}: {review.body}"
        }
    });
    let platform = Arc::new(WebhookPlatform::new(webhook_config(routes, json!({}))).unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<CronTriggerRequest>();
    let trigger_tx = tx.clone();
    platform.set_cron_trigger(Arc::new(move |request| {
        let tx = trigger_tx.clone();
        Box::pin(async move {
            let _ = tx.send(request);
            Ok(CronTriggerOutcome::Queued)
        })
    }));
    let (addr, task, shutdown) = start_router(
        platform.clone(),
        Arc::new(CollectRunner {
            prompts: Mutex::default(),
        }),
    )
    .await;
    let body = json!({"number": 7, "review": {"body": "needs tests"}});
    let bytes = body.to_string().into_bytes();
    let response = reqwest::Client::new()
        .post(format!("http://{addr}/webhooks/pr-feedback"))
        .header("X-GitHub-Event", "pull_request_review")
        .header("X-GitHub-Delivery", "delivery-cron-1")
        .body(bytes)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    let payload = response.json::<Value>().await.unwrap();
    assert_eq!(payload["status"], "accepted");
    assert_eq!(payload["cron_job"], "review-sweeper");
    assert_eq!(payload["event"], "pull_request_review");
    assert_eq!(payload["delivery_id"], "delivery-cron-1");
    let request = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request.job_ref, "review-sweeper");
    assert_eq!(request.event_type, "pull_request_review");
    assert_eq!(request.route_name, "pr-feedback");
    assert!(request.prompt.contains("PR #7: needs tests"));
    assert!(request.event_context.contains("PR #7: needs tests"));
    assert!(request.event_context.contains("pull_request_review"));
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    platform.disconnect().await.unwrap();
    drop(tx);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn github_comment_delivery_validates_and_uses_routed_profile_token() {
    let directory = tempfile::tempdir().unwrap();
    let sec = directory.path().join("profiles/sec");
    std::fs::create_dir_all(&sec).unwrap();
    std::fs::write(sec.join(".env"), "GH_TOKEN=sec-token\n").unwrap();
    let routes = json!({
        "pr": {
            "secret": INSECURE_NO_AUTH,
            "profile": "sec",
            "deliver": "github_comment",
            "deliver_only": true,
            "prompt": "Comment: {text}",
            "deliver_extra": {"repo": "{repo}", "pr_number": "{number}"}
        }
    });
    let platform = WebhookPlatform::new(webhook_config(
        routes,
        json!({"profile_root": directory.path().to_string_lossy()}),
    ))
    .unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<GhCommentRequest>();
    let runner_tx = tx.clone();
    platform.set_gh_runner(Arc::new(move |request| {
        let tx = runner_tx.clone();
        Box::pin(async move {
            let _ = tx.send(request);
            SendResult::ok(None)
        })
    }));
    let inner = Arc::clone(&platform.inner);
    let body =
        Bytes::from(json!({"text": "looks good", "repo": "owned/repo", "number": 7}).to_string());
    let mut headers = HeaderMap::new();
    headers.insert("X-Request-ID", "gh-1".parse().unwrap());
    let response = handle_webhook(
        inner.clone(),
        Some("sec".into()),
        "pr".into(),
        headers,
        body,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let payload = response_body(response).await;
    assert_eq!(payload["status"], "delivered");
    assert_eq!(payload["target"], "github_comment");
    let request = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(request.repo, "owned/repo");
    assert_eq!(request.pr_number, 7);
    assert_eq!(request.body, "Comment: looks good");
    assert!(request.strip_inherited_github_tokens);
    assert_eq!(
        request.github_env.get("GH_TOKEN").map(String::as_str),
        Some("sec-token")
    );

    // Invalid repo/pr_number fail before the runner with a generic 502.
    let mut headers = HeaderMap::new();
    headers.insert("X-Request-ID", "gh-bad".parse().unwrap());
    let bad_body =
        Bytes::from(json!({"text": "x", "repo": "not a repo!", "number": 7}).to_string());
    let response = handle_webhook(inner, Some("sec".into()), "pr".into(), headers, bad_body).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let payload = response_body(response).await;
    assert!(payload.get("error").is_some());
    assert!(rx.try_recv().is_err());
    drop(tx);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn deliver_only_mirrors_into_routed_profile_session() {
    let directory = tempfile::tempdir().unwrap();
    let base = directory.path();
    let work = base.join("profiles/work");
    std::fs::create_dir_all(&work).unwrap();
    hermes_sqlite::create_session_api(
        &work,
        hermes_sqlite::NewSession {
            id: Some("dm-work".into()),
            source: "telegram".into(),
            ..Default::default()
        },
    )
    .unwrap();
    hermes_sqlite::record_gateway_session_identity(
        &work,
        "dm-work",
        &hermes_sqlite::GatewaySessionIdentity {
            session_key: "agent:work:telegram:dm:42".into(),
            platform: "telegram".into(),
            chat_id: "42".into(),
            chat_type: "dm".into(),
            thread_id: None,
            user_id: Some("42".into()),
            profile: Some("work".into()),
        },
    )
    .unwrap();
    let routes = json!({
        "notify": {
            "secret": INSECURE_NO_AUTH,
            "profile": "work",
            "deliver": "telegram",
            "deliver_only": true,
            "mirror_to_session": true,
            "prompt": "Alert: {message}",
            "deliver_extra": {"chat_id": "42"}
        },
        "plain": {
            "secret": INSECURE_NO_AUTH,
            "profile": "work",
            "deliver": "telegram",
            "deliver_only": true,
            "prompt": "Plain: {message}",
            "deliver_extra": {"chat_id": "42"}
        }
    });
    let platform = WebhookPlatform::new(webhook_config(
        routes,
        json!({"profile_root": base.to_string_lossy()}),
    ))
    .unwrap();
    let messenger = Arc::new(GatewayMessenger::new());
    let telegram = Arc::new(RecordingPlatform {
        id: PlatformId::new("telegram"),
        sent: Mutex::default(),
    });
    messenger.register(telegram.clone());
    platform.attach_messenger(messenger);
    let inner = Arc::clone(&platform.inner);
    for (route, message) in [("notify", "disk full"), ("plain", "ignored")] {
        let body = Bytes::from(json!({"message": message}).to_string());
        let mut headers = HeaderMap::new();
        headers.insert("X-Request-ID", route.parse().unwrap());
        let response = handle_webhook(
            inner.clone(),
            Some("work".into()),
            route.into(),
            headers,
            body,
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK, "{route}");
    }
    let rows = hermes_sqlite::session_mirror_messages(&work, "dm-work");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["role"], "user");
    assert_eq!(
        rows[0]["content"],
        "[Webhook delivery: notify]\nAlert: disk full"
    );
    assert!(!base.join("sessions.sqlite3").exists());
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
async fn deliver_only_short_circuits_dead_targets() {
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
    let registry = Arc::new(crate::dead_targets::DeadTargetRegistry::in_memory());
    assert!(registry.mark_dead("telegram", Some("42"), "forbidden: blocked"));
    let messenger = Arc::new(GatewayMessenger::new().with_dead_targets(registry));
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
    assert_ne!(response.status(), 200);
    assert!(telegram.sent.lock().unwrap().is_empty());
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

#[tokio::test]
async fn mcp_event_unknown_and_non_string_control_envelopes_are_ignored_without_run() {
    let dir = tempfile::tempdir().unwrap();
    let route_name = "mcp-feed";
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
            let mut headers = HeaderMap::new();
            headers.insert("X-Request-ID", "ctl-1".parse().unwrap());
            let response = handle_webhook(
                inner,
                None,
                route_name,
                headers,
                Bytes::from(payload.to_string()),
            )
            .await;
            (response.status(), response_body(response).await)
        }
    };

    let (status, body) = post(json!({"type": "paused", "reason": "maintenance"})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({"status": "ignored", "type": "paused"}));

    // A top-level `type` is always a control envelope, even when its value is not a string: it is
    // acknowledged with `type: null` and never starts an agent run (inbound admission is 503 here).
    let (status, body) = post(json!({"type": {"not": "a string"}})).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body, json!({"status": "ignored", "type": null}));

    let (status, _) = post(json!({"type": "verification", "challenge": "x".repeat(513)})).await;
    assert_eq!(status, 400);
    let routes: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join(DYNAMIC_ROUTES_FILENAME)).unwrap(),
    )
    .unwrap();
    assert!(routes.get(route_name).is_some());
}

#[tokio::test]
async fn mcp_event_terminated_delivers_bounded_notice_and_drops_route() {
    let dir = tempfile::tempdir().unwrap();
    let route_name = "mcp-feed";
    std::fs::write(
        dir.path().join(DYNAMIC_ROUTES_FILENAME),
        json!({
            route_name: {
                "secret": INSECURE_NO_AUTH,
                "deliver": "telegram",
                "deliver_extra": {"chat_id": "42"},
                "prompt": "Event {eventId}: {data.feed_id}",
                "mcp_event": {"server": "ambush", "name": "feed.created"}
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join(MCP_STATE_FILENAME),
        json!({route_name: {"cursor": "c-1"}}).to_string(),
    )
    .unwrap();
    let platform = WebhookPlatform::new(webhook_config(
        json!({}),
        json!({"profile_root": dir.path()}),
    ))
    .unwrap();
    let messenger = Arc::new(GatewayMessenger::new());
    let telegram = Arc::new(RecordingPlatform {
        id: PlatformId::new("telegram"),
        sent: Mutex::default(),
    });
    messenger.register(telegram.clone());
    platform.attach_messenger(messenger);
    let inner = Arc::clone(&platform.inner);
    let mut headers = HeaderMap::new();
    headers.insert("X-Request-ID", "term-1".parse().unwrap());
    let body = json!({
        "type": "terminated",
        "error": {"code": -32024, "message": "revoked token=secret-value"}
    })
    .to_string();
    let response = handle_webhook(
        inner,
        None,
        route_name.to_owned(),
        headers,
        Bytes::from(body),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_body(response).await,
        json!({"status": "terminated"})
    );
    let sent = telegram.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].0, "42");
    assert!(
        sent[0].1.starts_with(
            "MCP server 'ambush' ended the subscription to 'feed.created': revoked [REDACTED] (code -32024)."
        ),
        "{}",
        sent[0].1
    );
    assert!(sent[0].1.contains("Subscribe again"));
    drop(sent);
    let routes = std::fs::read_to_string(dir.path().join(DYNAMIC_ROUTES_FILENAME)).unwrap();
    assert!(!routes.contains(route_name), "{routes}");
    let state = std::fs::read_to_string(dir.path().join(MCP_STATE_FILENAME)).unwrap_or_default();
    assert!(!state.contains(route_name), "{state}");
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
fn gitlab_token_survives_unsigned_standard_webhook_metadata_and_filters_match_numeric() {
    let verbose = r#"{"ok":true}"#;
    let body = verbose.as_bytes();
    let timestamp = (now_epoch() as i64).to_string();
    let headers = headers_with(&[
        ("webhook-id", "gl_1"),
        ("webhook-timestamp", &timestamp),
        ("X-Gitlab-Token", "gl-secret"),
    ]);
    assert!(validate_signature(&headers, body, "gl-secret", None, "r"));
    assert!(validate_signature(
        &headers_with(&[
            ("webhook-id", "gl_1"),
            ("webhook-timestamp", &timestamp),
            ("X-Gitlab-Token", "gl-secret"),
        ]),
        body,
        "gl-secret",
        Some("gitlab"),
        "r"
    ));
    assert!(!validate_signature(
        &headers_with(&[
            ("webhook-id", "gl_1"),
            ("webhook-timestamp", &timestamp),
            ("X-Gitlab-Token", "gl-secret"),
        ]),
        body,
        "gl-secret",
        Some("generic"),
        "r"
    ));

    let filter_headers = HeaderMap::new();
    let payload = json!({"count": 7, "labels": {"bug": true}});
    let numeric = json!({"filters": [{"field": "count", "equals": 7.0}]});
    assert!(route_filters_match(
        &numeric,
        &payload,
        "push",
        &filter_headers,
        None
    ));
    let in_numeric = json!({"filters": [{"field": "count", "in": [7.0, 8.0]}]});
    assert!(route_filters_match(
        &in_numeric,
        &payload,
        "push",
        &filter_headers,
        None
    ));
    let dict_contains = json!({"filters": [{"field": "labels", "contains": "bug"}]});
    assert!(route_filters_match(
        &dict_contains,
        &payload,
        "push",
        &filter_headers,
        None
    ));
}

#[tokio::test]
async fn silence_markers_are_not_delivered_and_midsentence_mentions_are() {
    let platform =
        WebhookPlatform::new(webhook_config(json!({"r": {"secret": "s"}}), json!({}))).unwrap();
    let silent = platform
        .send("missing", "[SILENT]\n\nnothing new", None, None)
        .await;
    assert!(silent.success);
    let prose = platform
        .send("missing", "here is [SILENT] in prose", None, None)
        .await;
    assert!(!prose.success);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn durable_delivery_ledger_survives_new_platform_and_releases_on_failure() {
    let directory = tempfile::tempdir().unwrap();
    let routes = json!({
        "log": {
            "secret": INSECURE_NO_AUTH,
            "deliver": "log",
            "deliver_only": true,
            "prompt": "hello"
        }
    });
    let make = || {
        Arc::new(
            WebhookPlatform::new(webhook_config(
                routes.clone(),
                json!({"profile_root": directory.path().to_string_lossy()}),
            ))
            .unwrap(),
        )
    };
    let post = |platform: &WebhookPlatform| {
        let inner = Arc::clone(&platform.inner);
        async move {
            let mut headers = HeaderMap::new();
            headers.insert("X-Request-ID", "durable-1".parse().unwrap());
            let response = handle_webhook(
                inner,
                None,
                "log".into(),
                headers,
                Bytes::from_static(br#"{}"#),
            )
            .await;
            (response.status(), response_body(response).await)
        }
    };
    let first = make();
    let (status, body) = post(&first).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "delivered");

    // A fresh adapter over the same profile store still deduplicates the provider id.
    let second = make();
    let (status, body) = post(&second).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "duplicate");

    // Releasing the id (failed admission path) lets a retry process again.
    second
        .inner
        .release_delivery_id_for("default|log|durable-1", None);
    let third = make();
    let (status, body) = post(&third).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "delivered");
}

#[test]
fn dynamic_route_target_validation_rejects_non_string_deliver() {
    assert!(dispatchable_target(&json!({})));
    assert!(dispatchable_target(&json!({"deliver": "telegram"})));
    assert!(!dispatchable_target(&json!({"deliver": 123})));
    assert!(!dispatchable_target(&json!({"deliver": null})));
    assert!(!dispatchable_target(&json!({"deliver": "telegram/all"})));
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

#[tokio::test]
async fn dynamic_subscription_stat_cache_reload_keeps_last_good_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(DYNAMIC_ROUTES_FILENAME);
    let route = |name: &str| {
        json!({
            name: {
                "secret": INSECURE_NO_AUTH,
                "mcp_event": {"server": "s", "name": "evt"},
                "prompt": "test {data}"
            }
        })
        .to_string()
    };
    std::fs::write(&path, route("first")).unwrap();
    let platform = WebhookPlatform::new(webhook_config(
        json!({}),
        json!({"profile_root": dir.path()}),
    ))
    .unwrap();
    let inner = Arc::clone(&platform.inner);
    let post = |route_name: &'static str, challenge: &'static str| {
        let inner = Arc::clone(&inner);
        async move {
            let mut headers = HeaderMap::new();
            headers.insert("X-Request-ID", challenge.parse().unwrap());
            let body =
                Bytes::from(json!({"type": "verification", "challenge": challenge}).to_string());
            let response = handle_webhook(inner, None, route_name.to_owned(), headers, body).await;
            (response.status(), response_body(response).await)
        }
    };
    assert_eq!(post("first", "c1").await.0, StatusCode::OK);

    // Malformed replacement keeps the last good snapshot.
    std::fs::write(&path, "{not json").unwrap();
    let (status, body) = post("second", "c2").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(post("first", "c3").await.0, StatusCode::OK);

    // Atomic replacement (different inode/length) reloads the new route.
    std::fs::write(&path, route("second-route")).unwrap();
    assert_eq!(post("second-route", "c4").await.0, StatusCode::OK);
    assert_eq!(post("first", "c5").await.0, StatusCode::NOT_FOUND);

    // Removing the file clears dynamic routes.
    std::fs::remove_file(&path).unwrap();
    assert_eq!(post("second-route", "c6").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn mcp_cursor_store_preserves_grant_and_terminated_removes_atomically() {
    let dir = tempfile::tempdir().unwrap();
    let route_name = "mcp-feed";
    std::fs::write(
        dir.path().join(DYNAMIC_ROUTES_FILENAME),
        json!({
            route_name: {
                "secret": INSECURE_NO_AUTH,
                "mcp_event": {"server": "ambush", "name": "feed.created"},
                "prompt": "Event {eventId}: {data}"
            }
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(
        dir.path().join(MCP_STATE_FILENAME),
        json!({
            route_name: {
                "subscription_id": "sub_123",
                "refresh_before": "2030-01-01T00:00:00Z",
                "granted_at": 100.0,
                "url": "https://example.test/webhooks/mcp-feed"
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
        async move {
            let mut headers = HeaderMap::new();
            headers.insert("X-Request-ID", "del-mcp".parse().unwrap());
            let response = handle_webhook(
                inner,
                None,
                route_name.to_owned(),
                headers,
                Bytes::from(payload.to_string()),
            )
            .await;
            (response.status(), response_body(response).await)
        }
    };
    assert_eq!(
        post(json!({"type": "gap", "cursor": "c-42"})).await.0,
        StatusCode::OK
    );
    let state: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join(MCP_STATE_FILENAME)).unwrap(),
    )
    .unwrap();
    assert_eq!(state[route_name]["cursor"], "c-42");
    assert_eq!(state[route_name]["subscription_id"], "sub_123");
    assert_eq!(state[route_name]["refresh_before"], "2030-01-01T00:00:00Z");
    assert_eq!(
        state[route_name]["url"],
        "https://example.test/webhooks/mcp-feed"
    );
    assert_eq!(post(json!({"type": "terminated"})).await.0, StatusCode::OK);
    let routes_after =
        std::fs::read_to_string(dir.path().join(DYNAMIC_ROUTES_FILENAME)).unwrap_or_default();
    assert!(!routes_after.contains(route_name));
    let state: Value = serde_json::from_str(
        &std::fs::read_to_string(dir.path().join(MCP_STATE_FILENAME)).unwrap(),
    )
    .unwrap();
    assert!(state.get(route_name).is_none());
}

#[tokio::test]
async fn durable_rate_limit_and_receipts_survive_platform_recreation() {
    let dir = tempfile::tempdir().unwrap();
    let routes = json!({
        "hook": {"secret": INSECURE_NO_AUTH, "prompt": "hi"}
    });
    let mut config = webhook_config(routes.clone(), json!({"profile_root": dir.path()}));
    config.rate_limit = 1;
    let first = WebhookPlatform::new(config.clone()).unwrap();
    let post = |platform: &WebhookPlatform| {
        let inner = Arc::clone(&platform.inner);
        async move {
            let mut headers = HeaderMap::new();
            headers.insert("X-Request-ID", "rate-delivery".parse().unwrap());
            let response = handle_webhook(
                inner,
                None,
                "hook".to_owned(),
                headers,
                Bytes::from_static(br#"{"n":1}"#),
            )
            .await;
            (response.status(), response_body(response).await)
        }
    };
    // No inbound listener: admission fails, but the rate hit and receipt are durable.
    let (status, body) = post(&first).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    let ledger = hermes_sqlite::SqliteWebhookLedger::open(dir.path());
    assert_eq!(ledger.rate_count("hook", now_epoch(), 60.0).unwrap(), 1);
    let receipt = ledger
        .receipt("default|hook|rate-delivery")
        .unwrap()
        .expect("admission receipt");
    assert_eq!(receipt.status, "admission_failed");
    let second = WebhookPlatform::new(config).unwrap();
    let (status, _) = post(&second).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn persisted_coalesced_group_dispatches_on_listener_restore() {
    let dir = tempfile::tempdir().unwrap();
    let routes = json!({
        "deploy": {
            "secret": INSECURE_NO_AUTH,
            "prompt": "Deploy {service}",
            "coalesce": {"key": "service", "window_seconds": 30, "max_wait_seconds": 300}
        }
    });
    let platform = Arc::new(
        WebhookPlatform::new(webhook_config(
            routes.clone(),
            json!({"profile_root": dir.path()}),
        ))
        .unwrap(),
    );
    let event = SettledEvent {
        route_name: "deploy".to_owned(),
        event_type: "push".to_owned(),
        profile: None,
        route_config: routes["deploy"].clone(),
        payload: json!({"service": "api"}),
        prompt: "Deploy api".to_owned(),
        delivery_id: "persisted-1".to_owned(),
        first_at: now_epoch() - 60.0,
        count: 1,
        superseded: Vec::new(),
    };
    let ledger = hermes_sqlite::SqliteWebhookLedger::open(dir.path());
    ledger
        .save_coalesce(
            "deploy|api",
            &serde_json::to_string(&event).unwrap(),
            now_epoch() - 1.0,
            now_epoch() - 60.0,
        )
        .unwrap();
    let runner = Arc::new(CollectRunner {
        prompts: Mutex::default(),
    });
    let (addr, task, shutdown) = start_router(platform.clone(), runner.clone()).await;
    let _ = addr;
    for _ in 0..600 {
        if !runner.prompts.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(runner.prompts.lock().unwrap().as_slice(), ["Deploy api"]);
    assert!(ledger.load_coalesce().unwrap().is_empty());
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    platform.disconnect().await.unwrap();
}

#[tokio::test]
async fn bare_webhook_profile_route_uses_routed_profile_and_durable_admission_claim() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    std::fs::write(
        base.join("config.yaml"),
        "gateway:\n  profile_routes:\n    - platform: webhook\n      profile: ops\n      user_id: webhook:deploy\n",
    )
    .unwrap();
    let routes = json!({
        "deploy": {"secret": INSECURE_NO_AUTH, "prompt": "Deploy {service}"}
    });
    let platform = WebhookPlatform::new(webhook_config(
        routes.clone(),
        json!({"profile_root": base.to_string_lossy()}),
    ))
    .unwrap();
    let inner = Arc::clone(&platform.inner);
    let mut headers = HeaderMap::new();
    headers.insert("X-Request-ID", "routed-1".parse().unwrap());
    let response = handle_webhook(
        inner.clone(),
        None,
        "deploy".into(),
        headers,
        Bytes::from_static(br#"{"service":"api"}"#),
    )
    .await;
    // No inbound channel: the routed admission fails closed, and the receipt lives in the
    // routed profile's ledger (not the base profile's).
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let routed_ledger = hermes_sqlite::SqliteWebhookLedger::open(base.join("profiles/ops"));
    let receipt = routed_ledger
        .receipt("ops|deploy|routed-1")
        .unwrap()
        .expect("routed admission receipt");
    assert_eq!(receipt.status, "admission_failed");
    assert_eq!(receipt.profile.as_deref(), Some("ops"));
    let base_ledger = hermes_sqlite::SqliteWebhookLedger::open(base);
    assert!(
        base_ledger
            .receipt("default|deploy|routed-1")
            .unwrap()
            .is_none()
    );

    // A durable admission claim in the routed ledger answers duplicate before admission, even
    // when the in-memory seen map is empty (recreated adapter/process).
    assert_eq!(
        routed_ledger
            .claim_admission(
                "ops|deploy|dup-1",
                "deploy",
                Some("ops"),
                "dup-1",
                now_epoch(),
                3600.0
            )
            .unwrap(),
        hermes_sqlite::WebhookAdmissionClaim::Claimed
    );
    let recreated = WebhookPlatform::new(webhook_config(
        routes,
        json!({"profile_root": base.to_string_lossy()}),
    ))
    .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert("X-Request-ID", "dup-1".parse().unwrap());
    let response = handle_webhook(
        Arc::clone(&recreated.inner),
        None,
        "deploy".into(),
        headers,
        Bytes::from_static(br#"{"service":"api"}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_body(response).await;
    assert_eq!(body["status"], "duplicate");
}

#[tokio::test]
async fn parked_profile_routes_refuse_retryably_before_recording_deliveries() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    std::fs::write(
        base.join("config.yaml"),
        "gateway:\n  profile_routes:\n    - platform: webhook\n      profile: ops\n      user_id: webhook:deploy\n",
    )
    .unwrap();
    let ops = base.join("profiles").join("ops");
    std::fs::create_dir_all(&ops).unwrap();
    std::fs::write(ops.join("gateway.parked"), "").unwrap();
    let routes = json!({
        "deploy": {"secret": INSECURE_NO_AUTH, "prompt": "Deploy {service}"},
        "explicit": {"secret": INSECURE_NO_AUTH, "profile": "ops", "prompt": "Explicit {service}"}
    });
    let platform = WebhookPlatform::new(webhook_config(
        routes.clone(),
        json!({"profile_root": base.to_string_lossy()}),
    ))
    .unwrap();
    let inner = Arc::clone(&platform.inner);
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    *inner.inbound.lock().unwrap() = Some(tx);

    // Bare route resolved through profile_routes to the parked profile answers retryable 503.
    let mut headers = HeaderMap::new();
    headers.insert("X-Request-ID", "parked-1".parse().unwrap());
    let response = handle_webhook(
        inner.clone(),
        None,
        "deploy".into(),
        headers.clone(),
        Bytes::from_static(br#"{"service":"api"}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "30");
    let body = response_body(response).await;
    assert_eq!(
        body["error"],
        json!("The routed profile is not being served right now; retry this delivery")
    );

    // Explicit /p/<profile>/ prefix on a parked profile names the profile in the 503.
    let response = handle_webhook(
        inner.clone(),
        Some("ops".to_owned()),
        "explicit".into(),
        headers.clone(),
        Bytes::from_static(br#"{"service":"api"}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.headers()["retry-after"], "30");
    let body = response_body(response).await;
    assert_eq!(
        body["error"],
        json!("Profile ops is not being served; retry this delivery")
    );

    // Nothing was recorded for the refused deliveries: after unparking the same delivery id is
    // accepted (not answered as a duplicate) in the routed profile's ledger.
    let ledger = hermes_sqlite::SqliteWebhookLedger::open(&ops);
    assert!(ledger.receipt("ops|deploy|parked-1").unwrap().is_none());
    assert_eq!(ledger.live_count(now_epoch(), 3600.0).unwrap(), 0);
    std::fs::remove_file(ops.join("gateway.parked")).unwrap();
    let response = handle_webhook(
        inner.clone(),
        None,
        "deploy".into(),
        headers,
        Bytes::from_static(br#"{"service":"api"}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let receipt = ledger
        .receipt("ops|deploy|parked-1")
        .unwrap()
        .expect("admitted after unpark");
    assert_eq!(receipt.status, "admitted");
}

#[tokio::test]
async fn admitted_delivery_receipt_finalizes_with_matching_generation() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let routes = json!({
        "deploy": {"secret": INSECURE_NO_AUTH, "deliver": "log", "prompt": "Deploy {service}"}
    });
    let platform = WebhookPlatform::new(webhook_config(
        routes,
        json!({"profile_root": base.to_string_lossy()}),
    ))
    .unwrap();
    let inner = Arc::clone(&platform.inner);
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    *inner.inbound.lock().unwrap() = Some(tx);
    let mut headers = HeaderMap::new();
    headers.insert("X-Request-ID", "finish-1".parse().unwrap());
    let response = handle_webhook(
        inner.clone(),
        None,
        "deploy".into(),
        headers,
        Bytes::from_static(br#"{"service":"api"}"#),
    )
    .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let ledger = hermes_sqlite::SqliteWebhookLedger::open(base);
    let receipt = ledger.receipt("default|deploy|finish-1").unwrap().unwrap();
    assert_eq!(receipt.status, "admitted");
    assert_eq!(receipt.generation, 1);

    // A newer generation of the same delivery id refuses the stale finalization.
    assert!(
        !ledger
            .finalize_receipt("default|deploy|finish-1", 9, "settled", now_epoch())
            .unwrap()
    );
    // Delivering the response settles the matching run receipt.
    let chat_id = session_chat_id("default", "deploy", "finish-1");
    let sent = Platform::send(&platform, &chat_id, "done", None, None).await;
    assert!(sent.success, "{:?}", sent.error);
    let receipt = ledger.receipt("default|deploy|finish-1").unwrap().unwrap();
    assert_eq!(receipt.status, "settled");

    // A receipt left non-terminal past the stale window is recovered on adapter startup: the
    // delivery id is released and the provider retry claims a new generation.
    assert_eq!(
        ledger
            .claim_admission(
                "default|deploy|stale-1",
                "deploy",
                None,
                "stale-1",
                100.0,
                3600.0
            )
            .unwrap(),
        hermes_sqlite::WebhookAdmissionClaim::Claimed
    );
    let recovered = ledger
        .recover_stale_receipts(
            now_epoch(),
            RECEIPT_RECOVERY_STALE_SECONDS,
            IDEMPOTENCY_TTL_SECONDS,
        )
        .unwrap();
    assert_eq!(recovered, vec!["default|deploy|stale-1".to_owned()]);
    let _recreated = WebhookPlatform::new(webhook_config(
        json!({"deploy": {"secret": INSECURE_NO_AUTH, "deliver": "log"}}),
        json!({"profile_root": base.to_string_lossy()}),
    ))
    .unwrap();
    let receipt = ledger.receipt("default|deploy|stale-1").unwrap().unwrap();
    assert_eq!(receipt.status, "admission_failed");
    assert_eq!(receipt.generation, 1);
    assert_eq!(
        ledger
            .claim_admission(
                "default|deploy|stale-1",
                "deploy",
                None,
                "stale-1",
                now_epoch(),
                3600.0
            )
            .unwrap(),
        hermes_sqlite::WebhookAdmissionClaim::Claimed
    );
    assert_eq!(
        ledger
            .receipt("default|deploy|stale-1")
            .unwrap()
            .unwrap()
            .generation,
        2
    );
}
