#![forbid(unsafe_code)]

//! End-to-end MCP remote transport tests against local fake Streamable HTTP / SSE servers.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{self, StreamExt};
use hermes_tools::mcp::{
    McpClient, McpError, OAuthConfig, ReconnectPolicy, ServerConfig, TokenStorage, proxy_for_url,
    validate_remote_url,
};
use serde_json::{Value, json};
use tokio::sync::broadcast;

#[derive(Clone, Default)]
struct HttpState {
    session: Arc<Mutex<Option<String>>>,
    initialize_count: Arc<AtomicUsize>,
    methods: Arc<Mutex<Vec<String>>>,
    tools_list_sse: bool,
    expected_auth: Option<String>,
}

async fn streamable_handler(
    State(state): State<HttpState>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    if let Some(expected) = &state.expected_auth {
        let seen = headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("");
        if seen != expected {
            return (
                StatusCode::UNAUTHORIZED,
                format!("credentials rejected echo={seen}"),
            )
                .into_response();
        }
    }
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    state.methods.lock().unwrap().push(method.clone());
    if message.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    let id = message["id"].clone();
    if let Some(session) = headers
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        && state.session.lock().unwrap().as_deref() != Some(session)
    {
        return (StatusCode::NOT_FOUND, "Invalid or expired session").into_response();
    }
    match method.as_str() {
        "initialize" => {
            state.initialize_count.fetch_add(1, Ordering::SeqCst);
            let session = format!("sess-{}", state.initialize_count.load(Ordering::SeqCst));
            *state.session.lock().unwrap() = Some(session.clone());
            let body = Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {"listChanged": true}},
                    "serverInfo": {"name": "fake-http", "version": "0.1"}
                }
            }));
            let mut response = body.into_response();
            response
                .headers_mut()
                .insert("mcp-session-id", session.parse().unwrap());
            response
        }
        "tools/list" => {
            let cursor = message.pointer("/params/cursor").and_then(Value::as_str);
            let result = match cursor {
                None => json!({
                    "tools": [
                        {"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"text": {"type": "string"}}}, "annotations": {"readOnlyHint": true}},
                        {"name": "alpha", "description": "Alpha"},
                    ],
                    "nextCursor": "page-2"
                }),
                Some("page-2") => json!({"tools": [{"name": "beta", "description": "Beta"}]}),
                _ => json!({"tools": []}),
            };
            if state.tools_list_sse {
                let payload = json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string();
                let body = format!("event: message\ndata: {payload}\n\n");
                Response::builder()
                    .status(StatusCode::OK)
                    .header("content-type", "text/event-stream")
                    .body(Body::from(body))
                    .unwrap()
            } else {
                Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
            }
        }
        "tools/call" => {
            let name = message
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"content": [{"type": "text", "text": format!("called:{name}")}]}
            }))
            .into_response()
        }
        "ping" => Json(json!({"jsonrpc": "2.0", "id": id, "result": {}})).into_response(),
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "Method not found"}
        }))
        .into_response(),
    }
}

fn spawn_router(app: Router) -> String {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            sender
                .send(format!("http://{}", listener.local_addr().unwrap()))
                .unwrap();
            axum::serve(listener, app).await.unwrap();
        });
    });
    receiver.recv().unwrap()
}

fn streamable_server(state: HttpState) -> (String, HttpState) {
    let app = Router::new()
        .route("/mcp", post(streamable_handler))
        .with_state(state.clone());
    (format!("{}/mcp", spawn_router(app)), state)
}

#[tokio::test]
async fn streamable_http_json_sse_pagination_session_and_tool_call() {
    let state = HttpState {
        tools_list_sse: true,
        expected_auth: Some("Bearer top-secret".to_owned()),
        ..Default::default()
    };
    let (url, state) = streamable_server(state);
    let mut config = ServerConfig::for_url(url);
    config
        .headers
        .insert("Authorization".into(), "Bearer top-secret".into());
    config.headers.insert("X-Custom".into(), "value".into());
    config.connect_timeout = Duration::from_secs(5);
    config.tool_timeout = Duration::from_secs(5);

    let mut client = McpClient::connect("remote", &config).await.unwrap();
    assert_eq!(
        client
            .initialize_result()
            .unwrap()
            .server_info
            .as_ref()
            .unwrap()["name"],
        json!("fake-http")
    );
    let tools = client.list_tools().await.unwrap();
    let names: Vec<&str> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, vec!["echo", "alpha", "beta"]);
    assert!(tools[0].read_only_hint);
    let rendered = client
        .call_tool_rendered("remote", "echo", json!({"text": "hi"}))
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&rendered).unwrap(),
        json!({"result": "called:echo"})
    );
    assert_eq!(client.ping().await.unwrap(), ());
    client.shutdown().await;
    let methods = state.methods.lock().unwrap().clone();
    assert_eq!(methods[0], "initialize");
    assert!(methods.contains(&"notifications/initialized".to_owned()));
    assert_eq!(
        methods
            .iter()
            .filter(|method| method.as_str() == "tools/list")
            .count(),
        2
    );
    assert!(methods.contains(&"tools/call".to_owned()));
}

#[tokio::test]
async fn streamable_http_rejects_plain_html_bad_urls_and_header_injection() {
    let (base, _state) = streamable_server(HttpState::default());
    // Non-MCP endpoint with a credential in the query must fail closed and redact the URL.
    let app = Router::new().route(
        "/html",
        post(|| async {
            (
                StatusCode::OK,
                [("content-type", "text/html")],
                "<html>not mcp</html>",
            )
        }),
    );
    let html_base = spawn_router(app);
    let mut config = ServerConfig::for_url(format!("{html_base}/html?token=SUPERSECRET"));
    config.connect_timeout = Duration::from_secs(5);
    let error = match McpClient::connect("html", &config).await {
        Ok(_) => panic!("HTML endpoint must fail"),
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(
        message.contains("Content-Type") || message.contains("text/html"),
        "{message}"
    );
    assert!(!message.contains("SUPERSECRET"), "{message}");

    for bad in [
        "",
        "ftp://example.test/mcp",
        "not a url",
        "http://:8080",
        "https://x/${MISSING}",
    ] {
        let error = validate_remote_url("srv", bad).unwrap_err();
        assert!(matches!(error, McpError::Config(_)), "{bad}: {error:?}");
        assert!(error.to_string().contains("srv"), "{error}");
    }
    assert_eq!(
        validate_remote_url("srv", "  http://localhost:3000/mcp  ").unwrap(),
        "http://localhost:3000/mcp"
    );

    let mut bad_header = ServerConfig::for_url(format!("{base}/mcp"));
    bad_header
        .headers
        .insert("X-Test".into(), "ok\r\nInjected: yes".into());
    let error = match McpClient::connect("hdr", &bad_header).await {
        Ok(_) => panic!("header injection must fail"),
        Err(error) => error,
    };
    assert!(matches!(error, McpError::Config(_)), "{error:?}");

    let mut missing_header = ServerConfig::for_url(format!("{base}/mcp"));
    missing_header
        .headers
        .insert("Authorization".into(), "Bearer ${MISSING_TOKEN}".into());
    let error = match McpClient::connect("unset", &missing_header).await {
        Ok(_) => panic!("unresolved header placeholder must fail"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("${MISSING_TOKEN}"), "{error}");

    let mut unsupported = ServerConfig::for_url(format!("{base}/mcp"));
    unsupported.transport = Some("websocket".into());
    let error = match McpClient::connect("ws", &unsupported).await {
        Ok(_) => panic!("unknown transport must fail"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("unsupported transport"),
        "{error}"
    );

    let mut bad_auth = ServerConfig::for_url(format!("{base}/mcp"));
    bad_auth.auth = Some("magic".into());
    let error = match McpClient::connect("auth", &bad_auth).await {
        Ok(_) => panic!("unknown auth must fail"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("unsupported auth"), "{error}");
}

#[tokio::test]
async fn streamable_http_redacts_rejected_credentials_and_errors() {
    let state = HttpState {
        expected_auth: Some("Bearer expected-token".to_owned()),
        ..Default::default()
    };
    let (url, _state) = streamable_server(state);
    let mut config = ServerConfig::for_url(format!("{url}?token=QUERYSECRET"));
    config
        .headers
        .insert("Authorization".into(), "Bearer wrong-secret".into());
    let error = match McpClient::connect("authfail", &config).await {
        Ok(_) => panic!("bad credentials must fail"),
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(message.contains("credentials rejected"), "{message}");
    assert!(!message.contains("wrong-secret"), "{message}");
    assert!(!message.contains("QUERYSECRET"), "{message}");
}

#[derive(Clone)]
struct SseState {
    sender: broadcast::Sender<String>,
}

async fn sse_get(State(state): State<SseState>) -> Response {
    let receiver = state.sender.subscribe();
    let first = stream::once(async {
        Ok::<Vec<u8>, std::io::Error>(b"event: endpoint\ndata: /messages?session=s1\n\n".to_vec())
    });
    let tail = stream::unfold(receiver, |mut receiver| async move {
        loop {
            match receiver.recv().await {
                Ok(message) => {
                    return Some((
                        Ok::<Vec<u8>, std::io::Error>(message.into_bytes()),
                        receiver,
                    ));
                }
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Response::builder()
        .status(StatusCode::OK)
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(first.chain(tail)))
        .unwrap()
}

async fn sse_messages(State(state): State<SseState>, Json(message): Json<Value>) -> Response {
    let Some(id) = message.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let reply = match method {
        "initialize" => json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"protocolVersion": "2025-03-26", "capabilities": {"tools": {}}, "serverInfo": {"name": "fake-sse"}}
        }),
        "tools/list" => json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"tools": [{"name": "sse_tool", "description": "SSE tool"}]}
        }),
        "tools/call" => json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"content": [{"type": "text", "text": "sse-called"}]}
        }),
        _ => {
            json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}})
        }
    };
    let _ = state
        .sender
        .send(format!("event: message\ndata: {reply}\n\n"));
    StatusCode::ACCEPTED.into_response()
}

fn sse_server() -> String {
    let (sender, _) = broadcast::channel(64);
    let state = SseState { sender };
    let app = Router::new()
        .route("/sse", get(sse_get))
        .route("/messages", post(sse_messages))
        .with_state(state);
    spawn_router(app)
}

#[tokio::test]
async fn legacy_sse_transport_lists_and_calls_tools() {
    let base = sse_server();
    let mut config = ServerConfig::for_url(format!("{base}/sse"));
    config.transport = Some("sse".into());
    config.connect_timeout = Duration::from_secs(5);
    config.tool_timeout = Duration::from_secs(5);
    let mut client = McpClient::connect("legacy", &config).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "sse_tool");
    let rendered = client
        .call_tool_rendered("legacy", "sse_tool", json!({}))
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&rendered).unwrap(),
        json!({"result": "sse-called"})
    );
    client.shutdown().await;
}

#[tokio::test]
async fn streamable_http_falls_back_to_sse_on_initial_400_family_rejection() {
    let (sender, _) = broadcast::channel(64);
    let state = SseState { sender };
    let app = Router::new()
        .route(
            "/mcp",
            post(|| async { (StatusCode::METHOD_NOT_ALLOWED, "use sse") }).get(sse_get),
        )
        .route("/messages", post(sse_messages))
        .with_state(state);
    let fallback_base = spawn_router(app);
    let mut config = ServerConfig::for_url(format!("{fallback_base}/mcp"));
    config.connect_timeout = Duration::from_secs(5);
    config.tool_timeout = Duration::from_secs(5);
    let mut client = McpClient::connect("fallback", &config).await.unwrap();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools[0].name, "sse_tool");
    client.shutdown().await;
}

fn temp_home() -> tempfile::TempDir {
    tempfile::tempdir().unwrap()
}

#[tokio::test]
async fn oauth_token_store_refreshes_expired_tokens_and_retries_401() {
    let home = temp_home();
    let refresh_calls = Arc::new(AtomicUsize::new(0));
    let token_calls = refresh_calls.clone();
    let app =
        Router::new()
            .route(
                "/token",
                post(move |body: String| {
                    let calls = token_calls.clone();
                    async move {
                        assert!(body.contains("grant_type=refresh_token"), "{body}");
                        assert!(body.contains("refresh_token=ref-old"), "{body}");
                        let count = calls.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "access_token": format!("new-token-{}", count + 1),
                            "token_type": "Bearer",
                            "refresh_token": format!("ref-{}", count + 2),
                            "expires_in": 3600
                        }))
                    }
                }),
            )
            .route(
                "/mcp",
                post(
                    |State(state): State<HttpState>,
                     headers: HeaderMap,
                     Json(message): Json<Value>| async move {
                        let auth = headers
                            .get("authorization")
                            .and_then(|value| value.to_str().ok())
                            .unwrap_or("");
                        if auth != "Bearer new-token-1" {
                            return (StatusCode::UNAUTHORIZED, "bad token").into_response();
                        }
                        streamable_handler(State(state), headers, Json(message)).await
                    },
                ),
            )
            .with_state(HttpState::default());
    let base = spawn_router(app);
    let storage = TokenStorage::new("oauth-srv", Some(home.path()));
    storage
        .save_tokens(&hermes_tools::mcp::OAuthToken {
            access_token: "expired-token".into(),
            refresh_token: Some("ref-old".into()),
            expires_in: Some(-1),
            ..Default::default()
        })
        .unwrap();
    storage
        .save_metadata(&json!({"token_endpoint": format!("{base}/token")}))
        .unwrap();
    let mut config = ServerConfig::for_url(format!("{base}/mcp"));
    config.auth = Some("oauth".into());
    config.hermes_home = Some(home.path().to_path_buf());
    config.oauth = OAuthConfig {
        client_id: Some("client-1".into()),
        client_secret: Some("secret-1".into()),
        ..Default::default()
    };
    config.connect_timeout = Duration::from_secs(5);
    let client = McpClient::connect("oauth-srv", &config).await.unwrap();
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    assert!(client.list_tools().await.unwrap().len() >= 2);
    let stored = storage.load_tokens().unwrap();
    assert_eq!(stored.access_token, "new-token-1");
    assert_eq!(stored.refresh_token.as_deref(), Some("ref-2"));
    assert!(stored.expires_at.is_some());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(storage.tokens_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let dir_mode = std::fs::metadata(storage.tokens_path().parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);
    }
}

#[tokio::test]
async fn oauth_missing_token_fails_closed_and_corrupt_files_are_ignored() {
    let home = temp_home();
    let (url, _state) = streamable_server(HttpState::default());
    let mut config = ServerConfig::for_url(url);
    config.auth = Some("oauth".into());
    config.hermes_home = Some(home.path().to_path_buf());
    let error = match McpClient::connect("missing-oauth", &config).await {
        Ok(_) => panic!("missing OAuth token must fail"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("OAuth token not found"),
        "{error}"
    );

    let storage = TokenStorage::new("corrupt", Some(home.path()));
    std::fs::create_dir_all(storage.tokens_path().parent().unwrap()).unwrap();
    std::fs::write(storage.tokens_path(), "not json").unwrap();
    assert!(storage.load_tokens().is_none());
    std::fs::write(storage.tokens_path(), r#"{"access_token": 42}"#).unwrap();
    assert!(storage.load_tokens().is_none());
    std::fs::write(
        storage.tokens_path(),
        r#"{"access_token": "a", "expires_at": "soon"}"#,
    )
    .unwrap();
    assert!(storage.load_tokens().unwrap().is_expired(100.0, 0.0));
    storage
        .save_metadata(&json!({"token_endpoint": "https://idp.test/token"}))
        .unwrap();
    storage.remove(true);
    assert!(!storage.tokens_path().exists());
    assert!(storage.metadata_path().exists());
}

#[tokio::test]
async fn reconnect_and_initial_retry_controls_work() {
    let state = HttpState::default();
    let (url, state) = streamable_server(state);
    let mut config = ServerConfig::for_url(url);
    config.connect_timeout = Duration::from_secs(5);
    config.tool_timeout = Duration::from_secs(5);
    let mut client = McpClient::connect("reconnect", &config).await.unwrap();
    assert_eq!(state.initialize_count.load(Ordering::SeqCst), 1);
    let init = client.reconnect().await.unwrap();
    assert_eq!(
        init.server_info.as_ref().unwrap()["name"],
        json!("fake-http")
    );
    assert_eq!(state.initialize_count.load(Ordering::SeqCst), 2);
    assert!(!client.is_closed());

    // Retry policy honors configured lifecycle fields.
    config.lifecycle.max_initial_connect_retries = 2;
    config.lifecycle.reconnect_backoff_base = Duration::from_millis(5);
    config.lifecycle.reconnect_backoff_max = Duration::from_millis(10);
    let policy = ReconnectPolicy::from_lifecycle(&config.lifecycle);
    assert_eq!(policy.max_initial_retries, 2);
    assert_eq!(policy.delay(0), Duration::from_millis(5));
    assert_eq!(policy.delay(1), Duration::from_millis(10));
    assert_eq!(policy.delay(5), Duration::from_millis(10));

    // A transiently failing server connects after retries.
    let attempts = Arc::new(AtomicUsize::new(0));
    let attempts_handler = attempts.clone();
    let retry_state = HttpState::default();
    let app = Router::new().route(
        "/mcp",
        post(move |headers: HeaderMap, Json(message): Json<Value>| {
            let attempts = attempts_handler.clone();
            let state = retry_state.clone();
            async move {
                if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (StatusCode::INTERNAL_SERVER_ERROR, "cold start").into_response();
                }
                streamable_handler(State(state), headers, Json(message)).await
            }
        }),
    );
    let retry_base = spawn_router(app);
    let mut retry_config = ServerConfig::for_url(format!("{retry_base}/mcp"));
    retry_config.connect_timeout = Duration::from_secs(5);
    retry_config.lifecycle.max_initial_connect_retries = 2;
    retry_config.lifecycle.reconnect_backoff_base = Duration::from_millis(5);
    retry_config.lifecycle.reconnect_backoff_max = Duration::from_millis(10);
    let client = McpClient::connect_with_retry("retry", &retry_config)
        .await
        .unwrap();
    assert!(attempts.load(Ordering::SeqCst) >= 2);
    assert!(client.list_tools().await.unwrap().len() >= 2);
}

#[tokio::test]
async fn tls_client_cert_and_strict_redirect_and_proxy_validation() {
    let (url, _state) = streamable_server(HttpState::default());
    let mut missing_cert = ServerConfig::for_url(url.clone());
    missing_cert.client_cert = Some("/definitely/missing/client.pem".into());
    let error = match McpClient::connect("cert", &missing_cert).await {
        Ok(_) => panic!("missing cert must fail"),
        Err(error) => error,
    };
    let message = error.to_string();
    assert!(
        message.contains("client_cert") && message.contains("not found"),
        "{message}"
    );

    let dir = temp_home();
    let pem = dir.path().join("client.pem");
    std::fs::write(&pem, "not a pem").unwrap();
    let mut invalid_cert = ServerConfig::for_url(url.clone());
    invalid_cert.client_cert = Some(pem.display().to_string());
    let error = match McpClient::connect("cert", &invalid_cert).await {
        Ok(_) => panic!("invalid cert must fail"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("PEM"), "{error}");

    let target = Router::new().route("/final", get(|| async { "ok" }));
    let target_base = spawn_router(target);
    let redirector = Router::new().route(
        "/redirect",
        post(move || {
            let target = target_base.clone();
            async move {
                (
                    StatusCode::TEMPORARY_REDIRECT,
                    [("location", format!("{target}/final"))],
                )
            }
        }),
    );
    let redirect_base = spawn_router(redirector);
    let mut strict = ServerConfig::for_url(format!("{redirect_base}/redirect"));
    strict.strict_redirect_headers = true;
    let error = match McpClient::connect("strict", &strict).await {
        Ok(_) => panic!("strict cross-origin redirect must fail"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("strict_redirect_headers")
            || error.to_string().contains("redirect"),
        "{error}"
    );

    let parsed = reqwest::Url::parse("https://api.example.test/mcp").unwrap();
    let env = BTreeMap::from([
        (
            "HTTPS_PROXY".to_owned(),
            "http://proxy.internal:8080".to_owned(),
        ),
        ("NO_PROXY".to_owned(), ".internal.test".to_owned()),
    ]);
    assert_eq!(
        proxy_for_url(&parsed, &env).as_deref(),
        Some("http://proxy.internal:8080")
    );
    let loopback = reqwest::Url::parse("http://127.0.0.1:9000/mcp").unwrap();
    assert!(proxy_for_url(&loopback, &env).is_none());
    let bypass = reqwest::Url::parse("https://api.internal.test/mcp").unwrap();
    assert!(proxy_for_url(&bypass, &env).is_none());
}
