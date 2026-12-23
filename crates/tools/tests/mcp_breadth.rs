#![forbid(unsafe_code)]

//! Breadth tests for MCP security/lifecycle: paste-redirect OAuth fallback, issuer binding,
//! experimental events/subscriptions, resource updates, and deterministic supervisor
//! keepalive/recycle/parking/circuit-breaker behavior with injectable timers.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use hermes_tools::mcp::{
    AuthorizationPrompt, ClientOptions, EventConsentRequest, FnEventsConsent, MaintenanceAction,
    McpClient, McpServerConnection, McpSupervisor, McpToolSet, OAuthConfig, OAuthToken,
    PasteCallbackFn, SupervisorPolicy, SupervisorState, SupervisorTimers, TokenStorage,
    access_token, discover_metadata, login_authorization_code_with_paste, pkce_s256,
    refresh_server_subscriptions,
};
use serde_json::{Value, json};

fn python() -> Option<String> {
    ["python3", "python"].into_iter().find_map(|name| {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
            .map(|path| path.display().to_string())
    })
}

fn fake_script() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fake_mcp_server.py")
}

fn server_config(
    python: &str,
    script: &Path,
    mode: Option<&str>,
    home: &Path,
    envs: &[(&str, &str)],
) -> hermes_tools::mcp::ServerConfig {
    let mut config = hermes_tools::mcp::ServerConfig::for_command(python);
    config.args = vec![script.display().to_string()];
    if let Some(mode) = mode {
        config
            .env
            .insert("FAKE_MCP_MODE".to_owned(), mode.to_owned());
    }
    for (key, value) in envs {
        config.env.insert((*key).to_owned(), (*value).to_owned());
    }
    config.hermes_home = Some(home.to_path_buf());
    config.connect_timeout = Duration::from_secs(5);
    config.tool_timeout = Duration::from_secs(5);
    config.lifecycle.max_initial_connect_retries = 0;
    config.lifecycle.reconnect_backoff_base = Duration::from_millis(5);
    config.lifecycle.reconnect_backoff_max = Duration::from_millis(10);
    config
}

fn trace_entries(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

// ---------------------------------------------------------------------------
// OAuth paste fallback, issuer validation and issuer-bound refresh tokens
// ---------------------------------------------------------------------------

fn parse_form(body: &str) -> HashMap<String, String> {
    body.split('&')
        .filter_map(|pair| {
            let (key, value) = pair.split_once('=')?;
            Some((percent_decode(key), percent_decode(value)))
        })
        .collect()
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    index += 3;
                } else {
                    out.push(bytes[index]);
                    index += 1;
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[derive(Clone, Default)]
struct PasteAuthState {
    base: Arc<Mutex<String>>,
    challenge: Arc<Mutex<Option<String>>>,
    refresh_valid: Arc<AtomicBool>,
    refresh_calls: Arc<AtomicUsize>,
}

async fn paste_metadata(State(state): State<PasteAuthState>) -> Json<Value> {
    let base = state.base.lock().unwrap().clone();
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/authorize"),
        "token_endpoint": format!("{base}/token"),
        "registration_endpoint": format!("{base}/register"),
        "response_types_supported": ["code"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"]
    }))
}

async fn paste_register(Json(body): Json<Value>) -> Json<Value> {
    Json(json!({
        "client_id": "paste-client",
        "redirect_uris": body["redirect_uris"],
        "grant_types": body["grant_types"],
        "response_types": body["response_types"],
        "token_endpoint_auth_method": "none"
    }))
}

async fn paste_token(State(state): State<PasteAuthState>, body: String) -> Response {
    let form = parse_form(&body);
    let grant = form.get("grant_type").map(String::as_str).unwrap_or("");
    if grant == "authorization_code" {
        if form.get("code").map(String::as_str) != Some("paste-code") {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant"})),
            )
                .into_response();
        }
        let verifier = form.get("code_verifier").cloned().unwrap_or_default();
        let expected = state.challenge.lock().unwrap().clone();
        if expected.as_deref() != Some(pkce_s256(&verifier).as_str()) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant", "error_description": "pkce mismatch"})),
            )
                .into_response();
        }
        return Json(json!({
            "access_token": "paste-access",
            "token_type": "Bearer",
            "refresh_token": "paste-refresh",
            "expires_in": 3600
        }))
        .into_response();
    }
    if grant == "refresh_token" {
        state.refresh_calls.fetch_add(1, Ordering::SeqCst);
        if !state.refresh_valid.load(Ordering::SeqCst) {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({"error": "invalid_grant"})),
            )
                .into_response();
        }
        return Json(json!({
            "access_token": "refreshed-access",
            "token_type": "Bearer",
            "refresh_token": "refreshed-refresh",
            "expires_in": 3600
        }))
        .into_response();
    }
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error": "unsupported_grant_type"})),
    )
        .into_response()
}

async fn spawn_paste_server() -> (String, PasteAuthState) {
    let state = PasteAuthState {
        refresh_valid: Arc::new(AtomicBool::new(true)),
        ..Default::default()
    };
    let app = Router::new()
        .route(
            "/.well-known/oauth-authorization-server",
            get(paste_metadata),
        )
        .route("/register", post(paste_register))
        .route("/token", post(paste_token))
        .route("/authorize", get(|| async { "authorize" }))
        .with_state(state.clone());
    let (sender, receiver) = std::sync::mpsc::channel();
    let thread_state = state.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            *thread_state.base.lock().unwrap() = base.clone();
            sender.send(base).unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    let base = receiver.recv().unwrap();
    (base, state)
}

fn paste_for_state(state: PasteAuthState, tamper_state: bool) -> PasteCallbackFn {
    Arc::new(move |prompt: &AuthorizationPrompt| {
        let url = reqwest::Url::parse(&prompt.authorization_url).unwrap();
        let query: HashMap<String, String> = url.query_pairs().into_owned().collect();
        assert_eq!(
            query.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        *state.challenge.lock().unwrap() = query.get("code_challenge").cloned();
        min_state_update(&query);
        let state_value = if tamper_state {
            "wrong-state".to_owned()
        } else {
            query.get("state").cloned().unwrap()
        };
        let redirect = prompt.redirect_uri.clone();
        Box::pin(async move {
            Ok(Some(format!(
                "{redirect}?code=paste-code&state={state_value}"
            )))
        })
    })
}

fn min_state_update(_query: &HashMap<String, String>) {}

#[tokio::test]
async fn paste_redirect_completes_oauth_and_bad_state_rolls_back() {
    let (base, state) = spawn_paste_server().await;
    let home = tempfile::tempdir().unwrap();
    let storage = TokenStorage::new("paste-srv", Some(home.path()));
    let oauth = OAuthConfig {
        timeout: Some(Duration::from_secs(5)),
        ..Default::default()
    };
    let prompt = Arc::new(|_: &AuthorizationPrompt| Ok(()));
    let outcome = login_authorization_code_with_paste(
        "paste-srv",
        &format!("{base}/mcp"),
        &oauth,
        &storage,
        Some(prompt.clone()),
        Some(paste_for_state(state.clone(), false)),
    )
    .await
    .unwrap();
    assert_eq!(outcome.token.access_token, "paste-access");
    assert_eq!(
        outcome.token.refresh_token.as_deref(),
        Some("paste-refresh")
    );
    assert_eq!(
        storage.load_tokens().unwrap().hermes_issuer.as_deref(),
        Some(base.as_str())
    );

    // Bad pasted state fails closed and leaves no new token state behind.
    let bad_home = tempfile::tempdir().unwrap();
    let bad_storage = TokenStorage::new("paste-bad", Some(bad_home.path()));
    let error = login_authorization_code_with_paste(
        "paste-bad",
        &format!("{base}/mcp"),
        &oauth,
        &bad_storage,
        Some(prompt),
        Some(paste_for_state(state, true)),
    )
    .await
    .unwrap_err();
    assert!(error.contains("state mismatch"), "{error}");
    assert!(!bad_storage.tokens_path().exists());

    // Discovery rejects metadata whose issuer is unrelated to the advertised server.
    let bad_issuer_base = {
        let app = Router::new().route(
            "/.well-known/oauth-authorization-server",
            get(|| async {
                Json(json!({
                    "issuer": "https://evil.example",
                    "token_endpoint": "https://evil.example/token"
                }))
            }),
        );
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let base = format!("http://{}", listener.local_addr().unwrap());
                sender.send(base).unwrap();
                axum::serve(listener, app).await.unwrap();
            });
        });
        receiver.recv().unwrap()
    };
    let client = reqwest::Client::new();
    let error = discover_metadata(
        &client,
        &format!("{bad_issuer_base}/mcp"),
        &OAuthConfig::default(),
        Duration::from_secs(2),
    )
    .await
    .unwrap_err();
    assert!(
        error.contains("no OAuth token endpoint discovered"),
        "{error}"
    );
}

#[tokio::test]
async fn refresh_tokens_are_bound_to_the_granting_issuer() {
    let (base, state) = spawn_paste_server().await;
    let home = tempfile::tempdir().unwrap();
    let storage = TokenStorage::new("bound-srv", Some(home.path()));
    storage
        .save_tokens(&OAuthToken {
            access_token: "old-access".to_owned(),
            refresh_token: Some("old-refresh".to_owned()),
            expires_in: Some(-1),
            hermes_issuer: Some("https://old-issuer.example".to_owned()),
            ..Default::default()
        })
        .unwrap();
    storage
        .save_metadata(&json!({
            "issuer": base,
            "token_endpoint": format!("{base}/token")
        }))
        .unwrap();
    let client = reqwest::Client::new();
    let oauth = OAuthConfig::default();
    let error = access_token(
        &storage,
        &format!("{base}/mcp"),
        &oauth,
        &client,
        Duration::from_secs(5),
        false,
    )
    .await
    .unwrap_err();
    assert!(error.contains("issuer changed"), "{error}");
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 0);
    // Refresh token stripped on disk; access token kept.
    let raw: Value =
        serde_json::from_str(&std::fs::read_to_string(storage.tokens_path()).unwrap()).unwrap();
    assert_eq!(raw["access_token"], json!("old-access"));
    assert!(raw.get("refresh_token").is_none());
    assert!(raw.get("hermes_issuer").is_none());

    // A root trailing slash is the same issuer and refreshes normally.
    let trailing = format!("{base}/");
    storage
        .save_tokens(&OAuthToken {
            access_token: "old-access".to_owned(),
            refresh_token: Some("old-refresh".to_owned()),
            expires_in: Some(-1),
            hermes_issuer: Some(base.clone()),
            ..Default::default()
        })
        .unwrap();
    storage
        .save_metadata(&json!({
            "issuer": trailing,
            "token_endpoint": format!("{base}/token")
        }))
        .unwrap();
    let token = access_token(
        &storage,
        &format!("{base}/mcp"),
        &oauth,
        &client,
        Duration::from_secs(5),
        false,
    )
    .await
    .unwrap();
    assert_eq!(token, "refreshed-access");
    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);
}

// ---------------------------------------------------------------------------
// Events/subscriptions + resource updates
// ---------------------------------------------------------------------------

fn write_webhook_home(home: &Path) {
    std::fs::write(
        home.join("config.yaml"),
        "platforms:\n  webhook:\n    enabled: true\n    extra:\n      public_url: https://hermes.example.com/\n",
    )
    .unwrap();
}

fn event_options(
    approve: Arc<AtomicBool>,
    requests: Arc<Mutex<Vec<EventConsentRequest>>>,
) -> ClientOptions {
    let handler = FnEventsConsent(move |request: &EventConsentRequest| {
        requests.lock().unwrap().push(request.clone());
        approve.load(Ordering::SeqCst)
    });
    ClientOptions {
        events_consent: Some(Arc::new(handler)),
        ..Default::default()
    }
}

#[tokio::test]
async fn events_utilities_are_opt_in_consent_gated_and_persist_routes() {
    let Some(python) = python() else { return };
    let script = fake_script();
    let home = tempfile::tempdir().unwrap();
    write_webhook_home(home.path());
    let trace = home.path().join("trace.jsonl");
    let args = json!({"feed_id": "11111111-1111-4111-8111-111111111111"});

    // Events tools need the explicit opt-in.
    let plain = server_config(
        &python,
        &script,
        Some("events"),
        home.path(),
        &[("FAKE_MCP_TRACE", trace.to_str().unwrap())],
    );
    let mut no_events = McpToolSet::new();
    let names = no_events.connect("plain", &plain).await.unwrap();
    assert!(
        names
            .iter()
            .all(|name| !name.ends_with("list_event_types") && !name.ends_with("subscribe_event")),
        "{names:?}"
    );

    let mut config = plain.clone();
    config.events_enabled = true;
    let approve = Arc::new(AtomicBool::new(false));
    let requests = Arc::new(Mutex::new(Vec::new()));
    let connection = McpServerConnection::connect_with_options(
        "events",
        &config,
        event_options(Arc::clone(&approve), Arc::clone(&requests)),
    )
    .await
    .unwrap();
    let client = connection.client();
    let mut set = McpToolSet::new();
    let names = set.add_connection(connection);
    for expected in [
        "mcp__events__list_event_types",
        "mcp__events__subscribe_event",
        "mcp__events__unsubscribe_event",
    ] {
        assert!(names.contains(&expected.to_owned()), "{names:?}");
    }

    // Paginated events/list.
    let listed = set
        .call("mcp__events__list_event_types", &json!({}))
        .await
        .unwrap();
    let listed: Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(listed["events"].as_array().unwrap().len(), 2);

    // Consent fail-closed.
    let blocked = set
        .call(
            "mcp__events__subscribe_event",
            &json!({"name": "feed.emission.created", "arguments": args}),
        )
        .await
        .unwrap();
    assert!(blocked.contains("did not approve"), "{blocked}");
    assert!(requests.lock().unwrap().len() == 1);
    assert!(!home.path().join("webhook_subscriptions.json").exists());

    // Overlong instructions are refused before asking for approval.
    let before = requests.lock().unwrap().len();
    let too_long = set
        .call(
            "mcp__events__subscribe_event",
            &json!({
                "name": "feed.emission.created",
                "arguments": args,
                "instructions": "a".repeat(2001)
            }),
        )
        .await
        .unwrap();
    assert!(too_long.contains("limited to 2000"), "{too_long}");
    assert_eq!(requests.lock().unwrap().len(), before);

    // Approve and persist route + grant state.
    approve.store(true, Ordering::SeqCst);
    let subscribed = set
        .call(
            "mcp__events__subscribe_event",
            &json!({
                "name": "feed.emission.created",
                "arguments": args,
                "instructions": "Explain the deal.",
                "deliver": "telegram",
                "deliver_chat_id": "-100123"
            }),
        )
        .await
        .unwrap();
    let subscribed: Value = serde_json::from_str(&subscribed).unwrap();
    assert_eq!(
        subscribed["subscribed"]["refreshBefore"],
        json!("2030-01-01T00:00:00Z")
    );
    let routes: Value = serde_json::from_str(
        &std::fs::read_to_string(home.path().join("webhook_subscriptions.json")).unwrap(),
    )
    .unwrap();
    let (route_name, route) = routes.as_object().unwrap().iter().next().unwrap();
    assert!(route_name.starts_with("mcp-events-"));
    assert!(route["secret"].as_str().unwrap().starts_with("whsec_"));
    assert_eq!(route["signature"], json!("generic"));
    assert_eq!(route["deliver"], json!("telegram"));
    assert_eq!(route["mcp_event"]["server"], json!("events"));
    assert_eq!(route["mcp_event"]["arguments"], args);
    let state: Value = serde_json::from_str(
        &std::fs::read_to_string(home.path().join("mcp_event_subscriptions.json")).unwrap(),
    )
    .unwrap();
    let grant = &state[route_name.as_str()];
    assert_eq!(grant["subscription_id"], json!("sub_1"));
    assert_eq!(
        grant["url"],
        json!(format!("https://hermes.example.com/webhooks/{route_name}"))
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for name in ["webhook_subscriptions.json", "mcp_event_subscriptions.json"] {
            assert_eq!(
                std::fs::metadata(home.path().join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600,
                "{name}"
            );
        }
    }
    let trace_lines = trace_entries(&trace);
    let subscribe_call = trace_lines
        .iter()
        .rev()
        .find(|message| message["method"] == json!("events/subscribe"))
        .unwrap();
    assert_eq!(
        subscribe_call["params"]["delivery"]["url"],
        json!(format!("https://hermes.example.com/webhooks/{route_name}"))
    );
    assert_eq!(
        subscribe_call["params"]["delivery"]["secret"],
        route["secret"]
    );
    assert!(subscribe_call["params"].get("cursor").is_none());

    // Resubscribing keeps the route secret, created_at and signature identical.
    let mut routes_mut = routes.clone();
    routes_mut[route_name.as_str()]["created_at"] = json!("2026-01-01T00:00:00Z");
    std::fs::write(
        home.path().join("webhook_subscriptions.json"),
        serde_json::to_vec(&routes_mut).unwrap(),
    )
    .unwrap();
    let resubscribed = set
        .call(
            "mcp__events__subscribe_event",
            &json!({
                "name": "feed.emission.created",
                "arguments": args,
                "instructions": "Explain the deal.",
                "deliver": "telegram",
                "deliver_chat_id": "-100123"
            }),
        )
        .await
        .unwrap();
    assert!(resubscribed.contains("subscribed"), "{resubscribed}");
    let after: Value = serde_json::from_str(
        &std::fs::read_to_string(home.path().join("webhook_subscriptions.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(after, routes_mut);

    // A disabled subscription is not silently re-enabled.
    let mut disabled = after.clone();
    disabled[route_name.as_str()]["enabled"] = json!(false);
    std::fs::write(
        home.path().join("webhook_subscriptions.json"),
        serde_json::to_vec(&disabled).unwrap(),
    )
    .unwrap();
    let trace_before = trace_entries(&trace).len();
    let refused = set
        .call(
            "mcp__events__subscribe_event",
            &json!({"name": "feed.emission.created", "arguments": args}),
        )
        .await
        .unwrap();
    assert!(refused.contains("turned off"), "{refused}");
    assert_eq!(trace_entries(&trace).len(), trace_before);
    std::fs::write(
        home.path().join("webhook_subscriptions.json"),
        serde_json::to_vec(&after).unwrap(),
    )
    .unwrap();

    // Refresh scheduling: fresh connection force resubscribes; routine pass skips.
    let mut failures = std::collections::BTreeMap::new();
    let now = hermes_tools::mcp::events::refresh_due_at(&grant);
    assert!(now > 1790000000.0, "{now}");
    let before_count = trace_entries(&trace)
        .iter()
        .filter(|message| message["method"] == json!("events/subscribe"))
        .count();
    let _ = refresh_server_subscriptions(
        &client,
        "events",
        home.path(),
        Some("https://hermes.example.com"),
        false,
        &mut failures,
        hermes_tools::mcp::oauth::now_unix(),
    )
    .await;
    assert_eq!(
        trace_entries(&trace)
            .iter()
            .filter(|message| message["method"] == json!("events/subscribe"))
            .count(),
        before_count
    );
    let _ = refresh_server_subscriptions(
        &client,
        "events",
        home.path(),
        Some("https://hermes.example.com"),
        true,
        &mut failures,
        hermes_tools::mcp::oauth::now_unix(),
    )
    .await;
    assert_eq!(
        trace_entries(&trace)
            .iter()
            .filter(|message| message["method"] == json!("events/subscribe"))
            .count(),
        before_count + 1
    );

    // Unsubscribe sends the granted URL and drops route + state.
    let unsubscribed = set
        .call(
            "mcp__events__unsubscribe_event",
            &json!({"name": "feed.emission.created", "arguments": args}),
        )
        .await
        .unwrap();
    assert!(unsubscribed.contains("unsubscribed"), "{unsubscribed}");
    let routes_after: Value = serde_json::from_str(
        &std::fs::read_to_string(home.path().join("webhook_subscriptions.json")).unwrap(),
    )
    .unwrap();
    assert!(routes_after.as_object().unwrap().is_empty());
    let state_after: Value = serde_json::from_str(
        &std::fs::read_to_string(home.path().join("mcp_event_subscriptions.json")).unwrap(),
    )
    .unwrap();
    assert!(state_after.as_object().unwrap().is_empty());
    let unsubscribe_call = trace_entries(&trace)
        .into_iter()
        .rev()
        .find(|message| message["method"] == json!("events/unsubscribe"))
        .unwrap();
    assert_eq!(
        unsubscribe_call["params"]["delivery"]["url"],
        json!(format!("https://hermes.example.com/webhooks/{route_name}"))
    );

    // List stops at the page cap and reports truncation.
    let endless_home = tempfile::tempdir().unwrap();
    write_webhook_home(endless_home.path());
    let mut endless = server_config(
        &python,
        &script,
        Some("events"),
        endless_home.path(),
        &[
            ("FAKE_MCP_EVENTS_ENDLESS", "1"),
            ("FAKE_MCP_TRACE", trace.to_str().unwrap()),
        ],
    );
    endless.events_enabled = true;
    let connection = McpServerConnection::connect("endless", &endless)
        .await
        .unwrap();
    let mut endless_set = McpToolSet::new();
    endless_set.add_connection(connection);
    let listed = endless_set
        .call("mcp__endless__list_event_types", &json!({}))
        .await
        .unwrap();
    let listed: Value = serde_json::from_str(&listed).unwrap();
    assert_eq!(listed["events"].as_array().unwrap().len(), 20);
    assert!(listed["truncated"].is_string());
}

#[tokio::test]
async fn event_refresh_removes_terminal_refusals_and_backs_off_transient_failures() {
    let Some(python) = python() else { return };
    let script = fake_script();
    let base_home = tempfile::tempdir().unwrap();
    write_webhook_home(base_home.path());
    let route_name = "mcp-events-terminal";
    let route = json!({
        "description": "MCP event feed.emission.created from events",
        "secret": "whsec_c2VjcmV0LXNlY3JldC1zZWNyZXQtc2VjcmV0LXNlY3JldA==",
        "prompt": "prompt",
        "deliver": "log",
        "created_at": "2026-01-01T00:00:00Z",
        "signature": "generic",
        "mcp_event": {
            "server": "events",
            "name": "feed.emission.created",
            "arguments": {"feed_id": "x"}
        }
    });
    let state = json!({
        route_name: {
            "subscription_id": "sub_old",
            "granted_at": 1000.0,
            "refresh_before": null,
            "url": "https://hermes.example.com/webhooks/old"
        }
    });
    let write_seed = |home: &Path| {
        std::fs::write(
            home.join("webhook_subscriptions.json"),
            serde_json::to_vec(&json!({ route_name: route.clone() })).unwrap(),
        )
        .unwrap();
        std::fs::write(
            home.join("mcp_event_subscriptions.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
    };

    // Terminal refusal (-32024 forbidden) drops the route and its state.
    let refused_home = tempfile::tempdir().unwrap();
    write_webhook_home(refused_home.path());
    write_seed(refused_home.path());
    let refused_config = server_config(
        &python,
        &script,
        Some("events"),
        refused_home.path(),
        &[("FAKE_MCP_EVENTS_REFUSE", "1")],
    );
    let refused_client = McpClient::connect("events", &refused_config).await.unwrap();
    let mut failures = std::collections::BTreeMap::new();
    let _ = refresh_server_subscriptions(
        &refused_client,
        "events",
        refused_home.path(),
        Some("https://hermes.example.com"),
        true,
        &mut failures,
        hermes_tools::mcp::oauth::now_unix(),
    )
    .await;
    let routes: Value = serde_json::from_str(
        &std::fs::read_to_string(refused_home.path().join("webhook_subscriptions.json")).unwrap(),
    )
    .unwrap();
    assert!(routes.as_object().unwrap().is_empty());
    let states: Value = serde_json::from_str(
        &std::fs::read_to_string(refused_home.path().join("mcp_event_subscriptions.json")).unwrap(),
    )
    .unwrap();
    assert!(states.as_object().unwrap().is_empty());

    // Transient failure backs off 30s -> 60s -> 120s.
    let fail_home = tempfile::tempdir().unwrap();
    write_webhook_home(fail_home.path());
    write_seed(fail_home.path());
    let fail_config = server_config(
        &python,
        &script,
        Some("events"),
        fail_home.path(),
        &[("FAKE_MCP_EVENTS_FAIL", "1")],
    );
    let fail_client = McpClient::connect("events", &fail_config).await.unwrap();
    let mut failures = std::collections::BTreeMap::new();
    let mut delays = Vec::new();
    for _ in 0..3 {
        let next_due = refresh_server_subscriptions(
            &fail_client,
            "events",
            fail_home.path(),
            Some("https://hermes.example.com"),
            true,
            &mut failures,
            1000.0,
        )
        .await;
        delays.push(next_due - 1000.0);
    }
    assert_eq!(delays, vec![30.0, 60.0, 120.0]);
    assert!(fail_home.path().join("webhook_subscriptions.json").exists());
}

#[tokio::test]
async fn resource_subscriptions_and_updated_notifications_flow_through() {
    let Some(python) = python() else { return };
    let script = fake_script();
    let home = tempfile::tempdir().unwrap();
    let trace = home.path().join("trace.jsonl");
    let mut config = server_config(
        &python,
        &script,
        Some("events"),
        home.path(),
        &[("FAKE_MCP_TRACE", trace.to_str().unwrap())],
    );
    config.events_enabled = true;
    let client = McpClient::connect("events", &config).await.unwrap();
    let mut notifications = client.subscribe_notifications();
    client.subscribe_resource("files://readme").await.unwrap();
    assert!(
        trace_entries(&trace)
            .iter()
            .any(|message| message["method"] == json!("resources/subscribe")
                && message["params"]["uri"] == json!("files://readme"))
    );
    let _ = client
        .call_tool_rendered("events", "emit_resource_updated", json!({}))
        .await;
    let notification = tokio::time::timeout(Duration::from_secs(2), notifications.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(notification.method, "notifications/resources/updated");
    assert_eq!(notification.params.unwrap()["uri"], json!("files://readme"));
    client.unsubscribe_resource("files://readme").await.unwrap();
    let mut client = client;
    client.shutdown().await;

    // Supervisor watcher bumps the generation on resources/updated.
    let supervisor = McpSupervisor::new();
    supervisor.add_server("events", config);
    let results = supervisor.connect_all(1).await;
    assert!(results[0].1.is_ok(), "{:?}", results);
    let server = supervisor.server("events").unwrap();
    let initial = server.snapshot();
    let _ = supervisor
        .call_tool("events", "emit_resource_updated", json!({}))
        .await
        .unwrap();
    let bumped = supervisor
        .wait_for("events", Duration::from_secs(3), |snapshot| {
            snapshot.generation > initial.generation
        })
        .await;
    assert!(bumped, "{:?}", server.snapshot());
    supervisor.shutdown_all().await;
}

// ---------------------------------------------------------------------------
// Supervisor keepalive / recycle / parking / circuit breaker
// ---------------------------------------------------------------------------

#[derive(Default)]
struct FakeTimers {
    now_ms: AtomicU64,
}

impl FakeTimers {
    fn set(&self, duration: Duration) {
        self.now_ms
            .store(duration.as_millis() as u64, Ordering::SeqCst);
    }
}

impl SupervisorTimers for FakeTimers {
    fn now(&self) -> Duration {
        Duration::from_millis(self.now_ms.load(Ordering::SeqCst))
    }

    fn sleep(
        &self,
        _duration: Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        // Background task stays parked; tests drive `run_maintenance(now)` deterministically.
        Box::pin(std::future::pending())
    }
}

#[tokio::test]
async fn supervisor_keepalive_probes_and_falls_back_when_ping_is_unsupported() {
    let Some(python) = python() else { return };
    let script = fake_script();

    // Successful ping keepalive marks the session proven.
    let home = tempfile::tempdir().unwrap();
    let trace = home.path().join("trace.jsonl");
    let timers = Arc::new(FakeTimers::default());
    let mut config = server_config(
        &python,
        &script,
        None,
        home.path(),
        &[("FAKE_MCP_TRACE", trace.to_str().unwrap())],
    );
    config.lifecycle.keepalive_interval = Some(Duration::from_secs(5));
    let supervisor = McpSupervisor::with_timers(timers.clone());
    supervisor.add_server("keep", config);
    assert!(supervisor.connect("keep").await.is_ok());
    let server = supervisor.server("keep").unwrap();
    assert!(!server.snapshot().session_proven);
    timers.set(Duration::from_secs(5));
    let action = server.run_maintenance(timers.now()).await;
    assert_eq!(action, MaintenanceAction::KeepaliveOk);
    assert!(server.snapshot().session_proven);
    assert!(
        trace_entries(&trace)
            .iter()
            .any(|message| message["method"] == json!("ping"))
    );
    supervisor.shutdown_all().await;

    // Ping unsupported (-32601): latch and fall back to tools/list.
    let fallback_home = tempfile::tempdir().unwrap();
    let fallback_trace = fallback_home.path().join("trace.jsonl");
    let fallback_timers = Arc::new(FakeTimers::default());
    let mut fallback = server_config(
        &python,
        &script,
        None,
        fallback_home.path(),
        &[
            ("FAKE_MCP_PING_MODE", "unsupported"),
            ("FAKE_MCP_TRACE", fallback_trace.to_str().unwrap()),
        ],
    );
    fallback.lifecycle.keepalive_interval = Some(Duration::from_secs(5));
    let supervisor = McpSupervisor::with_timers(fallback_timers.clone());
    supervisor.add_server("fallback", fallback);
    assert!(supervisor.connect("fallback").await.is_ok());
    let server = supervisor.server("fallback").unwrap();
    fallback_timers.set(Duration::from_secs(5));
    let action = server.run_maintenance(fallback_timers.now()).await;
    assert_eq!(action, MaintenanceAction::KeepaliveOk);
    let lists = trace_entries(&fallback_trace)
        .iter()
        .filter(|message| message["method"] == json!("tools/list"))
        .count();
    assert!(lists >= 2, "expected fallback list_tools, got {lists}");
    supervisor.shutdown_all().await;

    // A real ping failure triggers a reconnect.
    let fail_home = tempfile::tempdir().unwrap();
    let fail_timers = Arc::new(FakeTimers::default());
    let mut fail = server_config(
        &python,
        &script,
        None,
        fail_home.path(),
        &[("FAKE_MCP_PING_MODE", "error")],
    );
    fail.lifecycle.keepalive_interval = Some(Duration::from_secs(5));
    let supervisor = McpSupervisor::with_timers(fail_timers.clone());
    supervisor.add_server("fail", fail);
    assert!(supervisor.connect("fail").await.is_ok());
    let server = supervisor.server("fail").unwrap();
    fail_timers.set(Duration::from_secs(5));
    let action = server.run_maintenance(fail_timers.now()).await;
    assert!(
        matches!(action, MaintenanceAction::KeepaliveFailed(_)),
        "{action:?}"
    );
    assert!(server.snapshot().reconnect_attempts >= 1);
    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn supervisor_recycles_idle_stdio_and_revives_lazily() {
    let Some(python) = python() else { return };
    let script = fake_script();
    let home = tempfile::tempdir().unwrap();
    let timers = Arc::new(FakeTimers::default());
    let mut config = server_config(&python, &script, None, home.path(), &[]);
    config.lifecycle.idle_timeout = Some(Duration::from_secs(5));
    let supervisor = McpSupervisor::with_timers(timers.clone());
    supervisor.add_server("idle", config);
    assert!(supervisor.connect("idle").await.is_ok());
    let server = supervisor.server("idle").unwrap();
    timers.set(Duration::from_secs(6));
    let action = server.run_maintenance(timers.now()).await;
    assert_eq!(
        action,
        MaintenanceAction::Recycled("idle_timeout_seconds".to_owned())
    );
    assert_eq!(server.state(), SupervisorState::Dormant);
    assert!(server.snapshot().park_reason.unwrap().contains("recycled"));
    let value = supervisor
        .call_tool("idle", "echo", json!({"text": "after-recycle"}))
        .await
        .unwrap();
    assert_eq!(value["result"], json!("echo:after-recycle"));
    assert_eq!(server.state(), SupervisorState::Connected);
    assert!(server.generation() >= 2);
    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn supervisor_circuit_breaker_blocks_then_allows_half_open_probe() {
    let Some(python) = python() else { return };
    let script = fake_script();
    let home = tempfile::tempdir().unwrap();
    let trace = home.path().join("trace.jsonl");
    let timers = Arc::new(FakeTimers::default());
    let config = server_config(
        &python,
        &script,
        None,
        home.path(),
        &[("FAKE_MCP_TRACE", trace.to_str().unwrap())],
    );
    let supervisor = McpSupervisor::with_timers(timers.clone());
    supervisor.set_policy(SupervisorPolicy {
        circuit_failure_threshold: 1,
        circuit_backoff_base: Duration::from_secs(1),
        circuit_backoff_max: Duration::from_secs(10),
        ..Default::default()
    });
    supervisor.add_server("breaker", config);
    assert!(supervisor.connect("breaker").await.is_ok());
    let server = supervisor.server("breaker").unwrap();
    assert!(
        supervisor
            .call_tool("breaker", "crash", json!({}))
            .await
            .is_err()
    );
    let snapshot = server.snapshot();
    assert!(snapshot.circuit_open_until.is_some(), "{snapshot:?}");
    let trace_before = trace_entries(&trace).len();
    let blocked = supervisor
        .call_tool("breaker", "echo", json!({"text": "blocked"}))
        .await
        .unwrap_err();
    assert!(blocked.contains("circuit breaker open"), "{blocked}");
    assert_eq!(trace_entries(&trace).len(), trace_before);
    // Cooldown elapsed: half-open call succeeds and closes the breaker.
    timers.set(Duration::from_secs(5));
    let value = supervisor
        .call_tool("breaker", "echo", json!({"text": "again"}))
        .await
        .unwrap();
    assert_eq!(value["result"], json!("echo:again"));
    assert!(server.snapshot().circuit_open_until.is_none());
    assert!(server.snapshot().session_proven);
    supervisor.shutdown_all().await;
}

#[tokio::test]
async fn supervisor_parks_on_reconnect_budget_exhaustion_and_self_probes() {
    let Some(python) = python() else { return };
    let home = tempfile::tempdir().unwrap();
    // Local copy of the fake server so the crash tool can delete it, making reconnect fail.
    let script_copy = home.path().join("fake_mcp_server.py");
    std::fs::copy(fake_script(), &script_copy).unwrap();
    let timers = Arc::new(FakeTimers::default());
    let mut config = server_config(
        &python,
        &script_copy,
        None,
        home.path(),
        &[("FAKE_MCP_DELETE_ON_CRASH", script_copy.to_str().unwrap())],
    );
    config.lifecycle.max_initial_connect_retries = 0;
    config.lifecycle.max_reconnect_retries = 0;
    config.lifecycle.reconnect_backoff_base = Duration::from_millis(1);
    config.lifecycle.reconnect_backoff_max = Duration::from_millis(2);
    config.lifecycle.parked_retry_interval = Duration::from_secs(2);
    let supervisor = McpSupervisor::with_timers(timers.clone());
    supervisor.add_server("parked", config);
    assert!(supervisor.connect("parked").await.is_ok());
    let server = supervisor.server("parked").unwrap();
    assert!(
        supervisor
            .call_tool("parked", "crash", json!({}))
            .await
            .is_err()
    );
    let snapshot = server.snapshot();
    assert_eq!(snapshot.state, SupervisorState::Parked, "{snapshot:?}");
    assert!(
        snapshot
            .park_reason
            .as_deref()
            .is_some_and(|reason| reason.contains("reconnect budget")),
        "{snapshot:?}"
    );
    let parked_call = supervisor
        .call_tool("parked", "echo", json!({"text": "no"}))
        .await
        .unwrap_err();
    assert!(parked_call.contains("parked"), "{parked_call}");

    // Backoff probe still fails while the helper is missing.
    timers.set(Duration::from_secs(10));
    let action = server.run_maintenance(timers.now()).await;
    assert!(
        matches!(action, MaintenanceAction::ProbeFailed(_)),
        "{action:?}"
    );
    assert!(server.snapshot().parked_probe_failures >= 1);

    // Restore the helper: the next probe revives the server.
    std::fs::copy(fake_script(), &script_copy).unwrap();
    timers.set(Duration::from_secs(100));
    let action = server.run_maintenance(timers.now()).await;
    assert_eq!(action, MaintenanceAction::Revived);
    assert_eq!(server.snapshot().state, SupervisorState::Connected);
    let value = supervisor
        .call_tool("parked", "echo", json!({"text": "back"}))
        .await
        .unwrap();
    assert_eq!(value["result"], json!("echo:back"));
    supervisor.shutdown_all().await;
}
