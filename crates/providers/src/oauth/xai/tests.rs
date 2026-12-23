use super::*;
use axum::extract::{Form, State};
use axum::response::IntoResponse;
use axum::routing::post;
use axum::{Json, Router};
use std::sync::{Arc, Mutex};

type RecordedForms = Arc<Mutex<Vec<Vec<(String, String)>>>>;

#[derive(Clone, Default)]
struct Recorder {
    forms: RecordedForms,
}

async fn device_code(
    State(recorder): State<Recorder>,
    Form(form): Form<Vec<(String, String)>>,
) -> impl IntoResponse {
    recorder.forms.lock().unwrap().push(form);
    Json(json!({
        "device_code": "dev-123",
        "user_code": "ABCD-EFGH",
        "verification_uri": "https://x.ai/device",
        "verification_uri_complete": "https://x.ai/device?code=ABCD-EFGH",
        "expires_in": 30,
        "interval": 1
    }))
}

#[test]
fn endpoint_and_base_url_validation_pins_xai_origin_and_loopback() {
    assert!(validate_oauth_endpoint("https://auth.x.ai/oauth2/token", "token_endpoint").is_ok());
    assert!(validate_oauth_endpoint("https://sub.auth.x.ai/token", "token_endpoint").is_ok());
    assert!(validate_oauth_endpoint("http://127.0.0.1:8080/token", "token_endpoint").is_ok());
    assert!(validate_oauth_endpoint("http://auth.x.ai/token", "token_endpoint").is_err());
    assert!(validate_oauth_endpoint("https://evil.example/token", "token_endpoint").is_err());
    assert!(
        validate_oauth_endpoint("https://user:pass@auth.x.ai/token", "token_endpoint").is_err()
    );
    assert!(
        validate_oauth_endpoint("https://auth.x.ai\\@evil.example/token", "token_endpoint")
            .is_err()
    );
    assert!(validate_oauth_endpoint("not a url", "token_endpoint").is_err());

    assert_eq!(
        validate_inference_base_url("https://api.x.ai/v1/", DEFAULT_BASE_URL),
        "https://api.x.ai/v1"
    );
    assert_eq!(
        validate_inference_base_url("http://127.0.0.1:9/v1", DEFAULT_BASE_URL),
        "http://127.0.0.1:9/v1"
    );
    assert_eq!(
        validate_inference_base_url("https://evil.example/v1", DEFAULT_BASE_URL),
        DEFAULT_BASE_URL
    );
}

#[test]
fn jwt_expiry_and_proactive_skew() {
    // {"exp": 2000000000}
    let token = "eyJhbGciOiJub25lIn0.eyJleHAiOjIwMDAwMDAwMDB9.sig";
    assert_eq!(jwt_exp(token), Some(2_000_000_000.0));
    assert!(!is_expiring_with_skew(token, 120.0, 1_999_999_000.0));
    assert!(is_expiring_with_skew(token, 120.0, 1_999_999_950.0));
    // A JWT with ~15 minutes remaining uses the short 2-minute skew.
    assert_eq!(
        proactive_refresh_skew(token, 2_000_000_000.0 - 900.0),
        120.0
    );
    // Far from expiry keeps the full one-hour skew.
    assert_eq!(
        proactive_refresh_skew(token, 2_000_000_000.0 - 3_600.0),
        REFRESH_SKEW_SECONDS
    );
    assert_eq!(proactive_refresh_skew("opaque", 0.0), REFRESH_SKEW_SECONDS);
}

#[tokio::test]
async fn discovery_device_poll_and_refresh_work_over_loopback() {
    let recorder = Recorder::default();
    let refreshes = Arc::new(Mutex::new(Vec::new()));
    let refresh_state = refreshes.clone();
    let app = Router::new()
        .route(
            "/.well-known/openid-configuration",
            axum::routing::get(|| async { Json(json!({})) }),
        )
        .route("/oauth2/device/code", post(device_code))
        .route(
            "/oauth/token",
            post(move |body: String| {
                let refresh_state = refresh_state.clone();
                async move {
                    if body.contains("refresh_token") {
                        refresh_state.lock().unwrap().push(body.clone());
                        return Json(json!({
                            "access_token": "at-refreshed",
                            "refresh_token": "rt-refreshed",
                            "token_type": "Bearer",
                            "expires_in": 3600
                        }));
                    }
                    Json(json!({
                        "access_token": "at-login",
                        "refresh_token": "rt-login",
                        "token_type": "Bearer",
                        "expires_in": 3600
                    }))
                }
            }),
        )
        .route("/device", post(|| async { Json(json!({})) }))
        .with_state(recorder.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let base = format!("http://{address}");

    // Discovery itself validates endpoints; serve a real document through a second router route.
    let discovery_url = format!("{base}/discovery.json");
    let document_app = Router::new().route(
        "/discovery.json",
        axum::routing::get({
            let base = base.clone();
            move || {
                let base = base.clone();
                async move {
                    Json(json!({
                        "authorization_endpoint": format!("{base}/authorize"),
                        "token_endpoint": format!("{base}/oauth/token"),
                        "device_authorization_endpoint": format!("{base}/oauth2/device/code")
                    }))
                }
            }
        }),
    );
    let doc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let doc_address = doc_listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(doc_listener, document_app).await.unwrap() });
    let discovery_url = discovery_url.replace(&base, &format!("http://{doc_address}"));

    let client = reqwest::Client::new();
    let discovery = discover_with(&client, &discovery_url, 2.0).await.unwrap();
    assert_eq!(discovery.token_endpoint, format!("{base}/oauth/token"));

    let device = request_device_code_with(
        &client,
        &format!("{base}/oauth2/device/code"),
        CLIENT_ID,
        SCOPE,
    )
    .await
    .unwrap();
    assert_eq!(device.user_code, "ABCD-EFGH");
    let forms = recorder.forms.lock().unwrap().clone();
    assert!(forms[0].contains(&("client_id".to_owned(), CLIENT_ID.to_owned())));
    assert!(forms[0].contains(&("scope".to_owned(), SCOPE.to_owned())));

    let tokens = poll_device_token(
        &client,
        &discovery.token_endpoint,
        CLIENT_ID,
        &device.device_code,
        device.expires_in,
        device.interval,
    )
    .await
    .unwrap();
    assert_eq!(tokens["access_token"], "at-login");

    let refreshed = refresh_pure_with(&discovery.token_endpoint, "rt-login", 5.0)
        .await
        .unwrap();
    assert_eq!(refreshed.access_token, "at-refreshed");
    assert_eq!(refreshed.refresh_token, "rt-refreshed");
    assert!(refresh_state_text(&refreshes).contains("refresh_token"));

    let login = XaiLogin {
        access_token: "at-login".into(),
        refresh_token: "rt-login".into(),
        id_token: String::new(),
        expires_in: Some(3600),
        token_type: "Bearer".into(),
        token_endpoint: discovery.token_endpoint.clone(),
        base_url: DEFAULT_BASE_URL.into(),
        last_refresh: "2026-01-01T00:00:00Z".into(),
        source: DEVICE_CODE_SOURCE.into(),
    };
    let credential = pool_credential(&login, "xai-acct".into());
    assert!(is_xai_credential(&credential));
    assert_eq!(credential.auth_type, "oauth");
    assert_eq!(credential.source, DEVICE_CODE_SOURCE);
    assert_eq!(credential.refresh_token.as_deref(), Some("rt-login"));

    let root = tempfile::tempdir().unwrap();
    save_provider_state(root.path(), &login, ActiveMode::Set).unwrap();
    let state = store::load_provider_state(root.path(), "xai-oauth").unwrap();
    assert_eq!(state["tokens"]["access_token"], "at-login");
    assert_eq!(
        state["discovery"]["token_endpoint"],
        discovery.token_endpoint
    );
    assert_eq!(
        store::active_provider(root.path()).as_deref(),
        Some("xai-oauth")
    );
}

fn refresh_state_text(refreshes: &Arc<Mutex<Vec<String>>>) -> String {
    refreshes.lock().unwrap().join("\n")
}
