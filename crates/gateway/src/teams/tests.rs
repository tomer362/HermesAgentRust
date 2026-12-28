use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::*;

type Failure = (String, u16, Value, Option<String>);

#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    authorized: bool,
    body: Value,
}

#[derive(Default)]
struct FakeTeams {
    calls: Mutex<Vec<Call>>,
    failures: Mutex<Vec<Failure>>,
    next_activity: AtomicU64,
    token_hits: AtomicU64,
    download_hits: AtomicU64,
}

impl FakeTeams {
    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    fn calls_matching(&self, method: &str, path_part: &str) -> Vec<Call> {
        self.calls()
            .into_iter()
            .filter(|call| call.method == method && call.path.contains(path_part))
            .collect()
    }

    fn fail(&self, pattern: &str, status: u16, body: Value, retry_after: Option<&str>) {
        self.failures.lock().unwrap().push((
            pattern.to_owned(),
            status,
            body,
            retry_after.map(str::to_owned),
        ));
    }
}

async fn handler(
    State(fake): State<Arc<FakeTeams>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_owned();
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let authorized = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        == Some("Bearer BFTOKEN");
    let parsed: Value = if content_type.starts_with("application/x-www-form-urlencoded") {
        Value::String(String::from_utf8_lossy(&body).into_owned())
    } else if body.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&body).unwrap_or(Value::Null)
    };
    fake.calls.lock().unwrap().push(Call {
        method: method.as_str().to_owned(),
        path: path.clone(),
        authorized,
        body: parsed.clone(),
    });
    if path == "/token" {
        fake.token_hits.fetch_add(1, Ordering::Relaxed);
        if let Value::String(form) = &parsed
            && (!form.contains("client_id=appid") || !form.contains("client_secret=secret"))
        {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_client"})),
            )
                .into_response();
        }
        return Json(json!({"access_token": "BFTOKEN", "expires_in": 3600})).into_response();
    }
    if path == "/files/doc" {
        fake.download_hits.fetch_add(1, Ordering::Relaxed);
        return (
            [("content-type", "application/pdf")],
            b"%PDF-1.4 teams".to_vec(),
        )
            .into_response();
    }
    if path == "/files/image" {
        fake.download_hits.fetch_add(1, Ordering::Relaxed);
        return (
            [("content-type", "image/png")],
            b"\x89PNG\r\n\x1a\nimg".to_vec(),
        )
            .into_response();
    }
    let key = format!("{} {path}", method.as_str());
    {
        let mut failures = fake.failures.lock().unwrap();
        if let Some(index) = failures
            .iter()
            .position(|(pattern, ..)| key.contains(pattern))
        {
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
    if !path.starts_with("/teams/") {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({"error": {"message": "not found"}})),
        )
            .into_response();
    }
    if !authorized {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error": {"message": "Invalid token"}})),
        )
            .into_response();
    }
    if method == Method::POST && path.ends_with("/activities") {
        let id = format!(
            "act{}",
            fake.next_activity.fetch_add(1, Ordering::Relaxed) + 1
        );
        return Json(json!({"id": id})).into_response();
    }
    if path.contains("/activities/") && matches!(method, Method::PUT | Method::POST) {
        let id = path.rsplit('/').next().unwrap_or("act").to_owned();
        return Json(json!({"id": id})).into_response();
    }
    if method == Method::DELETE {
        return Json(json!({})).into_response();
    }
    (
        StatusCode::NOT_FOUND,
        Json(json!({"error": {"message": "unknown route"}})),
    )
        .into_response()
}

async fn teams_server() -> (Arc<FakeTeams>, String) {
    let fake = Arc::new(FakeTeams::default());
    let app = Router::new()
        .fallback(any(handler))
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (fake, format!("http://{address}"))
}

struct TestVerifier;

#[async_trait]
impl TeamsTokenVerifier for TestVerifier {
    async fn verify(&self, token: &str) -> Result<Value, String> {
        if token == "GOOD" {
            Ok(json!({"sub": "test", "aud": "appid"}))
        } else {
            Err("invalid test token".to_owned())
        }
    }
}

fn config(base: &str) -> TeamsConfig {
    TeamsConfig {
        client_id: "appid".to_owned(),
        client_secret: "secret".to_owned(),
        tenant_id: "tenant".to_owned(),
        port: 0,
        host: Some("127.0.0.1".to_owned()),
        service_url: format!("{base}/teams/"),
        token_url: format!("{base}/token"),
        allow_private_urls: true,
        ..TeamsConfig::default()
    }
}

fn allow_all_env() -> AuthzEnv {
    Arc::new(|name: &str| {
        (name == "TEAMS_ALLOW_ALL_USERS" || name == "GATEWAY_ALLOW_ALL_USERS")
            .then(|| "true".to_owned())
    })
}

fn activity(conversation_type: &str) -> Value {
    json!({
        "type": "message",
        "id": "msg1",
        "timestamp": "2024-01-02T03:04:05.000Z",
        "serviceUrl": "http://127.0.0.1/teams/",
        "from": {"id": "user-id", "aadObjectId": "aad-1", "name": "Alice"},
        "recipient": {"id": "28:appid"},
        "conversation": {
            "id": "19:conv@thread.tacv2",
            "conversationType": conversation_type,
            "tenantId": "tenant-1",
            "name": "Team Chat",
        },
        "text": "hello",
    })
}

#[test]
fn config_parses_extra_with_env_fallback_and_validates_urls() {
    let mut extra = BTreeMap::new();
    extra.insert("client_id".into(), json!("id"));
    extra.insert("port".into(), json!(0));
    extra.insert("allow_private_urls".into(), json!(true));
    extra.insert("service_url".into(), json!("http://127.0.0.1:9000/teams"));
    extra.insert("token_url".into(), json!("http://127.0.0.1:9000/token"));
    let env = |name: &str| match name {
        "TEAMS_CLIENT_SECRET" => Some("secret".to_owned()),
        "TEAMS_TENANT_ID" => Some("tenant".to_owned()),
        "TEAMS_REQUIRE_MENTION" => Some("true".to_owned()),
        "TEAMS_MAX_MEDIA_BYTES" => Some("1024".to_owned()),
        _ => None,
    };
    let parsed = TeamsConfig::from_extra(&extra, &env);
    assert_eq!(parsed.client_id, "id");
    assert_eq!(parsed.client_secret, "secret");
    assert_eq!(parsed.tenant_id, "tenant");
    assert_eq!(parsed.port, 0);
    assert!(parsed.require_mention);
    assert_eq!(parsed.max_media_bytes, 1024);
    assert_eq!(parsed.service_url, "http://127.0.0.1:9000/teams/");
    assert!(parsed.configured());
    assert!(TeamsPlatform::new(parsed).is_ok());

    // Strict mode rejects non-Bot-Framework service URLs.
    let mut bad = TeamsConfig::new("id", "secret", "tenant");
    bad.service_url = "https://evil.example.com/teams/".to_owned();
    assert!(TeamsPlatform::new(bad).is_err());
    let mut bad_token = TeamsConfig::new("id", "secret", "tenant");
    bad_token.token_url = "https://evil.example.com/token".to_owned();
    assert!(TeamsPlatform::new(bad_token).is_err());
    let good_default = TeamsConfig::new("id", "secret", "tenant");
    assert!(TeamsPlatform::new(good_default).is_ok());
}

#[test]
fn authz_names_deny_unknown_and_allow_configured_users() {
    let mut source = SessionSource::new(PlatformId::new("teams"), "19:conv@thread.tacv2");
    source.user_id = Some("aad-1".to_owned());
    source.chat_type = ChatType::Group;
    let names = authz_names();
    let none = |_: &str| None;
    assert!(!crate::authz::is_authorized(&source, &names, None, &none));
    let allowed = |name: &str| (name == "TEAMS_ALLOWED_USERS").then(|| "aad-1".to_owned());
    assert!(crate::authz::is_authorized(&source, &names, None, &allowed));
    let allow_all = |name: &str| (name == "TEAMS_ALLOW_ALL_USERS").then(|| "true".to_owned());
    assert!(crate::authz::is_authorized(
        &source, &names, None, &allow_all
    ));
    let wrong = |name: &str| (name == "TEAMS_ALLOWED_USERS").then(|| "other".to_owned());
    assert!(!crate::authz::is_authorized(&source, &names, None, &wrong));
}

#[tokio::test]
async fn webhook_verifies_jwt_delivers_activity_and_rejects_bad_requests() {
    let (_fake, base) = teams_server().await;
    let platform = Arc::new(
        TeamsPlatform::new(config(&base))
            .unwrap()
            .with_verifier(Arc::new(TestVerifier)),
    );
    assert!(platform.connect().await.unwrap());
    let address = platform.bound_addr().unwrap();
    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let task = {
        let platform = Arc::clone(&platform);
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(sender, shutdown).await })
    };
    let url = format!("http://{address}{WEBHOOK_PATH}");
    let client = reqwest::Client::new();
    let mut personal = activity("personal");
    personal["serviceUrl"] = json!(format!("{base}/teams/"));
    let body = personal.to_string();

    // Missing bearer token.
    let response = client.post(&url).body(body.clone()).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 401);
    // Invalid token.
    let response = client
        .post(&url)
        .header("Authorization", "Bearer BAD")
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);
    // Valid token, invalid JSON.
    let response = client
        .post(&url)
        .header("Authorization", "Bearer GOOD")
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);
    // Valid activity.
    let response = client
        .post(&url)
        .header("Authorization", "Bearer GOOD")
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let event = tokio::time::timeout(Duration::from_secs(3), receiver.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "hello");
    assert_eq!(event.source.chat_id, "19:conv@thread.tacv2");
    assert_eq!(event.source.chat_type, ChatType::Dm);
    assert_eq!(event.source.user_id.as_deref(), Some("aad-1"));
    assert_eq!(event.source.scope_id.as_deref(), Some("tenant-1"));
    assert_eq!(event.message_id.as_deref(), Some("msg1"));
    assert_eq!(event.timestamp, Some(1_704_164_645.0));
    // Duplicate activity id is deduped.
    let response = client
        .post(&url)
        .header("Authorization", "Bearer GOOD")
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(receiver.try_recv().is_err());
    // Oversized body refused.
    let huge = format!(
        "{{\"padding\":\"{}\"}}",
        "x".repeat(WEBHOOK_MAX_BODY_BYTES + 10)
    );
    let response = client
        .post(&url)
        .header("Authorization", "Bearer GOOD")
        .body(huge)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 413);

    // Health endpoint.
    let health: Value = client
        .get(format!("http://{address}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], json!("ok"));
    assert_eq!(health["client_id"], json!("appid"));

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
}

#[tokio::test]
async fn activity_normalization_mentions_threads_attachments_and_conversation_types() {
    let (fake, base) = teams_server().await;
    let profile = tempfile::tempdir().unwrap();
    let platform = TeamsPlatform::new(config(&base))
        .unwrap()
        .with_profile(profile.path())
        .with_env(allow_all_env());

    // Self activities are ignored.
    let mut own = activity("personal");
    own["from"] = json!({"id": "28:appid"});
    assert!(platform.normalize_activity(&own).await.is_none());

    // Personal with mixed image + document => Document wins; files cached.
    let mut personal = activity("personal");
    personal["conversation"]["id"] = json!("dm1");
    personal["text"] = json!("check these");
    personal["attachments"] = json!([
        {
            "contentType": "application/vnd.microsoft.teams.file.download.info",
            "name": "report.pdf",
            "content": {
                "downloadUrl": format!("{base}/files/doc"),
                "fileType": "pdf"
            }
        },
        {
            "contentType": "image/png",
            "name": "pic.png",
            "contentUrl": format!("{base}/files/image")
        }
    ]);
    let event = platform.normalize_activity(&personal).await.unwrap();
    assert_eq!(event.text, "check these");
    assert_eq!(event.message_type, MessageType::Document);
    assert_eq!(event.media.len(), 2);
    assert!(
        event
            .media
            .iter()
            .all(|item| std::path::Path::new(&item.location).is_file())
    );
    assert!(event.media.iter().any(|item| {
        std::path::Path::new(&item.location).starts_with(profile.path().join("cache/documents"))
    }));
    assert!(event.media.iter().any(|item| {
        std::path::Path::new(&item.location).starts_with(profile.path().join("cache/images"))
    }));
    assert_eq!(fake.download_hits.load(Ordering::Relaxed), 2);

    // Unauthorized sender's attachments are not fetched.
    let strict = TeamsPlatform::new(config(&base))
        .unwrap()
        .with_profile(profile.path());
    let mut denied = activity("personal");
    denied["conversation"]["id"] = json!("dm2");
    denied["attachments"] = json!([{
        "contentType": "image/png",
        "contentUrl": format!("{base}/files/image")
    }]);
    let denied_event = strict.normalize_activity(&denied).await.unwrap();
    assert!(denied_event.media.is_empty());
    assert_eq!(fake.download_hits.load(Ordering::Relaxed), 2);

    // Group-chat mention gating + <at> stripping.
    let mut mention_settings = config(&base);
    mention_settings.require_mention = true;
    let gated = TeamsPlatform::new(mention_settings).unwrap();
    let mut group = activity("groupChat");
    group["conversation"]["id"] = json!("group1");
    assert!(gated.normalize_activity(&group).await.is_none());
    let mut mentioned = group.clone();
    mentioned["id"] = json!("msg2");
    mentioned["text"] = json!("<at>Hermes</at> hi group");
    mentioned["entities"] = json!([{"type": "mention", "mentioned": {"id": "28:appid"}}]);
    let event = gated.normalize_activity(&mentioned).await.unwrap();
    assert_eq!(event.text, "hi group");
    assert_eq!(event.source.chat_type, ChatType::Group);

    // Channel thread: replyToId maps to thread + reply metadata and serviceUrl is captured.
    let mut channel = activity("channel");
    channel["id"] = json!("msg3");
    channel["conversation"]["id"] = json!("19:channel@thread.tacv2");
    channel["replyToId"] = json!("root-msg");
    channel["serviceUrl"] = json!(format!("{base}/teams/"));
    let event = platform.normalize_activity(&channel).await.unwrap();
    assert_eq!(event.source.chat_type, ChatType::Channel);
    assert_eq!(event.source.thread_id.as_deref(), Some("root-msg"));
    assert_eq!(event.reply_to_message_id.as_deref(), Some("root-msg"));
    assert_eq!(
        platform.chat_info("19:channel@thread.tacv2").await["type"],
        json!("channel")
    );
}

#[tokio::test]
async fn outbound_chunks_replies_edits_typing_errors_and_service_url_capture() {
    let (fake, base) = teams_server().await;
    let mut settings = config(&base);
    settings.service_url = "http://127.0.0.1:9/teams/".to_owned();
    settings.max_message_length = 500;
    let platform = TeamsPlatform::new(settings).unwrap();

    // Captured inbound serviceUrl overrides the configured fallback for outbound sends.
    let mut inbound = activity("personal");
    inbound["conversation"]["id"] = json!("conv1");
    inbound["serviceUrl"] = json!(format!("{base}/teams/"));
    platform.normalize_activity(&inbound).await.unwrap();

    let long = "word ".repeat(200);
    let result = platform.send("conv1", &long, Some("reply1"), None).await;
    assert!(result.success, "{result:?}");
    assert!(!result.continuation_message_ids.is_empty());
    let reply_calls = fake.calls_matching("POST", "/activities/reply1");
    assert_eq!(reply_calls.len(), 1);
    assert!(reply_calls[0].authorized);
    let flat_calls = fake.calls_matching("POST", "/teams/v3/conversations/conv1/activities");
    assert!(!flat_calls.is_empty());
    for call in &flat_calls {
        assert!(call.body["text"].as_str().unwrap().chars().count() <= 500);
        assert_eq!(call.body["type"], json!("message"));
        assert_eq!(call.body["textFormat"], json!("markdown"));
    }
    assert_eq!(fake.token_hits.load(Ordering::Relaxed), 1);

    // Reply failures fall back to flat send.
    fake.fail(
        "POST /teams/v3/conversations/conv1/activities/replyfail",
        404,
        json!({"error": {"message": "not found"}}),
        None,
    );
    let fallback = platform
        .send("conv1", "fallback", Some("replyfail"), None)
        .await;
    assert!(fallback.success, "{fallback:?}");
    assert_eq!(
        fake.calls_matching("POST", "/activities/replyfail").len(),
        1
    );
    assert!(
        fake.calls_matching("POST", "/teams/v3/conversations/conv1/activities")
            .len()
            >= 2
    );

    // Edit, delete, typing.
    let edited = platform.edit_message("conv1", "act1", "**edited**").await;
    assert!(edited.success);
    let put = fake
        .calls_matching("PUT", "/activities/act1")
        .pop()
        .unwrap();
    assert_eq!(put.body["text"], json!("**edited**"));
    assert!(platform.delete_message("conv1", "act1").await);
    assert!(!fake.calls_matching("DELETE", "/activities/act1").is_empty());
    platform.send_typing("conv1").await.unwrap();
    assert!(
        fake.calls_matching("POST", "/activities")
            .iter()
            .any(|call| call.body["type"] == json!("typing"))
    );

    // Error mapping: rate limited with retry-after, forbidden.
    fake.fail(
        "POST /teams/v3/conversations/conv1/activities",
        429,
        json!({"error": {"message": "Too Many Requests"}}),
        Some("5"),
    );
    let limited = platform.send("conv1", "hi", None, None).await;
    assert_eq!(limited.error_kind, Some(SendErrorKind::RateLimited));
    assert_eq!(limited.retry_after_secs, Some(5.0));
    fake.fail(
        "POST /teams/v3/conversations/conv1/activities",
        401,
        json!({"error": {"message": "Unauthorized"}}),
        None,
    );
    let forbidden = platform.send("conv1", "hi", None, None).await;
    assert_eq!(forbidden.error_kind, Some(SendErrorKind::Forbidden));
}

#[tokio::test]
async fn outbound_media_policy_data_uri_reference_and_ssrf_rejection() {
    let (fake, base) = teams_server().await;
    let profile = tempfile::tempdir().unwrap();
    let platform = TeamsPlatform::new(config(&base))
        .unwrap()
        .with_profile(profile.path())
        .with_media_policy(MediaPolicy::from_profile(profile.path()));

    let blocked = profile.path().join(".env");
    std::fs::write(&blocked, "SECRET=1\n").unwrap();
    let denied = platform
        .send_media(
            "conv1",
            &MediaAttachment {
                kind: MessageType::Document,
                location: profile.path().join(".env").to_string_lossy().into_owned(),
                mime_type: Some("text/plain".to_owned()),
                file_name: Some("hosts".to_owned()),
            },
            Some("nope"),
        )
        .await;
    assert!(!denied.success);
    assert_eq!(denied.error_kind, Some(SendErrorKind::Forbidden));

    let file = profile.path().join("pic.png");
    std::fs::write(&file, b"\x89PNG\r\n\x1a\nimg").unwrap();
    let sent = platform
        .send_media(
            "conv1",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: file.to_string_lossy().into_owned(),
                mime_type: Some("image/png".to_owned()),
                file_name: Some("pic.png".to_owned()),
            },
            Some("caption"),
        )
        .await;
    assert!(sent.success, "{sent:?}");
    let call = fake.calls_matching("POST", "/activities").pop().unwrap();
    assert_eq!(call.body["text"], json!("caption"));
    let content_url = call.body["attachments"][0]["contentUrl"].as_str().unwrap();
    assert!(content_url.starts_with("data:image/png;base64,"));
    assert_eq!(
        call.body["attachments"][0]["contentType"],
        json!("image/png")
    );

    // Remote URLs are sent by reference after SSRF validation.
    let reference = platform
        .send_media(
            "conv1",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: format!("{base}/files/image"),
                mime_type: Some("image/png".to_owned()),
                file_name: Some("image.png".to_owned()),
            },
            None,
        )
        .await;
    assert!(reference.success, "{reference:?}");
    let call = fake.calls_matching("POST", "/activities").pop().unwrap();
    assert_eq!(
        call.body["attachments"][0]["contentUrl"],
        json!(format!("{base}/files/image"))
    );

    // Strict platform rejects unsafe URL before any outbound token/post.
    let strict = TeamsPlatform::new(TeamsConfig::new("appid", "secret", "tenant")).unwrap();
    let blocked = strict
        .send_media(
            "19:conv@thread.tacv2",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: "http://169.254.169.254/latest/meta-data".to_owned(),
                mime_type: Some("image/png".to_owned()),
                file_name: None,
            },
            None,
        )
        .await;
    assert!(!blocked.success);
    assert_eq!(blocked.error_kind, Some(SendErrorKind::Forbidden));
}

#[tokio::test]
async fn registry_entry_settings_and_delivery_target_wire_teams() {
    let registry = crate::registry::PlatformRegistry::with_builtin();
    let entry = registry.get("teams").unwrap();
    assert_eq!(entry.authz, authz_names());
    assert_eq!(
        entry.required_env,
        vec![
            "TEAMS_CLIENT_ID".to_owned(),
            "TEAMS_CLIENT_SECRET".to_owned(),
            "TEAMS_TENANT_ID".to_owned()
        ]
    );
    let mut block = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    block.extra.insert("client_id".into(), json!("appid"));
    block.extra.insert("client_secret".into(), json!("secret"));
    block.extra.insert("tenant_id".into(), json!("tenant"));
    let adapter = registry.create_adapter("teams", &block).unwrap();
    assert_eq!(adapter.id(), PlatformId::new("teams"));
    assert_eq!(adapter.capabilities().max_message_length, Some(28000));

    let settings = crate::settings::GatewaySettings::from_config(
        &json!({
            "gateway": {
                "signal": {"http_url": "http://127.0.0.1:8080"},
                "mattermost": {"url": "https://mm.example"},
                "teams": {"tenant_id": "t"},
            },
            "platforms": {
                "signal": {"enabled": true, "account": "+15550000001"},
                "mattermost": {"enabled": true, "token": "tok"},
                "teams": {
                    "enabled": true,
                    "client_id": "id",
                    "client_secret": "sec",
                    "require_mention": true,
                    "port": 3979
                }
            }
        }),
        &|_| None,
    );
    assert_eq!(
        settings.platform("signal").unwrap().extra["account"],
        json!("+15550000001")
    );
    assert_eq!(
        settings.platform("mattermost").unwrap().extra["url"],
        json!("https://mm.example")
    );
    let teams = settings.platform("teams").unwrap();
    assert_eq!(teams.extra["tenant_id"], json!("t"));
    assert_eq!(teams.extra["port"], json!(3979));
    assert_eq!(teams.extra["require_mention"], json!(true));

    let known = |name: &str| matches!(name, "teams" | "signal" | "mattermost" | "telegram");
    let target = crate::delivery::DeliveryTarget::parse("teams:19:conv@thread.tacv2", None, known);
    assert_eq!(target.platform.as_str(), "teams");
    assert_eq!(target.chat_id.as_deref(), Some("19:conv@thread.tacv2"));
    assert_eq!(target.to_target_string(), "teams:19:conv@thread.tacv2");
    let group = crate::delivery::DeliveryTarget::parse("signal:group:abc:def", None, known);
    assert_eq!(group.chat_id.as_deref(), Some("group:abc:def"));
}

#[tokio::test]
async fn adaptive_card_approval_and_clarify_invokes_authorize_and_resolve() {
    let (fake, base) = teams_server().await;
    let registry = Arc::new(crate::approval::ApprovalRegistry::new());
    let source = SessionSource::new(PlatformId::new("teams"), "19:conv@thread.tacv2");
    let request_id = registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-1",
        tool_name: "terminal",
        description: "run command",
        allow_once: true,
        allow_session: true,
        allow_permanent: true,
        smart_denied: false,
        authority: crate::approval::ApprovalAuthority::requester(&source),
        source: Some(&source),
    });
    let platform = Arc::new(
        TeamsPlatform::new(config(&base))
            .unwrap()
            .with_verifier(Arc::new(TestVerifier))
            .with_env(Arc::new(|name: &str| {
                (name == "TEAMS_ALLOWED_USERS").then(|| "aad-1".to_owned())
            })),
    );
    platform.attach_approval_registry(registry.clone());
    let clarify_registry = Arc::new(crate::clarify::ClarifyRegistry::new());
    clarify_registry.register(
        "clarify-1",
        "sess-1",
        "Which environment?",
        Some(vec!["staging".into(), "prod".into()]),
        false,
        None,
    );
    platform.attach_clarify_registry(clarify_registry.clone());
    assert!(platform.renders_approval_buttons());
    assert!(platform.renders_clarify_buttons());
    assert!(platform.connect().await.unwrap());

    let card = crate::approval::ApprovalCard {
        request_id: request_id.clone(),
        session_key: "sess-1".to_owned(),
        command: "echo hi".to_owned(),
        description: Some("test reason".to_owned()),
        allow_once: true,
        allow_session: true,
        allow_permanent: false,
        smart_denied: false,
        timeout: Duration::from_secs(300),
    };
    let sent = Platform::send_approval(&*platform, "19:conv@thread.tacv2", &card, None).await;
    assert!(sent.success, "{sent:?}");
    let activity = fake
        .calls_matching("POST", "/activities")
        .pop()
        .unwrap()
        .body;
    let card_json = &activity["attachments"][0]["content"];
    assert_eq!(card_json["type"], json!("AdaptiveCard"));
    let actions = card_json["actions"].as_array().unwrap();
    assert!(
        actions
            .iter()
            .any(|action| action["data"]["hermes_action"] == json!("approve_once"))
    );
    assert!(
        !actions
            .iter()
            .any(|action| action["data"]["hermes_action"] == json!("approve_always"))
    );
    let action_data = actions
        .iter()
        .find(|action| action["data"]["hermes_action"] == json!("approve_once"))
        .unwrap()["data"]
        .clone();
    assert_eq!(action_data["request_id"], json!(request_id));

    let clarify_sent = Platform::send_clarify(
        &*platform,
        "19:conv@thread.tacv2",
        "Which environment?",
        &["staging".to_owned(), "prod".to_owned()],
        false,
        "clarify-1",
        "sess-1",
        None,
    )
    .await;
    assert!(clarify_sent.success);

    let (sender, mut receiver) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let task = {
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(sender, shutdown).await })
    };
    let addr = platform.bound_addr().unwrap();
    let url = format!("http://{addr}{WEBHOOK_PATH}");
    let http = reqwest::Client::new();

    // Unauthorized clicker is denied and the approval stays pending.
    let invoke = |from: &str, data: Value| {
        json!({
            "type": "invoke",
            "name": "adaptiveCard/action",
            "from": {"id": from, "aadObjectId": from, "name": "Clicker"},
            "recipient": {"id": "28:appid"},
            "conversation": {"id": "19:conv@thread.tacv2", "conversationType": "personal", "tenantId": "tenant-1"},
            "value": {"action": {"verb": "hermes_card", "data": data}},
        })
    };
    let denied: Value = http
        .post(&url)
        .header("Authorization", "Bearer GOOD")
        .json(&invoke("aad-evil", action_data.clone()))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        denied["value"].as_str().unwrap().contains("not authorized"),
        "{denied}"
    );
    assert!(registry.get_pending(&request_id).is_some());

    let approved: Value = http
        .post(&url)
        .header("Authorization", "Bearer GOOD")
        .json(&invoke("aad-1", action_data))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let card_response = &approved["value"];
    assert_eq!(card_response["type"], json!("AdaptiveCard"));
    let body = card_response["body"].as_array().unwrap();
    assert!(body.iter().any(|block| {
        block["text"]
            .as_str()
            .is_some_and(|text| text.contains("Approved once"))
    }));
    assert!(card_response.get("actions").is_none());
    assert!(registry.get_pending(&request_id).is_none());

    let answered: Value = http
        .post(&url)
        .header("Authorization", "Bearer GOOD")
        .json(&invoke(
            "aad-1",
            json!({"hermes_action": "clarify_choice", "clarify_id": "clarify-1", "choice_index": 1}),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(answered["value"]["type"], json!("AdaptiveCard"));
    assert!(clarify_registry.get_pending("clarify-1").is_none());
    let repeated: Value = http
        .post(&url)
        .header("Authorization", "Bearer GOOD")
        .json(&invoke(
            "aad-1",
            json!({"hermes_action": "clarify_choice", "clarify_id": "clarify-1", "choice_index": 0}),
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(repeated["value"].as_str().unwrap().contains("expired"));

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    let _ = receiver.try_recv();
}

#[tokio::test]
async fn adaptive_card_actions_default_deny_without_allowlist() {
    let (fake, base) = teams_server().await;
    let platform = Arc::new(
        TeamsPlatform::new(config(&base))
            .unwrap()
            .with_verifier(Arc::new(TestVerifier))
            .with_env(Arc::new(|_| None)),
    );
    assert!(platform.connect().await.unwrap());
    let (sender, _receiver) = mpsc::channel(4);
    let shutdown = CancellationToken::new();
    let task = {
        let platform = platform.clone();
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(sender, shutdown).await })
    };
    let addr = platform.bound_addr().unwrap();
    let response: Value = reqwest::Client::new()
        .post(format!("http://{addr}{WEBHOOK_PATH}"))
        .header("Authorization", "Bearer GOOD")
        .json(&json!({
            "type": "invoke",
            "name": "adaptiveCard/action",
            "from": {"id": "u1", "aadObjectId": "aad-1"},
            "recipient": {"id": "28:appid"},
            "conversation": {"id": "conv", "conversationType": "personal"},
            "value": {"action": {"data": {"hermes_action": "approve_once", "session_key": "s", "request_id": "r"}}},
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        response["value"]
            .as_str()
            .unwrap_or("")
            .contains("TEAMS_ALLOWED_USERS"),
        "{response}"
    );
    let _ = fake;
    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
}

#[tokio::test]
async fn streaming_drafts_create_then_edit_the_same_activity() {
    let (fake, base) = teams_server().await;
    let platform = TeamsPlatform::new(config(&base)).unwrap();
    assert!(platform.capabilities().supports_draft_streaming);
    let first = platform.send_draft("conv1", 7, "partial", None).await;
    assert!(first.success, "{:?}", first.error);
    let created_id = first.message_id.clone().unwrap();
    assert!(created_id.starts_with("act"), "{created_id}");
    let posts = fake.calls_matching("POST", "/conv1/activities");
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].body["text"], json!("partial"));

    let second = platform.send_draft("conv1", 7, "partial plus", None).await;
    assert!(second.success, "{:?}", second.error);
    assert_eq!(second.message_id.as_deref(), Some(created_id.as_str()));
    let put = fake.calls_matching("PUT", "/activities/").pop().unwrap();
    assert!(put.path.ends_with(&created_id));
    assert_eq!(put.body["text"], json!("partial plus"));
    // Same draft id edits in place; a new draft id creates a new activity.
    let third = platform.send_draft("conv1", 8, "fresh", None).await;
    assert!(third.success);
    assert_ne!(third.message_id.as_deref(), Some(created_id.as_str()));
    assert_eq!(fake.calls_matching("POST", "/conv1/activities").len(), 2);

    // A 404 on draft edit drops the stale mapping and posts a fresh activity.
    fake.fail(
        "PUT /teams/v3/conversations/conv1/activities/",
        404,
        json!({"error": {"message": "gone"}}),
        None,
    );
    let recreated = platform.send_draft("conv1", 8, "recreated", None).await;
    assert!(recreated.success, "{:?}", recreated.error);
    assert_eq!(fake.calls_matching("POST", "/conv1/activities").len(), 3);
}
