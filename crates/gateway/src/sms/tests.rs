use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router as AxumRouter;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::delivery::{CronDeliveryRequest, DeliveryRouter, DeliveryTarget};
use crate::platform::SendErrorKind;

#[derive(Clone, Debug)]
struct TwilioCall {
    authorized: bool,
    content_type: String,
    form: HashMap<String, String>,
}

#[derive(Default)]
struct FakeTwilio {
    calls: Mutex<Vec<TwilioCall>>,
    statuses: Mutex<VecDeque<(u16, Option<String>)>>,
    next_id: AtomicUsize,
}

async fn twilio_api(
    State(fake): State<Arc<FakeTwilio>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let pairs = parse_form(&String::from_utf8_lossy(&body));
    let mut form = HashMap::new();
    for (key, value) in pairs {
        form.insert(key, value);
    }
    let authorized = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value == "Basic QUMxMjM6dG9rZW4=");
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    fake.calls.lock().unwrap().push(TwilioCall {
        authorized,
        content_type,
        form,
    });
    let (status, retry_after) = fake
        .statuses
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or((200, None));
    let mut response = if status >= 400 {
        (
            StatusCode::from_u16(status).unwrap(),
            axum::Json(json!({"code": 20003, "message": "failure"})),
        )
            .into_response()
    } else {
        let id = fake.next_id.fetch_add(1, Ordering::Relaxed);
        axum::Json(json!({"sid": format!("SM{id}")})).into_response()
    };
    if let Some(retry_after) = retry_after {
        response
            .headers_mut()
            .insert("retry-after", retry_after.parse().unwrap());
    }
    response
}

async fn start_fake_twilio() -> (Arc<FakeTwilio>, String) {
    let fake = Arc::new(FakeTwilio::default());
    let app = AxumRouter::new()
        .fallback(any(twilio_api))
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (fake, format!("http://{addr}"))
}

fn config(api_base: &str) -> TwilioConfig {
    TwilioConfig {
        account_sid: "AC123".to_owned(),
        auth_token: "token".to_owned(),
        from_number: "+15550001111".to_owned(),
        webhook_host: "127.0.0.1".to_owned(),
        webhook_port: 0,
        webhook_url: "https://example.test/webhooks/twilio".to_owned(),
        insecure_no_signature: false,
        api_base: api_base.to_owned(),
        proxy_url: None,
        status_callback_url: String::new(),
        shared_listener: false,
    }
}

fn sign(token: &str, url: &str, params: &[(&str, &str)]) -> String {
    let map: HashMap<String, String> = params
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect();
    let keys_sorted: BTreeMap<String, String> = map.into_iter().collect();
    let mut data = url.to_owned();
    for (key, value) in keys_sorted {
        data.push_str(&key);
        data.push_str(&value);
    }
    base64_encode(&hmac_sha1(token.as_bytes(), data.as_bytes()))
}

#[test]
fn config_parsing_markdown_and_signature() {
    let mut extra = BTreeMap::new();
    extra.insert("account_sid".into(), json!("ACextra"));
    extra.insert("webhook_port".into(), json!(9090));
    extra.insert("api_base".into(), json!("http://127.0.0.1:1234/api"));
    let env = |name: &str| match name {
        "TWILIO_AUTH_TOKEN" => Some(" envtoken ".to_owned()),
        "TWILIO_PHONE_NUMBER" => Some("+15551234567".to_owned()),
        "SMS_WEBHOOK_URL" => Some("https://example.test/hook".to_owned()),
        "SMS_INSECURE_NO_SIGNATURE" => Some("true".to_owned()),
        _ => None,
    };
    let parsed = TwilioConfig::from_extra(&extra, &env);
    assert_eq!(parsed.account_sid, "ACextra");
    assert_eq!(parsed.auth_token, "envtoken");
    assert_eq!(parsed.from_number, "+15551234567");
    assert_eq!(parsed.webhook_port, 9090);
    assert_eq!(parsed.webhook_url, "https://example.test/hook");
    assert!(parsed.insecure_no_signature);
    assert_eq!(parsed.api_base, "http://127.0.0.1:1234/api");
    assert_eq!(
        parsed.messages_url(),
        "http://127.0.0.1:1234/api/ACextra/Messages.json"
    );

    assert_eq!(strip_markdown("**bold** and `code`"), "bold and code");
    assert_eq!(strip_markdown("```python\nprint('hi')\n```"), "print('hi')");
    assert_eq!(strip_markdown("a\n\n\n\nb"), "a\n\nb");
    assert_eq!(strip_markdown("[link](https://example.test)"), "link");

    let params = [
        ("From", "+15551234567"),
        ("Body", "hello"),
        ("To", "+15550001111"),
    ];
    let url = "https://example.test/webhooks/twilio";
    let signature = sign("test_token_secret", url, &params);
    assert!(validate_twilio_signature(
        "test_token_secret",
        url,
        &params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        &signature
    ));
    assert!(!validate_twilio_signature(
        "wrong",
        url,
        &params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        &signature
    ));
    let explicit_443 = "https://example.test:443/webhooks/twilio";
    let signed_443 = sign("test_token_secret", explicit_443, &params);
    assert!(validate_twilio_signature(
        "test_token_secret",
        explicit_443,
        &params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        &signed_443
    ));
    assert!(validate_twilio_signature(
        "test_token_secret",
        url,
        &params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        &signed_443
    ));
    // Blank token fails closed.
    let empty = sign("", url, &params);
    assert!(!validate_twilio_signature(
        "   ",
        url,
        &params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        &empty
    ));
}

async fn wait_server(platform: &Arc<SmsPlatform>) {
    for _ in 0..200 {
        if platform.bound_addr().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(Duration::from_millis(30)).await;
}

async fn post_form(
    url: &str,
    params: &[(&str, &str)],
    signature: Option<&str>,
) -> reqwest::Response {
    let body = params
        .iter()
        .map(|(key, value)| format!("{key}={}", percent_encode_form(value)))
        .collect::<Vec<_>>()
        .join("&");
    let mut request = reqwest::Client::new()
        .post(url)
        .header("Content-Type", "application/x-www-form-urlencoded");
    if let Some(signature) = signature {
        request = request.header("X-Twilio-Signature", signature);
    }
    request.body(body).send().await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loopback_inbound_signature_dedupe_echo_and_authz() {
    let (_fake, base) = start_fake_twilio().await;
    let platform = Arc::new(SmsPlatform::new(config(&base)).unwrap());
    assert!(platform.connect().await.unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::channel(16);
    let shutdown = CancellationToken::new();
    let server = tokio::spawn({
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        async move {
            let _ = platform.listen(tx, shutdown).await;
        }
    });
    wait_server(&platform).await;
    let addr = platform.bound_addr().unwrap();
    let url = format!("http://{addr}/webhooks/twilio");
    let webhook_url = platform.config().webhook_url.clone();
    let params = [
        ("From", "+15551234567"),
        ("To", "+15550001111"),
        ("Body", "hello there"),
        ("MessageSid", "SM-in-1"),
    ];
    let signature = sign("token", &webhook_url, &params);
    let response = post_form(&url, &params, Some(&signature)).await;
    assert_eq!(response.status(), 200);
    assert!(
        response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .contains("xml")
    );
    assert!(response.text().await.unwrap().contains("<Response>"));
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "hello there");
    assert_eq!(event.source.platform.as_str(), "sms");
    assert_eq!(event.source.chat_id, "+15551234567");
    assert_eq!(event.source.user_id.as_deref(), Some("+15551234567"));
    assert_eq!(event.message_id.as_deref(), Some("SM-in-1"));

    // Replayed signed webhook is acknowledged but not dispatched twice.
    let response = post_form(&url, &params, Some(&signature)).await;
    assert_eq!(response.status(), 200);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    // Missing / invalid signature is rejected before dispatch.
    let response = post_form(&url, &params, None).await;
    assert_eq!(response.status(), 403);
    let response = post_form(&url, &params, Some("bogus")).await;
    assert_eq!(response.status(), 403);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    // Echo from the bot's own number is ignored.
    let echo = [
        ("From", "+15550001111"),
        ("To", "+15551234567"),
        ("Body", "echo"),
        ("MessageSid", "SM-echo"),
    ];
    let echo_sig = sign("token", &webhook_url, &echo);
    let response = post_form(&url, &echo, Some(&echo_sig)).await;
    assert_eq!(response.status(), 200);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );

    // Oversized body is rejected with 413.
    let huge = "x".repeat(WEBHOOK_MAX_BODY_BYTES + 10);
    let response = reqwest::Client::new()
        .post(&url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .header("X-Twilio-Signature", "x")
        .body(format!("Body={huge}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 413);

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    platform.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn insecure_local_mode_and_startup_guards() {
    let (_fake, base) = start_fake_twilio().await;
    let mut missing_phone = config(&base);
    missing_phone.from_number.clear();
    let platform = SmsPlatform::new(missing_phone).unwrap();
    assert!(!platform.connect().await.unwrap());
    let (code, _, retryable) = platform.fatal_error().unwrap();
    assert_eq!(code, "sms_missing_phone_number");
    assert!(!retryable);

    let mut missing_url = config(&base);
    missing_url.webhook_url.clear();
    let platform = SmsPlatform::new(missing_url.clone()).unwrap();
    assert!(!platform.connect().await.unwrap());
    assert_eq!(platform.fatal_error().unwrap().0, "sms_missing_webhook_url");

    let mut insecure = missing_url;
    insecure.webhook_url.clear();
    insecure.insecure_no_signature = true;
    let platform = Arc::new(SmsPlatform::new(insecure).unwrap());
    assert!(platform.connect().await.unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let shutdown = CancellationToken::new();
    let server = tokio::spawn({
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        async move {
            let _ = platform.listen(tx, shutdown).await;
        }
    });
    wait_server(&platform).await;
    let addr = platform.bound_addr().unwrap();
    let url = format!("http://{addr}/webhooks/twilio");
    let params = [
        ("From", "+15557654321"),
        ("To", "+15550001111"),
        ("Body", "unsigned"),
        ("MessageSid", "SM-unsigned"),
    ];
    let response = post_form(&url, &params, None).await;
    assert_eq!(response.status(), 200);
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "unsigned");
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), server).await;
    platform.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn outbound_send_chunks_authenticates_and_maps_errors() {
    let (fake, base) = start_fake_twilio().await;
    let platform = SmsPlatform::new(config(&base)).unwrap();
    let long = format!("**{}**", "a".repeat(3500));
    let result = platform.send("+15559876543", &long, None, None).await;
    assert!(result.success, "{:?}", result.error);
    let calls = fake.calls.lock().unwrap().clone();
    assert!(calls.len() >= 3);
    assert!(calls.iter().all(|call| call.authorized));
    assert!(calls.iter().all(|call| {
        call.content_type
            .starts_with("application/x-www-form-urlencoded")
    }));
    assert!(calls.iter().all(|call| call.form["From"] == "+15550001111"));
    assert!(calls.iter().all(|call| call.form["To"] == "+15559876543"));
    assert!(calls.iter().all(|call| !call.form["Body"].contains('*')));
    assert!(
        calls
            .iter()
            .all(|call| call.form["Body"].chars().count() <= MAX_SMS_LENGTH)
    );
    assert_eq!(result.continuation_message_ids.len(), calls.len() - 1);
    assert_eq!(
        result.message_id.as_deref(),
        Some(format!("SM{}", calls.len() - 1).as_str())
    );

    // Failure after a delivered chunk reports the sent continuation and never resends the whole text.
    let (fake_fail, base_fail) = start_fake_twilio().await;
    fake_fail.statuses.lock().unwrap().push_back((200, None));
    fake_fail.statuses.lock().unwrap().push_back((500, None));
    let failing = SmsPlatform::new(config(&base_fail)).unwrap();
    let result = failing
        .send("+15559876543", &"b".repeat(2000), None, None)
        .await;
    assert!(!result.success);
    assert_eq!(result.error_kind, Some(SendErrorKind::Transient));
    assert!(result.retryable);
    assert_eq!(result.continuation_message_ids.len(), 1);
    assert!(result.is_partial_delivery());
    assert_eq!(result.raw_response["partial_overflow"], json!(true));
    assert_eq!(result.raw_response["delivered_chunks"], json!(1));
    assert_eq!(result.raw_response["total_chunks"], json!(2));
    let calls = fake_fail.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_ne!(calls[0].form["Body"], calls[1].form["Body"]);

    // 401 maps to Forbidden (non-retryable); 429 maps to RateLimited with retry-after.
    let (fake_errors, base_errors) = start_fake_twilio().await;
    fake_errors.statuses.lock().unwrap().push_back((401, None));
    fake_errors
        .statuses
        .lock()
        .unwrap()
        .push_back((429, Some("7".to_owned())));
    let errors = SmsPlatform::new(config(&base_errors)).unwrap();
    let forbidden = errors.send("+15559876543", "hi", None, None).await;
    assert_eq!(forbidden.error_kind, Some(SendErrorKind::Forbidden));
    assert!(!forbidden.retryable);
    let limited = errors.send("+15559876543", "hi", None, None).await;
    assert_eq!(limited.error_kind, Some(SendErrorKind::RateLimited));
    assert!(limited.retryable);
    assert_eq!(limited.retry_after_secs, Some(7.0));

    let media = errors
        .send_media(
            "+15559876543",
            &crate::platform::MediaAttachment {
                kind: crate::platform::MessageType::Photo,
                location: "/tmp/x.jpg".to_owned(),
                mime_type: Some("image/jpeg".to_owned()),
                file_name: Some("x.jpg".to_owned()),
            },
            None,
        )
        .await;
    assert_eq!(media.error_kind, Some(SendErrorKind::Forbidden));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sms_delivery_ledger_integration_and_registry() {
    let (fake, base) = start_fake_twilio().await;
    let platform = Arc::new(SmsPlatform::new(config(&base)).unwrap());
    let known = |name: &str| matches!(name, "sms" | "email" | "webhook");
    let target = DeliveryTarget::parse("sms:+15551234567", None, known);
    assert_eq!(target.platform.as_str(), "sms");
    assert_eq!(target.chat_id.as_deref(), Some("+15551234567"));
    let temporary = tempfile::tempdir().unwrap();
    let ledger = hermes_sqlite::SqliteDeliveryLedger::open(temporary.path().to_owned());
    let router = DeliveryRouter::with_ledger(ledger.clone());
    let request = CronDeliveryRequest {
        execution_id: "exec-sms",
        job_id: "job-sms",
        session_key: "sess-sms",
        content: "ledger hello",
        adapter_profile: None,
        targets: &[target],
    };
    let results = router.deliver_cron(
        &request,
        |_target, content| {
            let platform = Arc::clone(&platform);
            let result = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(platform.send(
                    "+15551234567",
                    content,
                    None,
                    None,
                ))
            });
            crate::delivery::DeliveryResult {
                target: "sms:+15551234567".to_owned(),
                success: result.success,
                message_id: result.message_id,
                error: result.error,
            }
        },
        100.0,
    );
    assert!(results[0].result.success, "{:?}", results[0].result.error);
    let rows = ledger.list().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].platform.as_deref(), Some("sms"));
    assert_eq!(rows[0].chat_id.as_deref(), Some("+15551234567"));
    assert_eq!(rows[0].state, hermes_sqlite::DeliveryState::Delivered);
    assert_eq!(fake.calls.lock().unwrap()[0].form["Body"], "ledger hello");

    // Registry wiring includes sms, email and webhook.
    let registry = crate::registry::PlatformRegistry::with_builtin();
    for name in ["sms", "email", "webhook"] {
        assert!(registry.is_registered(name), "{name}");
    }
    assert_eq!(registry.get("sms").unwrap().authz, authz_names());
    assert!(registry.standalone_sender("sms").is_some());
}

#[test]
fn config_parses_proxy_status_callback_shared_listener_and_profile_scope() {
    let mut extra = BTreeMap::new();
    extra.insert("account_sid".into(), json!("ACextra"));
    let env = |name: &str| match name {
        "TWILIO_AUTH_TOKEN" => Some("token".to_owned()),
        "TWILIO_PHONE_NUMBER" => Some("+15551234567".to_owned()),
        "SMS_PROXY" => Some("http://proxy.example:8080".to_owned()),
        "SMS_STATUS_CALLBACK_URL" => Some("https://example.test/status".to_owned()),
        "SMS_SHARED_LISTENER" => Some("true".to_owned()),
        _ => None,
    };
    let parsed = TwilioConfig::from_extra(&extra, &env);
    assert_eq!(
        parsed.proxy_url.as_deref(),
        Some("http://proxy.example:8080")
    );
    assert_eq!(parsed.status_callback_url, "https://example.test/status");
    assert!(parsed.shared_listener);
    assert_eq!(
        parsed.message_form("+15550002222", "hi there"),
        "From=%2B15551234567&To=%2B15550002222&Body=hi+there&StatusCallback=https%3A%2F%2Fexample.test%2Fstatus"
    );

    // A secondary profile's own dotenv wins over the launch environment fallback.
    let directory = tempfile::tempdir().unwrap();
    let secondary = directory.path().join("profiles").join("work");
    std::fs::create_dir_all(&secondary).unwrap();
    std::fs::write(
        secondary.join(".env"),
        "TWILIO_ACCOUNT_SID=AC-work\nTWILIO_AUTH_TOKEN=work-token\nTWILIO_PHONE_NUMBER=+15559990000\n",
    )
    .unwrap();
    let mut profile_config = PlatformConfig::default();
    profile_config
        .extra
        .insert("profile_root".into(), json!(secondary));
    let scoped = TwilioConfig::from_platform_config(&profile_config);
    assert_eq!(scoped.account_sid, "AC-work");
    assert_eq!(scoped.auth_token, "work-token");
    assert_eq!(scoped.from_number, "+15559990000");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_callbacks_are_sent_outbound_and_recorded_inbound() {
    let (fake, base) = start_fake_twilio().await;
    let mut cfg = config(&base);
    cfg.status_callback_url = "https://example.test/status".to_owned();
    let platform = Arc::new(SmsPlatform::new(cfg).unwrap());
    assert!(platform.connect().await.unwrap());
    let (tx, mut rx) = tokio::sync::mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let server = tokio::spawn({
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        async move {
            let _ = platform.listen(tx, shutdown).await;
        }
    });
    wait_server(&platform).await;
    let addr = platform.bound_addr().unwrap();
    let signed_url = platform.config().webhook_url.clone();

    // Outbound sends include StatusCallback in the Twilio form.
    let sent = platform.send("+15559876543", "hello", None, None).await;
    assert!(sent.success);
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(
        calls[0].form.get("StatusCallback").map(String::as_str),
        Some("https://example.test/status")
    );

    // Inbound status callback: signed, recorded, no agent turn dispatched.
    let params = [
        ("MessageSid", "SMcb1"),
        ("MessageStatus", "delivered"),
        ("AccountSid", "AC123"),
        ("To", "+15550001111"),
        ("From", "+15559876543"),
    ];
    let signature = sign("token", &signed_url, &params);
    let response = post_form(
        &format!("http://{addr}/webhooks/twilio"),
        &params,
        Some(&signature),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = platform.status_callback("SMcb1").unwrap();
    assert_eq!(recorded.status, "delivered");
    assert_eq!(recorded.to.as_deref(), Some("+15550001111"));
    assert_eq!(recorded.account_sid.as_deref(), Some("AC123"));
    assert!(recorded.error_code.is_none());
    assert!(
        rx.try_recv().is_err(),
        "status callback must not dispatch a turn"
    );

    // Failed callback records the error code; a later callback updates the same SID.
    let failed_params = [
        ("MessageSid", "SMcb1"),
        ("MessageStatus", "failed"),
        ("ErrorCode", "30003"),
        ("AccountSid", "AC123"),
    ];
    let failed_sig = sign("token", &signed_url, &failed_params);
    let response = post_form(
        &format!("http://{addr}/webhooks/twilio"),
        &failed_params,
        Some(&failed_sig),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let recorded = platform.status_callback("SMcb1").unwrap();
    assert_eq!(recorded.status, "failed");
    assert_eq!(recorded.error_code.as_deref(), Some("30003"));

    // Wrong signature is rejected before recording.
    let forged = post_form(
        &format!("http://{addr}/webhooks/twilio"),
        &[("MessageSid", "SMcb2"), ("MessageStatus", "sent")],
        Some("bad"),
    )
    .await;
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);
    assert!(platform.status_callback("SMcb2").is_none());

    // Another account's callback is acknowledged without recording.
    let other_account = [
        ("MessageSid", "SMcb3"),
        ("MessageStatus", "sent"),
        ("AccountSid", "AC999"),
    ];
    let other_sig = sign("token", &signed_url, &other_account);
    let response = post_form(
        &format!("http://{addr}/webhooks/twilio"),
        &other_account,
        Some(&other_sig),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert!(platform.status_callback("SMcb3").is_none());

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_listener_mode_serves_router_without_binding() {
    let (_fake, base) = start_fake_twilio().await;
    let mut cfg = config(&base);
    cfg.shared_listener = true;
    let platform = Arc::new(SmsPlatform::new(cfg).unwrap());
    assert!(platform.connect().await.unwrap());
    assert!(platform.bound_addr().is_none());
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let app = platform.webhook_router(tx);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let signed_url = platform.config().webhook_url.clone();
    let params = [
        ("From", "+15551234567"),
        ("To", "+15550001111"),
        ("Body", "shared listener hello"),
        ("MessageSid", "SMshared1"),
    ];
    let signature = sign("token", &signed_url, &params);
    let response = post_form(
        &format!("http://{addr}/p/work/webhooks/twilio"),
        &params,
        Some(&signature),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "shared listener hello");
    assert_eq!(event.source.chat_id, "+15551234567");

    // No pre-bound listener in shared mode is a clear error rather than a hidden bind.
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let error = platform
        .listen(tx, CancellationToken::new())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("shared-listener"), "{error:#}");
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standalone_sender_sends_with_scoped_or_inline_config() {
    let (fake, base) = start_fake_twilio().await;
    let sender = SmsStandaloneSender;
    let mut extra = BTreeMap::new();
    extra.insert("account_sid".into(), json!("AC123"));
    extra.insert("auth_token".into(), json!("token"));
    extra.insert("from_number".into(), json!("+15550001111"));
    extra.insert("api_base".into(), json!(base));
    let request = StandaloneSendRequest {
        config: PlatformConfig {
            extra,
            ..PlatformConfig::default()
        },
        profile_root: None,
        chat_id: "+15559876543".to_owned(),
        message: "**standalone** hello".to_owned(),
        ..StandaloneSendRequest::default()
    };
    let result = sender.send(&request).await;
    assert!(result.success, "{:?}", result.error);
    let calls = fake.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1);
    assert!(calls[0].authorized);
    assert_eq!(calls[0].form["From"], "+15550001111");
    assert_eq!(calls[0].form["To"], "+15559876543");
    assert_eq!(calls[0].form["Body"], "standalone hello");

    // Missing credentials fail closed.
    let missing = sender
        .send(&StandaloneSendRequest {
            config: PlatformConfig::default(),
            chat_id: "+15559876543".to_owned(),
            message: "hi".to_owned(),
            ..StandaloneSendRequest::default()
        })
        .await;
    assert!(!missing.success);
    assert!(
        missing
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("SMS not configured"),
        "{:?}",
        missing.error
    );
}
