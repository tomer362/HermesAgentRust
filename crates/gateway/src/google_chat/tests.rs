use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use ring::rand::SystemRandom;
use ring::signature::{
    RSA_PKCS1_2048_8192_SHA256, RSA_PKCS1_SHA256, RsaKeyPair, RsaPublicKeyComponents,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::*;
use crate::codec::parse_form;
use crate::delivery::DeliveryTarget;

const TEST_KEY_PKCS8_B64: &str = "MIIEvgIBADANBgkqhkiG9w0BAQEFAASCBKgwggSkAgEAAoIBAQDV+PyJ6x75xxLMi2jPmxeLDLZ2uRbsZuYAob0YFB2oP0nxQ8A+2QBxvoeZUKsNNypmewv/Ru0e1bEbei/FpP8jmGpJr2miwOMyFwsqqrDObfuQxw9fBrROuLrTcDkwYP0ZoqTspfYKafs3a1hqt1s/i7sSVmLpF0STrQkX9+MLpx6YRihU6QEf2QF8PnepaA26vV/8S9cXHzJ7MwiBwmqGpD4IXsmpPT/kiQOAf8H6VZTVhol84dRFMMW2CgKaGHJUVxRoZkL+myvJruZ2xZ3i/GxlcsVFn17iCQGU2XYXkZHpvTmx1JLHM7HoYDfuyfRGqwUx8nMXPZG7GKirp6ZJAgMBAAECggEACj1VVoNMMu9SKLw2KpM1M/gKhlFytaLx+E9FJZEW3z2SHAveOBO55/eSdSWNXf9JFejnCNMb11kqFdLJ1PdBp3IsifStRTbeWIAOTn8nIWXVf1brVySSvd6swCATeIt3qUGli1ag2Nw8A6mtLEQ0h2y4Kdc8+gMdSsTh1cYM1TqWeHOQ1gK3xB8oQdC9edm10GyhPA+L76ZZZhYczG+w0fCCQLHU6ujjYH+1GuDr5PqwdGh+FSDVMGqRqMMiBGIOX/czzUbGPH3vQ6eWEVgSoniTnY8vCmS8/Q/TnyhtmWycF/+X5F7nc+Kxyg10OrZDLL9KB2nylCi5+uwMjA55xQKBgQD1352B8yGR8DZCaF/JXBAAUFUaUI2/Co9xTG8GxNVdyZzVjE9UErak9dbS+qEZNHQEEmR+QALtxDU3NYOH0+yvLfsj2QtizAteodAbAvbSfm7+pPPpvkhqRcKYibnZ2wuw2AmW9wr64fxyRZeAj7RpLCvuYSrGP20Zi4tq4DdxXQKBgQDeyQWZQRqRgKfrTQIk4IqgdESrkMhwuEeX2COUejfHKXFC9fZPLv+3Cpr1W3u0wnyeprDJ0zExyJvid+PREnHROoO16c+ZoWAsCfI0H4morX0TdlrFR3w6O8Rn3HMc/klPpLHza4ZT0OD/DKdZWE9S0k0SEI1lC0unAbIjkExd3QKBgQDERr95BnsNAmJ+Ps4Ac4K+jWJygE23bRm3S1nyYF0n4pNVkg2dwtaU9z+H6tWBxnK68WfRtQ3hetk0en7GhnISIjWyl0hUlSiaYbg8Z/BbdtzqYQnp1aH/XDMNDB0WAZvij4OQRSQ5xP9+xXk9Avr1XnKveFfqLKXOV6xzJAx+bQKBgEkzyDEpIS+6FHLOZOv1E9fRHFc7RYE0K+IK1PYOipFYXqzf4MT37nIYe/4uxyEH3qbKosBOMpXnEsGBH0wtQVS8Y1a8ssgKLG2L/xd9XWAdUUG52+2CpaEEzm5KE1DthO00cnxHUmXr9mIXqE1FJRtTmpta8PrIkV0Yw43H9i/JAoGBAL4toFFTMx0YgMgnvw/uj5Zzh/burbGEzH35QC32OT2g+HDdHw3URnArxAJCpL+G/tLRiAKGO2nRPJBEbz2/O0ODeBw3uxc9ptJNaES5cnSMelQEsmzk4gyUUTydtQJ+fTqrxudmmgzfjQePF1ZSHMq+QaF4xqJbPh+iBJRbCt79";
const TEST_JWK_N: &str = "1fj8iese-ccSzItoz5sXiwy2drkW7GbmAKG9GBQdqD9J8UPAPtkAcb6HmVCrDTcqZnsL_0btHtWxG3ovxaT_I5hqSa9posDjMhcLKqqwzm37kMcPXwa0Tri603A5MGD9GaKk7KX2Cmn7N2tYardbP4u7ElZi6RdEk60JF_fjC6cemEYoVOkBH9kBfD53qWgNur1f_EvXFx8yezMIgcJqhqQ-CF7JqT0_5IkDgH_B-lWU1YaJfOHURTDFtgoCmhhyVFcUaGZC_psrya7mdsWd4vxsZXLFRZ9e4gkBlNl2F5GR6b05sdSSxzOx6GA37sn0RqsFMfJzFz2Ruxioq6emSQ";
const TEST_JWK_E: &str = "AQAB";

fn test_private_key_pem() -> String {
    format!("-----BEGIN PRIVATE KEY-----\n{TEST_KEY_PKCS8_B64}\n-----END PRIVATE KEY-----\n")
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

fn sign_jwt(kid: &str, audience: &str, email: &str, issuer: &str, exp_offset: i64) -> String {
    let header = json!({"alg": "RS256", "kid": kid, "typ": "JWT"});
    let now = now_secs();
    let claims = json!({
        "iss": issuer,
        "aud": audience,
        "email": email,
        "sub": "123",
        "iat": now,
        "exp": now + exp_offset,
    });
    let header_b64 = base64_url_safe_no_pad(header.to_string().as_bytes());
    let claims_b64 = base64_url_safe_no_pad(claims.to_string().as_bytes());
    let signing_input = format!("{header_b64}.{claims_b64}");
    let der = base64_decode(TEST_KEY_PKCS8_B64).unwrap();
    let key_pair = RsaKeyPair::from_pkcs8(&der).unwrap();
    let rng = SystemRandom::new();
    let mut signature = vec![0u8; key_pair.public().modulus_len()];
    key_pair
        .sign(
            &RSA_PKCS1_SHA256,
            &rng,
            signing_input.as_bytes(),
            &mut signature,
        )
        .unwrap();
    format!("{signing_input}.{}", base64_url_safe_no_pad(&signature))
}

fn decode_and_verify_jwt(token: &str) -> Value {
    let parts: Vec<&str> = token.split('.').collect();
    assert_eq!(parts.len(), 3, "malformed JWT: {token}");
    let header: Value = serde_json::from_slice(&base64_decode(parts[0]).unwrap()).unwrap();
    let claims: Value = serde_json::from_slice(&base64_decode(parts[1]).unwrap()).unwrap();
    let signature = base64_decode(parts[2]).unwrap();
    let n = base64_decode(TEST_JWK_N).unwrap();
    let e = base64_decode(TEST_JWK_E).unwrap();
    let components = RsaPublicKeyComponents {
        n: n.as_slice(),
        e: e.as_slice(),
    };
    let message = format!("{}.{}", parts[0], parts[1]);
    components
        .verify(&RSA_PKCS1_2048_8192_SHA256, message.as_bytes(), &signature)
        .expect("JWT signature must verify with the test key");
    assert_eq!(header["alg"], json!("RS256"));
    claims
}

#[derive(Clone, Debug)]
struct Call {
    method: String,
    path: String,
    query: String,
    authorization: String,
    body: Value,
    token_form: Option<Vec<(String, String)>>,
}

type Failure = (u16, String, Option<String>);

#[derive(Default)]
struct FakeGoogle {
    calls: Mutex<Vec<Call>>,
    failures: Mutex<VecDeque<Failure>>,
    next_id: AtomicU64,
    token_hits: AtomicU64,
    media_hits: AtomicU64,
}

async fn google_route(
    State(fake): State<Arc<FakeGoogle>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let path = uri.path().to_owned();
    let query = uri.query().unwrap_or("").to_owned();
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let content_type = headers
        .get("content-type")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let body_text = String::from_utf8_lossy(&body).into_owned();
    let (parsed_body, token_form) = if content_type.starts_with("application/x-www-form-urlencoded")
    {
        let pairs = parse_form(&body_text);
        (Value::String(body_text.clone()), Some(pairs))
    } else if body.is_empty() {
        (Value::Null, None)
    } else {
        (serde_json::from_slice(&body).unwrap_or(Value::Null), None)
    };
    fake.calls.lock().unwrap().push(Call {
        method: method.as_str().to_owned(),
        path: path.clone(),
        query: query.clone(),
        authorization: authorization.clone(),
        body: parsed_body.clone(),
        token_form: token_form.clone(),
    });
    if path == "/token" {
        fake.token_hits.fetch_add(1, Ordering::Relaxed);
        let form = token_form.unwrap_or_default();
        let get = |key: &str| {
            form.iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value.as_str())
                .unwrap_or("")
        };
        if get("grant_type") != "urn:ietf:params:oauth:grant-type:jwt-bearer"
            || get("assertion").is_empty()
        {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": "invalid_grant"})),
            )
                .into_response();
        }
        let claims = decode_and_verify_jwt(get("assertion"));
        if claims["iss"] != json!("bot@sa.example") {
            return (
                StatusCode::BAD_REQUEST,
                axum::Json(json!({"error": "unexpected_iss"})),
            )
                .into_response();
        }
        return axum::Json(json!({"access_token": "GTOKEN", "expires_in": 3600})).into_response();
    }
    if path == "/oauth2/v3/certs" {
        return axum::Json(json!({
            "keys": [{
                "kty": "RSA",
                "kid": "test-key-1",
                "alg": "RS256",
                "n": TEST_JWK_N,
                "e": TEST_JWK_E,
            }]
        }))
        .into_response();
    }
    if method == Method::GET && path.starts_with("/v1/media/") {
        fake.media_hits.fetch_add(1, Ordering::Relaxed);
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "application/pdf")
            .body(axum::body::Body::from(b"%PDF-1.4 google chat".to_vec()))
            .unwrap();
    }
    if method == Method::GET && path == "/v1/spaces/S" {
        return axum::Json(json!({"displayName": "Team Space", "spaceType": "SPACE"}))
            .into_response();
    }
    if !authorization.eq("Bearer GTOKEN") {
        return (
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({"error": {"message": "Invalid Credentials"}})),
        )
            .into_response();
    }
    if (method == Method::POST && path.ends_with("/messages")) || method == Method::PATCH {
        let scripted = fake.failures.lock().unwrap().pop_front();
        if let Some((status, message, retry_after)) = scripted {
            let mut response = (
                StatusCode::from_u16(status).unwrap(),
                axum::Json(json!({"error": {"message": message}})),
            )
                .into_response();
            if let Some(retry_after) = retry_after {
                response
                    .headers_mut()
                    .insert("retry-after", retry_after.parse().unwrap());
            }
            return response;
        }
    }
    if method == Method::POST && path.ends_with("/messages") {
        let id = fake.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        let thread = parsed_body
            .get("thread")
            .and_then(|thread| thread.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("spaces/S/threads/TR");
        return axum::Json(json!({
            "name": format!("spaces/S/messages/m{id}"),
            "thread": {"name": thread},
        }))
        .into_response();
    }
    if method == Method::PATCH && path.starts_with("/v1/spaces/S/messages/") {
        return axum::Json(json!({
            "name": path.trim_start_matches("/v1/"),
            "text": parsed_body.get("text"),
        }))
        .into_response();
    }
    if method == Method::DELETE && path.starts_with("/v1/spaces/S/messages/") {
        return axum::Json(json!({})).into_response();
    }
    (
        StatusCode::NOT_FOUND,
        axum::Json(json!({"error": {"message": "not found"}})),
    )
        .into_response()
}

async fn google_server() -> (Arc<FakeGoogle>, String) {
    let fake = Arc::new(FakeGoogle::default());
    let app = Router::new()
        .fallback(any(google_route))
        .with_state(fake.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    (fake, format!("http://{address}"))
}

fn service_account_json(base: &str) -> String {
    json!({
        "client_email": "bot@sa.example",
        "private_key": test_private_key_pem(),
        "private_key_id": "kid-1",
        "token_uri": format!("{base}/token"),
    })
    .to_string()
}

fn base_config(base: &str) -> GoogleChatConfig {
    GoogleChatConfig {
        http_events_url: "https://callback.example/events".to_owned(),
        http_events_audience: "https://callback.example/events".to_owned(),
        http_events_service_account_email: "bot@sa.example".to_owned(),
        service_account_json: service_account_json(base),
        api_base_url: format!("{base}/v1"),
        jwks_url: format!("{base}/oauth2/v3/certs"),
        host: "127.0.0.1".to_owned(),
        port: 0,
        allow_private_urls: true,
        retry_base_delay_ms: 0,
        ..GoogleChatConfig::default()
    }
}

fn allow_all_env() -> AuthzEnv {
    Arc::new(|name: &str| {
        (name == "GOOGLE_CHAT_ALLOW_ALL_USERS" || name == "GATEWAY_ALLOW_ALL_USERS")
            .then(|| "true".to_owned())
    })
}

fn chat_envelope(
    text: &str,
    email: &str,
    message_name: &str,
    thread_name: &str,
    space_type: &str,
    sender_type: &str,
) -> Value {
    json!({
        "chat": {
            "messagePayload": {
                "space": {
                    "name": "spaces/S",
                    "spaceType": space_type,
                    "displayName": "Space",
                },
                "message": {
                    "name": message_name,
                    "sender": {
                        "name": "users/12345",
                        "email": email,
                        "displayName": "Alice",
                        "type": sender_type,
                    },
                    "text": text,
                    "argumentText": text,
                    "thread": {"name": thread_name},
                }
            }
        }
    })
}

#[test]
fn config_parsing_validation_and_registry_wiring() {
    let mut extra = BTreeMap::new();
    extra.insert("project_id".into(), json!("proj"));
    extra.insert(
        "subscription_name".into(),
        json!("projects/proj/subscriptions/sub"),
    );
    extra.insert("service_account_json".into(), json!("/tmp/sa.json"));
    extra.insert("http_events_audience".into(), json!("aud"));
    let env = |name: &str| match name {
        "GOOGLE_CLOUD_PROJECT" => Some("env-proj".to_owned()),
        "GOOGLE_CHAT_SERVICE_ACCOUNT_JSON" => Some("env-sa".to_owned()),
        "GOOGLE_CHAT_HTTP_EVENTS_SERVICE_ACCOUNT_EMAIL" => Some("Bot@Example.COM".to_owned()),
        "GOOGLE_CHAT_HTTP_EVENTS_URL" => Some("https://env.example/events".to_owned()),
        _ => None,
    };
    let parsed = GoogleChatConfig::from_extra(&extra, &env);
    assert_eq!(parsed.project_id, "proj");
    assert_eq!(parsed.subscription_name, "projects/proj/subscriptions/sub");
    assert_eq!(parsed.service_account_json, "/tmp/sa.json");
    assert_eq!(parsed.http_events_audience, "aud");
    assert_eq!(parsed.http_events_service_account_email, "bot@example.com");
    assert!(parsed.configured());
    let (project, subscription) = parsed.validate().unwrap();
    assert_eq!(project, "proj");
    assert_eq!(
        subscription.as_deref(),
        Some("projects/proj/subscriptions/sub")
    );

    let env_only = |name: &str| match name {
        "GOOGLE_CHAT_HTTP_EVENTS_URL" => Some("https://bot.example/events".to_owned()),
        "GOOGLE_CHAT_SERVICE_ACCOUNT_JSON" => Some("{}".to_owned()),
        _ => None,
    };
    let parsed = GoogleChatConfig::from_extra(&BTreeMap::new(), &env_only);
    assert_eq!(parsed.http_events_audience, "https://bot.example/events");
    assert_eq!(parsed.api_base_url, DEFAULT_API_BASE_URL);
    assert_eq!(parsed.webhook_path, DEFAULT_WEBHOOK_PATH);
    assert!(parsed.configured());

    let mut mismatch = parsed.clone();
    mismatch.project_id = "other".to_owned();
    mismatch.subscription_name = "projects/proj/subscriptions/sub".to_owned();
    assert!(mismatch.validate().unwrap_err().contains("does not match"));

    let mut bad_subscription = parsed.clone();
    bad_subscription.subscription_name = "not-a-path".to_owned();
    assert!(
        bad_subscription
            .validate()
            .unwrap_err()
            .contains("SUBSCRIPTION_NAME")
    );

    let mut missing = parsed.clone();
    missing.http_events_url.clear();
    missing.http_events_audience.clear();
    missing.subscription_name.clear();
    missing.project_id = "proj".to_owned();
    assert!(
        missing
            .validate()
            .unwrap_err()
            .contains("SUBSCRIPTION_NAME")
    );

    let mut http = parsed.clone();
    assert_eq!(http.validate().unwrap(), (String::new(), None));
    http.http_events_url = "ftp://bad".to_owned();
    assert!(http.validate().is_err());

    let names = authz_names();
    let mut source = SessionSource::new(PlatformId::new("google_chat"), "spaces/S");
    source.chat_type = ChatType::Group;
    source.user_id = Some("alice@example.com".to_owned());
    let none = |_: &str| None;
    assert!(!crate::authz::is_authorized(&source, &names, None, &none));
    let allowed =
        |name: &str| (name == "GOOGLE_CHAT_ALLOWED_USERS").then(|| "alice@example.com".to_owned());
    assert!(crate::authz::is_authorized(&source, &names, None, &allowed));
    let allow_all = |name: &str| (name == "GOOGLE_CHAT_ALLOW_ALL_USERS").then(|| "true".to_owned());
    assert!(crate::authz::is_authorized(
        &source, &names, None, &allow_all
    ));

    let registry = crate::registry::PlatformRegistry::with_builtin();
    let entry = registry.get("google_chat").unwrap();
    assert_eq!(entry.authz, names);
    assert_eq!(
        entry.required_env,
        vec!["GOOGLE_CHAT_SERVICE_ACCOUNT_JSON".to_owned()]
    );
    let mut block = PlatformConfig {
        enabled: true,
        ..PlatformConfig::default()
    };
    block.extra.insert(
        "http_events_url".into(),
        json!("https://bot.example/events"),
    );
    block
        .extra
        .insert("service_account_json".into(), json!("{}"));
    let adapter = registry.create_adapter("google_chat", &block).unwrap();
    assert_eq!(adapter.id(), PlatformId::new("google_chat"));
    assert_eq!(adapter.capabilities().max_message_length, Some(4000));

    let settings = crate::settings::GatewaySettings::from_config(
        &json!({
            "gateway": {"google_chat": {"project_id": "shorthand"}},
            "platforms": {
                "google_chat": {
                    "enabled": true,
                    "http_events_url": "https://bot.example/events",
                    "service_account_json": "{}"
                }
            }
        }),
        &|_| None,
    );
    let parsed = settings.platform("google_chat").unwrap();
    assert_eq!(parsed.extra["project_id"], json!("shorthand"));

    let known = |name: &str| matches!(name, "google_chat" | "telegram");
    let target = DeliveryTarget::parse("google_chat:spaces/AAAA", None, known);
    assert_eq!(target.platform.as_str(), "google_chat");
    assert_eq!(target.chat_id.as_deref(), Some("spaces/AAAA"));
    assert_eq!(target.to_target_string(), "google_chat:spaces/AAAA");
    let threaded = DeliveryTarget::parse(
        "google_chat:spaces/AAAA:spaces/AAAA/threads/T1",
        None,
        known,
    );
    assert_eq!(threaded.chat_id.as_deref(), Some("spaces/AAAA"));
    assert_eq!(
        threaded.thread_id.as_deref(),
        Some("spaces/AAAA/threads/T1")
    );
}

#[test]
fn formatting_chunking_cards_and_google_hosts() {
    let formatted =
        format_message("## Title\n**bold** ***both*** [text](https://example.test) a\u{200b}b  c");
    assert_eq!(
        formatted,
        "*Title*\n*bold* *_both_* <https://example.test|text> ab c"
    );
    let code = format_message("`**code**` and ```\n**fence**\n```");
    assert_eq!(code, "`**code**` and ```\n**fence**\n```");

    let chunks = chunk_text(&"a".repeat(9000), 4000);
    assert_eq!(chunks.len(), 3);
    assert!(chunks.iter().all(|chunk| chunk.chars().count() <= 4000));
    let multiline = format!("{}\n{}", "a".repeat(2500), "b".repeat(2500));
    let chunks = chunk_text(&multiline, 4000);
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].chars().count(), 2500);
    assert_eq!(chunks[1].chars().count(), 2500);

    let spec = json!({
        "card_id": "c1",
        "header": {
            "title": "Title",
            "subtitle": "Sub",
            "image_url": "https://example.test/i.png"
        },
        "sections": [{
            "header": "Section",
            "widgets": [
                {"type": "text", "text": "**hi**"},
                {"type": "decorated_text", "text": "row", "wrap_text": false, "top_label": "T"},
                {"type": "buttons", "buttons": [{
                    "text": "Go",
                    "action": "act",
                    "parameters": {"b": "2", "a": "1"}
                }]},
                {"type": "selection", "name": "sel", "items": [
                    {"text": "One", "value": "1", "selected": true}
                ]},
                {"type": "image", "image_url": "https://example.test/i.png", "alt_text": "alt"},
                {"type": "divider"}
            ]
        }]
    });
    let card = card_spec_to_cards_v2(&spec).unwrap();
    assert_eq!(card["cardId"], json!("c1"));
    assert_eq!(card["card"]["header"]["title"], json!("Title"));
    assert_eq!(card["card"]["header"]["imageType"], json!("SQUARE"));
    let widgets = &card["card"]["sections"][0]["widgets"];
    assert_eq!(widgets[0]["textParagraph"]["text"], json!("*hi*"));
    assert_eq!(widgets[1]["decoratedText"]["wrapText"], json!(false));
    assert_eq!(widgets[1]["decoratedText"]["topLabel"], json!("T"));
    assert_eq!(
        widgets[2]["buttonList"]["buttons"][0]["onClick"]["action"]["parameters"],
        json!([{"key": "a", "value": "1"}, {"key": "b", "value": "2"}])
    );
    assert_eq!(widgets[3]["selectionInput"]["type"], json!("CHECK_BOX"));
    assert_eq!(widgets[3]["selectionInput"]["label"], json!("sel"));
    assert_eq!(
        widgets[4]["image"]["imageUrl"],
        json!("https://example.test/i.png")
    );
    assert_eq!(widgets[5]["divider"], json!({}));
    assert!(
        card_spec_to_cards_v2(&json!({"sections": []}))
            .unwrap_err()
            .contains("at least one section")
    );
    assert!(
        card_spec_to_cards_v2(&json!({"sections": [{"widgets": [{"type": "bad"}]}]}))
            .unwrap_err()
            .contains("unsupported widget type")
    );

    assert!(is_google_owned_host("https://chat.googleapis.com/v1/x"));
    assert!(is_google_owned_host("https://drive.google.com/file/d/abc"));
    assert!(is_google_owned_host(
        "https://lh3.googleusercontent.com/photo.jpg"
    ));
    assert!(!is_google_owned_host("http://chat.googleapis.com/v1/x"));
    assert!(!is_google_owned_host("https://evil.example/x"));
    assert!(!is_google_owned_host("https://metadata.google.internal/x"));
}

#[tokio::test]
async fn envelope_extraction_normalization_threads_dedup_and_filters() {
    let cfg = GoogleChatConfig {
        http_events_url: "https://callback.example/events".to_owned(),
        http_events_audience: "https://callback.example/events".to_owned(),
        ..GoogleChatConfig::default()
    };
    let platform = GoogleChatPlatform::new(cfg)
        .unwrap()
        .with_access_token("TOKEN")
        .with_env(allow_all_env());

    let envelope = chat_envelope(
        "hello",
        "alice@example.com",
        "spaces/S/messages/M1",
        "spaces/S/threads/T1",
        "DIRECT_MESSAGE",
        "HUMAN",
    );
    assert_eq!(
        extract_message_payload(&envelope, "").unwrap().2,
        "workspace_addons"
    );
    let first = platform.normalize_envelope(&envelope, "").await.unwrap();
    assert_eq!(first.text, "hello");
    assert_eq!(first.source.chat_id, "spaces/S");
    assert_eq!(first.source.chat_type, ChatType::Dm);
    assert_eq!(first.source.user_id.as_deref(), Some("alice@example.com"));
    assert_eq!(first.source.user_name.as_deref(), Some("Alice"));
    assert_eq!(first.source.thread_id, None);
    assert_eq!(first.message_id.as_deref(), Some("spaces/S/messages/M1"));

    // Same thread again in a DM becomes a side-thread and keeps its session isolated.
    let second_envelope = chat_envelope(
        "again",
        "alice@example.com",
        "spaces/S/messages/M2",
        "spaces/S/threads/T1",
        "DIRECT_MESSAGE",
        "HUMAN",
    );
    let second = platform
        .normalize_envelope(&second_envelope, "")
        .await
        .unwrap();
    assert_eq!(
        second.source.thread_id.as_deref(),
        Some("spaces/S/threads/T1")
    );

    // Group spaces always keep the thread id.
    let group_envelope = chat_envelope(
        "group",
        "alice@example.com",
        "spaces/S/messages/M3",
        "spaces/S/threads/T2",
        "SPACE",
        "HUMAN",
    );
    let group = platform
        .normalize_envelope(&group_envelope, "")
        .await
        .unwrap();
    assert_eq!(group.source.chat_type, ChatType::Group);
    assert_eq!(
        group.source.thread_id.as_deref(),
        Some("spaces/S/threads/T2")
    );

    // Slash commands become `/cmd_<id> ...` command events.
    let mut slash_envelope = chat_envelope(
        "go",
        "alice@example.com",
        "spaces/S/messages/M4",
        "spaces/S/threads/T3",
        "SPACE",
        "HUMAN",
    );
    slash_envelope["chat"]["messagePayload"]["message"]["slashCommand"] =
        json!({"commandId": "42"});
    let slash = platform
        .normalize_envelope(&slash_envelope, "")
        .await
        .unwrap();
    assert_eq!(slash.text, "/cmd_42 go");
    assert_eq!(slash.message_type, MessageType::Command);

    // Duplicate message names are dropped; bot senders are dropped.
    let duplicate = chat_envelope(
        "dup",
        "alice@example.com",
        "spaces/S/messages/M1",
        "spaces/S/threads/T1",
        "DIRECT_MESSAGE",
        "HUMAN",
    );
    assert!(platform.normalize_envelope(&duplicate, "").await.is_none());
    let bot = chat_envelope(
        "bot",
        "bot@example.com",
        "spaces/S/messages/M5",
        "spaces/S/threads/T4",
        "DIRECT_MESSAGE",
        "BOT",
    );
    assert!(platform.normalize_envelope(&bot, "").await.is_none());

    // Native Chat API and relay-flat formats normalize; relay bot senders are filtered.
    let native = json!({
        "type": "MESSAGE",
        "space": {"name": "spaces/N", "spaceType": "SPACE"},
        "message": {
            "name": "spaces/N/messages/M1",
            "sender": {"name": "users/1", "email": "bob@example.com", "displayName": "Bob", "type": "HUMAN"},
            "text": "native",
            "thread": {"name": "spaces/N/threads/T1"}
        }
    });
    assert_eq!(
        extract_message_payload(&native, "").unwrap().2,
        "native_chat_api"
    );
    let event = platform.normalize_envelope(&native, "").await.unwrap();
    assert_eq!(event.text, "native");
    let relay = json!({
        "event_type": "MESSAGE",
        "sender_email": "bob@example.com",
        "sender_display_name": "Bob",
        "text": "ping",
        "space_name": "spaces/RELAY",
        "thread_name": "spaces/RELAY/threads/T1",
        "message_name": "spaces/RELAY/messages/M.M",
    });
    assert_eq!(extract_message_payload(&relay, "").unwrap().2, "relay_flat");
    let event = platform.normalize_envelope(&relay, "").await.unwrap();
    assert_eq!(event.text, "ping");
    assert_eq!(event.source.chat_id, "spaces/RELAY");
    let relay_bot = json!({
        "event_type": "MESSAGE",
        "sender_email": "bot@bots.example.com",
        "sender_type": "BOT",
        "text": "reply",
        "space_name": "spaces/RELAY",
        "message_name": "spaces/RELAY/messages/M2",
    });
    assert!(platform.normalize_envelope(&relay_bot, "").await.is_none());

    // Membership caches the bot id and card events are acknowledged without dispatch.
    let membership = json!({
        "chat": {
            "membershipPayload": {
                "space": {"name": "spaces/S"},
                "membership": {"member": {"name": "users/BOT_ID", "type": "BOT"}}
            }
        }
    });
    assert!(
        platform
            .normalize_envelope(&membership, "google.workspace.chat.membership.v1.created")
            .await
            .is_none()
    );
    let card_click = json!({"type": "CARD_CLICKED", "space": {"name": "spaces/S"}});
    assert!(platform.normalize_envelope(&card_click, "").await.is_none());
}

#[tokio::test]
async fn attachment_download_requires_authorization_and_caches() {
    let (fake, base) = google_server().await;
    let profile = tempfile::tempdir().unwrap();
    let platform = GoogleChatPlatform::new(base_config(&base))
        .unwrap()
        .with_access_token("GTOKEN")
        .with_profile(profile.path())
        .with_env(allow_all_env());
    let message = json!({
        "name": "spaces/S/messages/M1",
        "sender": {
            "name": "users/u1",
            "email": "alice@example.com",
            "displayName": "Alice",
            "type": "HUMAN",
        },
        "text": "see file",
        "attachment": [{
            "name": "spaces/S/attachments/abc",
            "contentType": "application/pdf",
            "attachmentDataRef": {"resourceName": "spaces/S/messages/M1/attachments/A1"},
        }],
        "thread": {"name": "spaces/S/threads/T1"},
    });
    let envelope = json!({
        "chat": {
            "messagePayload": {
                "space": {"name": "spaces/S", "spaceType": "SPACE"},
                "message": message,
            }
        }
    });
    let event = platform.normalize_envelope(&envelope, "").await.unwrap();
    assert_eq!(event.media.len(), 1);
    assert_eq!(event.media[0].kind, MessageType::Document);
    assert_eq!(event.media[0].mime_type.as_deref(), Some("application/pdf"));
    let cached = Path::new(&event.media[0].location);
    assert!(cached.is_file());
    assert!(cached.starts_with(profile.path().join("cache/documents")));
    assert_eq!(std::fs::read(cached).unwrap(), b"%PDF-1.4 google chat");
    assert_eq!(fake.media_hits.load(Ordering::Relaxed), 1);

    // Unauthorized senders get no attachment fetch.
    let denied = GoogleChatPlatform::new(base_config(&base))
        .unwrap()
        .with_access_token("GTOKEN")
        .with_profile(profile.path());
    let mut denied_envelope = chat_envelope(
        "see file",
        "eve@example.com",
        "spaces/S/messages/M2",
        "spaces/S/threads/T9",
        "SPACE",
        "HUMAN",
    );
    denied_envelope["chat"]["messagePayload"]["message"]["attachment"] = json!([{
        "name": "spaces/S/attachments/def",
        "contentType": "application/pdf",
        "attachmentDataRef": {"resourceName": "spaces/S/messages/M2/attachments/A2"},
    }]);
    let event = denied
        .normalize_envelope(&denied_envelope, "")
        .await
        .unwrap();
    assert!(event.media.is_empty());
    assert_eq!(fake.media_hits.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn http_webhook_verifies_google_jwt_and_rejects_bad_requests() {
    let (fake, base) = google_server().await;
    let mut cfg = base_config(&base);
    cfg.http_events_url = "https://callback.example/events".to_owned();
    cfg.http_events_audience = "https://callback.example/events".to_owned();
    cfg.http_events_service_account_email = "bot@sa.example".to_owned();
    cfg.jwks_url = format!("{base}/oauth2/v3/certs");
    let platform = Arc::new(
        GoogleChatPlatform::new(cfg)
            .unwrap()
            .with_env(allow_all_env()),
    );
    assert!(platform.connect().await.unwrap());
    let address = platform.bound_addr().unwrap();
    let (inbound_tx, mut inbound_rx) = mpsc::channel(8);
    let shutdown = CancellationToken::new();
    let listen = {
        let platform = Arc::clone(&platform);
        let shutdown = shutdown.clone();
        tokio::spawn(async move { platform.listen(inbound_tx, shutdown).await })
    };
    let url = format!("http://{address}{DEFAULT_WEBHOOK_PATH}");
    let client = reqwest::Client::new();
    let valid_claims = sign_jwt(
        "test-key-1",
        "https://callback.example/events",
        "bot@sa.example",
        "https://accounts.google.com",
        900,
    );

    let response = client
        .post(&url)
        .body(
            chat_envelope(
                "hello",
                "alice@example.com",
                "spaces/S/messages/M1",
                "spaces/S/threads/T1",
                "DIRECT_MESSAGE",
                "HUMAN",
            )
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);

    let response = client
        .post(&url)
        .header("Authorization", "Bearer BAD")
        .body(
            chat_envelope(
                "hello",
                "alice@example.com",
                "spaces/S/messages/M1",
                "spaces/S/threads/T1",
                "DIRECT_MESSAGE",
                "HUMAN",
            )
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);

    let wrong_email = sign_jwt(
        "test-key-1",
        "https://callback.example/events",
        "intruder@example.com",
        "https://accounts.google.com",
        900,
    );
    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {wrong_email}"))
        .body(
            chat_envelope(
                "hello",
                "alice@example.com",
                "spaces/S/messages/M1",
                "spaces/S/threads/T1",
                "DIRECT_MESSAGE",
                "HUMAN",
            )
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 403);

    let wrong_audience = sign_jwt(
        "test-key-1",
        "https://other.example/events",
        "bot@sa.example",
        "https://accounts.google.com",
        900,
    );
    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {wrong_audience}"))
        .body(
            chat_envelope(
                "hello",
                "alice@example.com",
                "spaces/S/messages/M1",
                "spaces/S/threads/T1",
                "DIRECT_MESSAGE",
                "HUMAN",
            )
            .to_string(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 401);

    let body = chat_envelope(
        "hello from http",
        "alice@example.com",
        "spaces/S/messages/M1",
        "spaces/S/threads/T1",
        "DIRECT_MESSAGE",
        "HUMAN",
    )
    .to_string();
    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {valid_claims}"))
        .body(body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let event = tokio::time::timeout(Duration::from_secs(3), inbound_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(event.text, "hello from http");
    assert_eq!(event.source.chat_id, "spaces/S");
    assert_eq!(event.source.user_id.as_deref(), Some("alice@example.com"));

    // Duplicate message name is accepted with 200 but not dispatched again.
    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {valid_claims}"))
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    assert!(inbound_rx.try_recv().is_err());

    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {valid_claims}"))
        .body("{not json")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 400);

    let huge = format!(
        "{{\"padding\":\"{}\"}}",
        "x".repeat(WEBHOOK_MAX_BODY_BYTES + 10)
    );
    let response = client
        .post(&url)
        .header("Authorization", format!("Bearer {valid_claims}"))
        .body(huge)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 413);

    let health: Value = client
        .get(format!("http://{address}/health"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(health["status"], json!("ok"));
    assert_eq!(health["platform"], json!("google_chat"));
    assert!(fake.token_hits.load(Ordering::Relaxed) == 0);

    shutdown.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(2), listen).await;
}

#[tokio::test]
async fn outbound_service_account_api_chunking_cards_edit_and_errors() {
    let (fake, base) = google_server().await;
    let platform = GoogleChatPlatform::new(base_config(&base)).unwrap();

    let result = platform.send("spaces/S", "**hi**", None, None).await;
    assert!(result.success, "{:?}", result.error);
    assert_eq!(result.message_id.as_deref(), Some("spaces/S/messages/m1"));
    let token_calls: Vec<Call> = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.path == "/token")
        .cloned()
        .collect();
    assert_eq!(token_calls.len(), 1);
    let form = token_calls[0].token_form.clone().unwrap();
    let assertion = form
        .iter()
        .find(|(name, _)| name == "assertion")
        .map(|(_, value)| value.as_str())
        .unwrap();
    let claims = decode_and_verify_jwt(assertion);
    assert_eq!(claims["iss"], json!("bot@sa.example"));
    assert_eq!(claims["aud"], json!(format!("{base}/token")));
    assert!(
        claims["scope"]
            .as_str()
            .unwrap()
            .contains("https://www.googleapis.com/auth/chat.bot")
    );
    let message_calls: Vec<Call> = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.method == "POST" && call.path == "/v1/spaces/S/messages")
        .cloned()
        .collect();
    assert_eq!(message_calls.len(), 1);
    assert_eq!(message_calls[0].authorization, "Bearer GTOKEN");
    assert_eq!(message_calls[0].body["text"], json!("*hi*"));
    assert!(message_calls[0].body.get("thread").is_none());

    // Long content is chunked at 4000 characters with continuation ids.
    let long = "x".repeat(4500);
    let result = platform.send("spaces/S", &long, None, None).await;
    assert!(result.success, "{:?}", result.error);
    assert_eq!(result.continuation_message_ids.len(), 1);
    let texts: Vec<String> = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.method == "POST" && call.path == "/v1/spaces/S/messages")
        .skip(1)
        .map(|call| call.body["text"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(texts.len(), 2);
    assert_eq!(texts[0].chars().count(), 4000);
    assert_eq!(texts[1].chars().count(), 500);

    // Thread metadata carries thread.name and the fallback reply option.
    let result = platform
        .send(
            "spaces/S",
            "threaded",
            None,
            Some(&json!({"thread_id": "spaces/S/threads/T1"})),
        )
        .await;
    assert!(result.success);
    let threaded = fake.calls.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        threaded.body["thread"]["name"],
        json!("spaces/S/threads/T1")
    );
    assert!(threaded.query.contains("messageReplyOption="));

    // Transient 500 retries once and succeeds; retry delay is zero in tests.
    fake.failures
        .lock()
        .unwrap()
        .push_back((500, "boom".to_owned(), None));
    let before = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.method == "POST" && call.path == "/v1/spaces/S/messages")
        .count();
    let result = platform.send("spaces/S", "retry", None, None).await;
    assert!(result.success, "{:?}", result.error);
    let after = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.method == "POST" && call.path == "/v1/spaces/S/messages")
        .count();
    assert_eq!(after, before + 2);

    // Edit truncates at the limit and uses updateMask=text.
    let result = platform
        .edit_message("spaces/S", "spaces/S/messages/m1", &"y".repeat(4100))
        .await;
    assert!(result.success, "{:?}", result.error);
    let patch = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|call| call.method == "PATCH")
        .unwrap()
        .clone();
    assert_eq!(patch.path, "/v1/spaces/S/messages/m1");
    assert!(patch.query.contains("updateMask=text"));
    let edited = patch.body["text"].as_str().unwrap();
    assert_eq!(edited.chars().count(), 4000);
    assert!(edited.ends_with('…'));

    assert!(
        platform
            .delete_message("spaces/S", "spaces/S/messages/m1")
            .await
    );
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.method == "DELETE" && call.path == "/v1/spaces/S/messages/m1")
    );

    // Cards v2 posting.
    let spec = json!({
        "card_id": "c1",
        "header": {"title": "Hello"},
        "sections": [{"widgets": [{"type": "text", "text": "**card**"}]}]
    });
    let card = card_spec_to_cards_v2(&spec).unwrap();
    let result = platform.send_card("spaces/S", &card, None).await;
    assert!(result.success, "{:?}", result.error);
    let card_call = fake.calls.lock().unwrap().last().unwrap().clone();
    assert_eq!(card_call.body["cardsV2"][0]["cardId"], json!("c1"));

    // Remote media falls back to a text/URL message; local media explains OAuth fallback.
    let result = platform
        .send_media(
            "spaces/S",
            &MediaAttachment {
                kind: MessageType::Photo,
                location: "https://example.test/pic.png".to_owned(),
                mime_type: Some("image/png".to_owned()),
                file_name: None,
            },
            Some("caption"),
        )
        .await;
    assert!(result.success, "{:?}", result.error);
    assert!(
        fake.calls
            .lock()
            .unwrap()
            .iter()
            .any(|call| call.body["text"] == json!("caption\nhttps://example.test/pic.png"))
    );
    let temporary = tempfile::tempdir().unwrap();
    let local = temporary.path().join("report.pdf");
    std::fs::write(&local, b"%PDF").unwrap();
    let result = platform
        .send_media(
            "spaces/S",
            &MediaAttachment {
                kind: MessageType::Document,
                location: local.to_string_lossy().into_owned(),
                mime_type: Some("application/pdf".to_owned()),
                file_name: None,
            },
            None,
        )
        .await;
    assert!(!result.success);
    assert_eq!(result.error_kind, Some(SendErrorKind::Forbidden));
    assert!(
        result
            .error
            .as_deref()
            .unwrap_or("")
            .contains("requires user OAuth")
    );

    let info = platform.chat_info("spaces/S").await;
    assert_eq!(info["type"], json!("group"));
    assert_eq!(info["name"], json!("Team Space"));

    let invalid = platform.send("not-a-space", "hi", None, None).await;
    assert!(!invalid.success);
    assert_eq!(invalid.error_kind, Some(SendErrorKind::BadFormat));

    // Error mapping on a no-retry platform.
    let error_cfg = GoogleChatConfig {
        max_retries: 1,
        ..base_config(&base)
    };
    let error_platform = GoogleChatPlatform::new(error_cfg).unwrap();
    fake.failures
        .lock()
        .unwrap()
        .push_back((429, "rate limited".to_owned(), Some("5".to_owned())));
    let result = error_platform.send("spaces/S", "rate", None, None).await;
    assert!(!result.success);
    assert_eq!(result.error_kind, Some(SendErrorKind::RateLimited));
    assert_eq!(result.retry_after_secs, Some(5.0));

    fake.failures
        .lock()
        .unwrap()
        .push_back((404, "gone".to_owned(), None));
    let result = error_platform.send("spaces/S", "missing", None, None).await;
    assert!(!result.success);
    assert_eq!(result.error_kind, Some(SendErrorKind::NotFound));

    fake.failures
        .lock()
        .unwrap()
        .push_back((403, "forbidden".to_owned(), None));
    let result = error_platform.send("spaces/S", "denied", None, None).await;
    assert!(!result.success);
    assert_eq!(result.error_kind, Some(SendErrorKind::Forbidden));
    let (code, _, retryable) = error_platform.fatal_error().unwrap();
    assert_eq!(code, "chat_forbidden");
    assert!(!retryable);
}

#[tokio::test]
async fn card_actions_resolve_approval_and_clarify_waiters_with_authz() {
    let (fake, base) = google_server().await;
    let platform = Arc::new(
        GoogleChatPlatform::new(base_config(&base))
            .unwrap()
            .with_access_token("GTOKEN")
            .with_env(Arc::new(|name: &str| {
                (name == "GOOGLE_CHAT_ALLOWED_USERS").then(|| "alice@example.com".to_owned())
            })),
    );
    let approval_registry = Arc::new(crate::approval::ApprovalRegistry::default());
    platform.attach_approval_registry(approval_registry.clone());
    let clarify_registry = Arc::new(crate::clarify::ClarifyRegistry::new());
    platform.attach_clarify_registry(clarify_registry.clone());

    let request_id = approval_registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-g",
        tool_name: "terminal",
        description: "rm -rf /tmp/x",
        allow_once: true,
        allow_session: false,
        allow_permanent: false,
        smart_denied: false,
        authority: crate::approval::ApprovalAuthority::default(),
        source: None,
    });
    let card = crate::approval::ApprovalCard {
        request_id: request_id.clone(),
        session_key: "sess-g".to_owned(),
        command: "rm -rf /tmp/x".to_owned(),
        description: Some("cleanup".to_owned()),
        allow_once: true,
        allow_session: false,
        allow_permanent: false,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    let sent = crate::platform::Platform::send_approval(&*platform, "spaces/S", &card, None).await;
    assert!(sent.success, "{:?}", sent.error);
    let prompt_message = sent.message_id.clone().unwrap();
    let prompt_call = fake.calls.lock().unwrap().last().unwrap().clone();
    let cards = prompt_call.body["cardsV2"].as_array().unwrap();
    assert_eq!(cards[0]["cardId"], json!(format!("approval-{request_id}")));
    let widgets = cards[0]["card"]["sections"][0]["widgets"]
        .as_array()
        .unwrap();
    assert!(
        widgets[0]["textParagraph"]["text"]
            .as_str()
            .unwrap()
            .contains("rm -rf /tmp/x")
    );
    let buttons = widgets[1]["buttonList"]["buttons"].as_array().unwrap();
    assert_eq!(buttons.len(), 2);
    assert_eq!(
        buttons[0]["onClick"]["action"]["function"],
        json!("hermes_approval")
    );

    let waiter = {
        let registry = approval_registry.clone();
        let request_id = request_id.clone();
        tokio::spawn(async move {
            registry
                .wait_for_request(&request_id, Some(Duration::from_secs(2)), None)
                .await
        })
    };
    let click = |email: &str, request_id: &str, choice: &str| {
        json!({
            "type": "CARD_CLICKED",
            "action": {
                "actionMethodName": "hermes_approval",
                "parameters": [
                    {"key": "request_id", "value": request_id},
                    {"key": "choice", "value": choice},
                ],
            },
            "user": {"email": email, "type": "HUMAN"},
            "space": {"name": "spaces/S"},
            "message": {"name": prompt_message},
        })
    };
    let refused = platform
        .handle_card_action(&click("bob@example.com", &request_id, "approve"))
        .await;
    assert!(refused["text"].as_str().unwrap().contains("not authorized"));
    assert!(approval_registry.get_pending(&request_id).is_some());

    let accepted = platform
        .handle_card_action(&click("alice@example.com", &request_id, "approve"))
        .await;
    assert!(accepted["text"].as_str().unwrap().contains("Approved"));
    let outcome = tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        outcome,
        crate::approval::ApprovalWait::Resolved(hermes_runtime::approval::PromptChoice::Once)
    ));
    assert!(approval_registry.get_pending(&request_id).is_none());
    let patch = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|call| call.method == "PATCH")
        .cloned()
        .unwrap();
    assert_eq!(patch.path, format!("/v1/{prompt_message}"));
    assert!(patch.body["text"].as_str().unwrap().contains("Approved"));

    // Clarify card with indexed choices; tapping choice 1 resolves the live waiter.
    clarify_registry.register(
        "cl-g",
        "sess-g",
        "Which environment?",
        Some(vec!["staging".to_owned(), "production".to_owned()]),
        false,
        None,
    );
    let clarify_waiter = {
        let registry = clarify_registry.clone();
        tokio::spawn(async move {
            registry
                .wait_for_response("cl-g", Some(Duration::from_secs(2)), None)
                .await
        })
    };
    let clarify = crate::platform::Platform::send_clarify(
        &*platform,
        "spaces/S",
        "Which environment?",
        &["staging".to_owned(), "production".to_owned()],
        false,
        "cl-g",
        "sess-g",
        None,
    )
    .await;
    assert!(clarify.success, "{:?}", clarify.error);
    let clarify_call = fake.calls.lock().unwrap().last().unwrap().clone();
    let clarify_card = &clarify_call.body["cardsV2"][0];
    assert_eq!(clarify_card["cardId"], json!("clarify-cl-g"));
    let choice_button = clarify_card["card"]["sections"][0]["widgets"][1]["buttonList"]["buttons"]
        .as_array()
        .unwrap()
        .iter()
        .find(|button| {
            button["onClick"]["action"]["parameters"]
                .as_array()
                .unwrap()
                .iter()
                .any(|param| param["key"] == "choice" && param["value"] == "1")
        })
        .cloned()
        .unwrap();
    assert_eq!(
        choice_button["onClick"]["action"]["function"],
        json!("hermes_clarify")
    );
    let response = platform
        .handle_card_action(&json!({
            "type": "CARD_CLICKED",
            "action": {
                "actionMethodName": "hermes_clarify",
                "parameters": [
                    {"key": "clarify_id", "value": "cl-g"},
                    {"key": "choice", "value": "1"},
                ],
            },
            "user": {"email": "alice@example.com"},
            "space": {"name": "spaces/S"},
        }))
        .await;
    assert!(
        response["text"].as_str().unwrap().contains("production"),
        "{response}"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), clarify_waiter)
            .await
            .unwrap()
            .unwrap()
            .as_deref(),
        Some("production")
    );
    assert!(clarify_registry.get_pending("cl-g").is_none());

    // "Other" flips the prompt into text-capture mode and keeps it pending.
    clarify_registry.register(
        "cl-other",
        "sess-g",
        "Pick one",
        Some(vec!["a".to_owned(), "b".to_owned()]),
        false,
        None,
    );
    assert!(
        crate::platform::Platform::send_clarify(
            &*platform,
            "spaces/S",
            "Pick one",
            &["a".to_owned(), "b".to_owned()],
            false,
            "cl-other",
            "sess-g",
            None,
        )
        .await
        .success
    );
    let other = platform
        .handle_card_action(&json!({
            "type": "CARD_CLICKED",
            "action": {
                "actionMethodName": "hermes_clarify",
                "parameters": [
                    {"key": "clarify_id", "value": "cl-other"},
                    {"key": "choice", "value": "__other__"},
                ],
            },
            "user": {"email": "alice@example.com"},
            "space": {"name": "spaces/S"},
        }))
        .await;
    assert!(other["text"].as_str().unwrap().contains("next message"));
    let pending = clarify_registry.get_pending("cl-other").unwrap();
    assert!(pending.awaiting_text);
    clarify_registry.clear_all();

    // Retire patches the stored card with the notice.
    let second = approval_registry.register_pending(crate::approval::NewApproval {
        session_key: "sess-g",
        tool_name: "terminal",
        description: "second",
        allow_once: true,
        allow_session: false,
        allow_permanent: false,
        smart_denied: false,
        authority: crate::approval::ApprovalAuthority::default(),
        source: None,
    });
    let second_card = crate::approval::ApprovalCard {
        request_id: second.clone(),
        session_key: "sess-g".to_owned(),
        command: "second".to_owned(),
        description: None,
        allow_once: true,
        allow_session: false,
        allow_permanent: false,
        smart_denied: false,
        timeout: Duration::from_secs(90),
    };
    assert!(
        crate::platform::Platform::send_approval(&*platform, "spaces/S", &second_card, None)
            .await
            .success
    );
    crate::platform::Platform::retire_approval_card(
        &*platform,
        &second,
        crate::approval::APPROVAL_CANCELLED_NOTICE,
    )
    .await;
    assert!(platform.inner.approval_cards.lock().unwrap().is_empty());
    let last_patch = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|call| call.method == "PATCH")
        .cloned()
        .unwrap();
    assert!(
        last_patch.body["text"]
            .as_str()
            .unwrap()
            .contains(crate::approval::APPROVAL_CANCELLED_NOTICE)
    );
}

#[tokio::test]
async fn streaming_drafts_create_then_patch_the_same_message() {
    let (fake, base) = google_server().await;
    let platform = GoogleChatPlatform::new(base_config(&base))
        .unwrap()
        .with_access_token("GTOKEN");
    assert!(platform.capabilities().supports_draft_streaming);
    let first = platform
        .send_draft("spaces/S", 5, "**partial**", None)
        .await;
    assert!(first.success, "{:?}", first.error);
    let message_id = first.message_id.clone().unwrap();
    assert_eq!(message_id, "spaces/S/messages/m1");
    let posts = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.method == "POST" && call.path == "/v1/spaces/S/messages")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(posts.len(), 1);
    assert_eq!(posts[0].body["text"], json!("*partial*"));

    let second = platform
        .send_draft("spaces/S", 5, "partial plus", None)
        .await;
    assert!(second.success, "{:?}", second.error);
    assert_eq!(second.message_id.as_deref(), Some(message_id.as_str()));
    let patch = fake
        .calls
        .lock()
        .unwrap()
        .iter()
        .rev()
        .find(|call| call.method == "PATCH")
        .cloned()
        .unwrap();
    assert_eq!(patch.path, "/v1/spaces/S/messages/m1");
    assert_eq!(patch.body["text"], json!("partial plus"));
    // New draft id creates a separate message.
    let third = platform.send_draft("spaces/S", 6, "fresh", None).await;
    assert!(third.success);
    assert_ne!(third.message_id.as_deref(), Some(message_id.as_str()));
}
