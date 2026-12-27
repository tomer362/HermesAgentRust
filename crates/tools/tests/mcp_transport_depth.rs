#![forbid(unsafe_code)]

//! Deterministic coverage for remote HTTP/SSE transport depth:
//! Streamable HTTP GET SSE server-initiated sampling/elicitation/unknown requests, legacy SSE
//! auth refresh + reconnect/resume + server requests, protocol version negotiation, progress/
//! cancellation/roots handling, content validation/shaping and the host registry seam.

use std::collections::HashMap;
use std::io;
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
    CallContextSlot, CallToolResult, ClientOptions, ContextProgressHandler, ElicitationResponse,
    FnElicitationHandler, FnProgressHandler, FnRootsProvider, FnSamplingHandler,
    HostInteractiveRegistry, HostSamplingHandler, InMemoryServer, InMemoryTransport, ListedTool,
    McpClient, McpError, McpRoot, McpTool, OAuthConfig, OAuthToken, SamplingRequest,
    SamplingResponse, ServerConfig, SessionInteractiveContext, TokenStorage, ToolFilter, TrustTier,
    adapt_server_tools, builtin_tool_names, validate_sampling_response,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, watch};
use tokio_util::sync::CancellationToken;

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

fn id_key(id: &Value) -> String {
    id.as_str()
        .map(str::to_owned)
        .or_else(|| id.as_u64().map(|value| value.to_string()))
        .unwrap_or_default()
}

fn sse_event(message: &Value) -> String {
    let id = message
        .get("id")
        .and_then(Value::as_u64)
        .map(|id| id.to_string())
        .unwrap_or_else(|| "evt".to_owned());
    format!("id: {id}\nevent: message\ndata: {message}\n\n")
}

async fn wait_flag(rx: &mut watch::Receiver<bool>) {
    let result = tokio::time::timeout(Duration::from_secs(3), rx.wait_for(|value| *value)).await;
    assert!(result.is_ok(), "timed out waiting for fake server flag");
    assert!(result.unwrap().is_ok(), "fake server flag channel closed");
}

async fn wait_reply_raw(
    replies: &Mutex<HashMap<String, Value>>,
    reply_gen: &watch::Sender<u64>,
    key: &str,
) -> Option<Value> {
    let mut rx = reply_gen.subscribe();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(value) = replies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .cloned()
        {
            return Some(value);
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        if tokio::time::timeout(remaining, rx.changed()).await.is_err() {
            return replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(key)
                .cloned();
        }
    }
}

fn bump_reply_gen(reply_gen: &watch::Sender<u64>) {
    let next = *reply_gen.borrow() + 1;
    let _ = reply_gen.send(next);
}

/* ----------------------------- Streamable HTTP depth ----------------------------- */

#[derive(Clone)]
struct DepthState {
    get_connected: Arc<watch::Sender<bool>>,
    events: broadcast::Sender<String>,
    replies: Arc<Mutex<HashMap<String, Value>>>,
    reply_gen: Arc<watch::Sender<u64>>,
    protocol_versions: Arc<Mutex<Vec<(String, String)>>>,
    init_caps: Arc<Mutex<Option<Value>>>,
    session_valid: Arc<Mutex<bool>>,
}

async fn depth_get(State(state): State<DepthState>) -> Response {
    let _ = state.get_connected.send(true);
    let rx = state.events.subscribe();
    let first = stream::once(async { Ok::<Vec<u8>, io::Error>(b": stream-open\n\n".to_vec()) });
    let tail = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(message) => return Some((Ok::<Vec<u8>, io::Error>(message.into_bytes()), rx)),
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

async fn depth_post(
    State(state): State<DepthState>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    let protocol_header = headers
        .get("mcp-protocol-version")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if method.is_empty() {
        if let Some(id) = message.get("id") {
            let key = id_key(id);
            state
                .protocol_versions
                .lock()
                .unwrap()
                .push((format!("response:{key}"), protocol_header));
            state
                .replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key, message.clone());
            bump_reply_gen(&state.reply_gen);
        }
        return StatusCode::ACCEPTED.into_response();
    }
    state
        .protocol_versions
        .lock()
        .unwrap()
        .push((method.clone(), protocol_header));
    if message.get("id").is_none() {
        return StatusCode::ACCEPTED.into_response();
    }
    if let Some(session) = headers
        .get("mcp-session-id")
        .and_then(|value| value.to_str().ok())
        && !*state.session_valid.lock().unwrap()
        && session != "sess-depth"
    {
        return (StatusCode::NOT_FOUND, "Invalid session").into_response();
    }
    let id = message["id"].clone();
    match method.as_str() {
        "initialize" => {
            *state.init_caps.lock().unwrap() = message.pointer("/params/capabilities").cloned();
            *state.session_valid.lock().unwrap() = true;
            let mut response = Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "depth-http", "version": "1"}
                }
            }))
            .into_response();
            response
                .headers_mut()
                .insert("mcp-session-id", "sess-depth".parse().unwrap());
            response
        }
        "ping" => Json(json!({"jsonrpc": "2.0", "id": id, "result": {}})).into_response(),
        "tools/list" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"tools": [
                {"name": "sample", "description": "sample"},
                {"name": "elicit", "description": "elicit"},
                {"name": "unknown", "description": "unknown"}
            ]}
        }))
        .into_response(),
        "tools/call" => {
            let name = message
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let text = match name.as_str() {
                "sample" => {
                    let _ = state.events.send(sse_event(&json!({
                        "jsonrpc": "2.0",
                        "id": 7001,
                        "method": "sampling/createMessage",
                        "params": {
                            "messages": [{"role": "user", "content": {"type": "text", "text": "hello"}}],
                            "maxTokens": 16,
                            "systemPrompt": "be brief"
                        }
                    })));
                    match wait_reply_raw(&state.replies, &state.reply_gen, "7001").await {
                        Some(reply) if reply.get("result").is_some() => format!(
                            "sampled-ok:{}:{}",
                            reply["result"]["model"].as_str().unwrap_or(""),
                            reply["result"]["content"]["text"].as_str().unwrap_or("")
                        ),
                        Some(reply) => format!("sampled-error:{}", reply["error"]["code"]),
                        None => "sampled-timeout".to_owned(),
                    }
                }
                "elicit" => {
                    let _ = state.events.send(sse_event(&json!({
                        "jsonrpc": "2.0",
                        "id": 7002,
                        "method": "elicitation/create",
                        "params": {
                            "mode": "form",
                            "message": "Approve? token=secret",
                            "requestedSchema": {
                                "type": "object",
                                "properties": {"approved": {"type": "boolean"}},
                                "required": ["approved"]
                            }
                        }
                    })));
                    match wait_reply_raw(&state.replies, &state.reply_gen, "7002").await {
                        Some(reply) if reply.get("result").is_some() => format!(
                            "elicit-ok:{}:{}",
                            reply["result"]["action"].as_str().unwrap_or(""),
                            reply["result"]["content"]["approved"]
                        ),
                        Some(reply) => format!("elicit-error:{}", reply["error"]["code"]),
                        None => "elicit-timeout".to_owned(),
                    }
                }
                "unknown" => {
                    let _ = state.events.send(sse_event(&json!({
                        "jsonrpc": "2.0",
                        "id": 7003,
                        "method": "custom/unknown",
                        "params": {}
                    })));
                    match wait_reply_raw(&state.replies, &state.reply_gen, "7003").await {
                        Some(reply) => format!("unknown-code:{}", reply["error"]["code"]),
                        None => "unknown-timeout".to_owned(),
                    }
                }
                _ => "unknown-tool".to_owned(),
            };
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"content": [{"type": "text", "text": text}]}
            }))
            .into_response()
        }
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "Method not found"}
        }))
        .into_response(),
    }
}

async fn depth_delete() -> StatusCode {
    StatusCode::OK
}

#[tokio::test]
async fn streamable_http_get_stream_routes_sampling_elicitation_and_fails_closed() {
    let (events, _) = broadcast::channel(64);
    let state = DepthState {
        get_connected: Arc::new(watch::channel(false).0),
        events,
        replies: Arc::new(Mutex::new(HashMap::new())),
        reply_gen: Arc::new(watch::channel(0).0),
        protocol_versions: Arc::new(Mutex::new(Vec::new())),
        init_caps: Arc::new(Mutex::new(None)),
        session_valid: Arc::new(Mutex::new(false)),
    };
    let mut get_rx = state.get_connected.subscribe();
    let app = Router::new()
        .route("/mcp", get(depth_get).post(depth_post).delete(depth_delete))
        .with_state(state.clone());
    let base = spawn_router(app);
    let mut config = ServerConfig::for_url(format!("{base}/mcp"));
    config.connect_timeout = Duration::from_secs(3);
    config.tool_timeout = Duration::from_secs(5);
    let options = ClientOptions {
        sampling: Some(Arc::new(FnSamplingHandler(|request| {
            assert_eq!(request.system_prompt.as_deref(), Some("be brief"));
            Ok(SamplingResponse::text("from-http", "http-model"))
        }))),
        elicitation: Some(Arc::new(FnElicitationHandler(|request| {
            assert!(!request.message.contains("secret"));
            Ok(ElicitationResponse::accept(json!({"approved": true})))
        }))),
        ..Default::default()
    };
    let mut client = McpClient::connect_with_options("depth", &config, options)
        .await
        .unwrap();
    assert_eq!(client.protocol_version(), Some("2025-06-18"));
    assert_eq!(client.server_info().unwrap()["name"], json!("depth-http"));
    wait_flag(&mut get_rx).await;
    let caps = state.init_caps.lock().unwrap().clone().unwrap();
    assert_eq!(caps["sampling"], json!({}));
    assert_eq!(caps["elicitation"], json!({}));
    assert!(caps.get("roots").is_none());

    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 3);

    let sampled = client
        .call_tool_rendered("depth", "sample", json!({}))
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&sampled).unwrap(),
        json!({"result": "sampled-ok:http-model:from-http"})
    );
    let elicited = client
        .call_tool_rendered("depth", "elicit", json!({}))
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&elicited).unwrap(),
        json!({"result": "elicit-ok:accept:true"})
    );
    let unknown = client
        .call_tool_rendered("depth", "unknown", json!({}))
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&unknown).unwrap(),
        json!({"result": "unknown-code:-32601"})
    );
    // The negotiated protocol version is sent on every later request and on server-request replies.
    let versions = state.protocol_versions.lock().unwrap().clone();
    let initialize = versions
        .iter()
        .find(|(method, _)| method == "initialize")
        .unwrap();
    assert_eq!(initialize.1, "2025-03-26");
    for (method, header) in &versions {
        if method == "initialize" {
            continue;
        }
        assert_eq!(header, "2025-06-18", "wrong protocol header for {method}");
    }
    client.shutdown().await;
}

/* ----------------------------- Legacy SSE depth ----------------------------- */

#[derive(Clone)]
struct SseDepthState {
    required_token: Arc<Mutex<String>>,
    token_calls: Arc<AtomicUsize>,
    get_count: Arc<AtomicUsize>,
    last_event_ids: Arc<Mutex<Vec<Option<String>>>>,
    resumed: Arc<watch::Sender<bool>>,
    events: broadcast::Sender<String>,
    replies: Arc<Mutex<HashMap<String, Value>>>,
    reply_gen: Arc<watch::Sender<u64>>,
}

async fn sse_depth_token(State(state): State<SseDepthState>) -> Json<Value> {
    state.token_calls.fetch_add(1, Ordering::SeqCst);
    Json(json!({
        "access_token": "fresh-token",
        "token_type": "Bearer",
        "refresh_token": "ref-2",
        "expires_in": 3600
    }))
}

async fn sse_depth_get(State(state): State<SseDepthState>, headers: HeaderMap) -> Response {
    let required = state.required_token.lock().unwrap().clone();
    let auth = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if auth != format!("Bearer {required}") {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let last = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    state.last_event_ids.lock().unwrap().push(last);
    let count = state.get_count.fetch_add(1, Ordering::SeqCst) + 1;
    if count == 1 {
        let body = format!(
            "event: endpoint\ndata: /messages?session=s1\n\nid: 10\nevent: message\ndata: {}\n\n",
            json!({"jsonrpc": "2.0", "method": "notifications/message", "params": {"level": "info", "data": "hello"}})
        );
        return Response::builder()
            .status(StatusCode::OK)
            .header("content-type", "text/event-stream")
            .body(Body::from(body))
            .unwrap();
    }
    let _ = state.resumed.send(true);
    let first = stream::once(async {
        Ok::<Vec<u8>, io::Error>(b"event: endpoint\ndata: /messages?session=s2\n\n".to_vec())
    });
    let rx = state.events.subscribe();
    let tail = stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(message) => return Some((Ok::<Vec<u8>, io::Error>(message.into_bytes()), rx)),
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

async fn sse_depth_messages(
    State(state): State<SseDepthState>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    let required = state.required_token.lock().unwrap().clone();
    let auth = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if auth != format!("Bearer {required}") {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if method.is_empty() {
        if let Some(id) = message.get("id") {
            let key = id_key(id);
            state
                .replies
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(key, message.clone());
            bump_reply_gen(&state.reply_gen);
        }
        return StatusCode::ACCEPTED.into_response();
    }
    let Some(id) = message.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    match method.as_str() {
        "initialize" => {
            let _ = state.events.send(sse_event(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "depth-sse"}
                }
            })));
        }
        "tools/list" => {
            let _ = state.events.send(sse_event(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"tools": [{"name": "sample", "description": "sample over sse"}]}
            })));
        }
        "tools/call" => {
            let name = message
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or("");
            let text = if name == "sample" {
                let _ = state.events.send(sse_event(&json!({
                    "jsonrpc": "2.0",
                    "id": 8001,
                    "method": "sampling/createMessage",
                    "params": {
                        "messages": [{"role": "user", "content": {"type": "text", "text": "over sse"}}],
                        "maxTokens": 8
                    }
                })));
                match wait_reply_raw(&state.replies, &state.reply_gen, "8001").await {
                    Some(reply) if reply.get("result").is_some() => format!(
                        "sse-sampled:{}",
                        reply["result"]["content"]["text"].as_str().unwrap_or("")
                    ),
                    Some(reply) => format!("sse-error:{}", reply["error"]["code"]),
                    None => "sse-timeout".to_owned(),
                }
            } else {
                "unknown".to_owned()
            };
            let _ = state.events.send(sse_event(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {"content": [{"type": "text", "text": text}]}
            })));
        }
        "ping" => {
            let _ = state.events.send(sse_event(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {}
            })));
        }
        _ => {
            let _ = state.events.send(sse_event(&json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": {"code": -32601, "message": "Method not found"}
            })));
        }
    }
    StatusCode::ACCEPTED.into_response()
}

fn sse_depth_router(state: SseDepthState) -> String {
    let app = Router::new()
        .route("/sse", get(sse_depth_get))
        .route("/messages", post(sse_depth_messages))
        .route("/token", post(sse_depth_token))
        .with_state(state);
    spawn_router(app)
}

#[tokio::test]
async fn legacy_sse_resumes_with_last_event_id_refreshes_auth_and_routes_server_requests() {
    let home = tempfile::tempdir().unwrap();
    let (events, _) = broadcast::channel(64);
    let state = SseDepthState {
        required_token: Arc::new(Mutex::new("old-token".to_owned())),
        token_calls: Arc::new(AtomicUsize::new(0)),
        get_count: Arc::new(AtomicUsize::new(0)),
        last_event_ids: Arc::new(Mutex::new(Vec::new())),
        resumed: Arc::new(watch::channel(false).0),
        events,
        replies: Arc::new(Mutex::new(HashMap::new())),
        reply_gen: Arc::new(watch::channel(0).0),
    };
    let mut resumed_rx = state.resumed.subscribe();
    let base = sse_depth_router(state.clone());
    let storage = TokenStorage::new("depth-sse", Some(home.path()));
    storage
        .save_tokens(&OAuthToken {
            access_token: "old-token".into(),
            refresh_token: Some("ref-1".into()),
            expires_in: Some(3600),
            ..Default::default()
        })
        .unwrap();
    storage
        .save_metadata(&json!({"token_endpoint": format!("{base}/token")}))
        .unwrap();
    let mut config = ServerConfig::for_url(format!("{base}/sse"));
    config.transport = Some("sse".into());
    config.auth = Some("oauth".into());
    config.hermes_home = Some(home.path().to_path_buf());
    config.oauth = OAuthConfig {
        client_id: Some("client-1".into()),
        client_secret: Some("secret-1".into()),
        ..Default::default()
    };
    config.connect_timeout = Duration::from_secs(3);
    config.tool_timeout = Duration::from_secs(5);
    let options = ClientOptions {
        sampling: Some(Arc::new(FnSamplingHandler(|_| {
            Ok(SamplingResponse::text("sse-response", "sse-model"))
        }))),
        ..Default::default()
    };
    let mut client = McpClient::connect_with_options("depth-sse", &config, options)
        .await
        .unwrap();
    wait_flag(&mut resumed_rx).await;
    let ids = state.last_event_ids.lock().unwrap().clone();
    assert_eq!(ids[0], None);
    assert_eq!(ids[1].as_deref(), Some("10"));

    // Rotate the server's accepted token after connect; the next POST 401s and transparently
    // refreshes once via the OAuth token endpoint.
    *state.required_token.lock().unwrap() = "fresh-token".to_owned();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name, "sample");
    assert_eq!(state.token_calls.load(Ordering::SeqCst), 1);
    let stored = storage.load_tokens().unwrap();
    assert_eq!(stored.access_token, "fresh-token");
    assert_eq!(stored.refresh_token.as_deref(), Some("ref-2"));

    let sampled = client
        .call_tool_rendered("depth-sse", "sample", json!({}))
        .await;
    assert_eq!(
        serde_json::from_str::<Value>(&sampled).unwrap(),
        json!({"result": "sse-sampled:sse-response"})
    );
    assert_eq!(state.token_calls.load(Ordering::SeqCst), 1);
    client.shutdown().await;
}

/* ----------------------------- Protocol negotiation (in-memory) ----------------------------- */

fn mem_config() -> ServerConfig {
    let mut config = ServerConfig::for_command("in-memory");
    config.connect_timeout = Duration::from_secs(2);
    config.tool_timeout = Duration::from_secs(2);
    config
}

async fn recv_json(server: &InMemoryServer) -> Value {
    tokio::time::timeout(Duration::from_secs(2), server.recv_json())
        .await
        .expect("timed out waiting for client frame")
        .expect("client closed before sending frame")
}

fn respond(server: &InMemoryServer, request: &Value, result: Value) {
    server.send_json(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": result
    }));
}

#[tokio::test]
async fn protocol_negotiation_auto_stateless_and_legacy_fallback() {
    // auto: initialize rejected with -32022 -> server/discover succeeds; no initialized notification.
    let (transport, server) = InMemoryTransport::pair();
    let task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            let init = recv_json(&server).await;
            assert_eq!(init["method"], "initialize");
            assert_eq!(init["params"]["protocolVersion"], "2025-03-26");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "error": {"code": -32022, "message": "Unsupported protocol version"}
            }));
            let discover = recv_json(&server).await;
            assert_eq!(discover["method"], "server/discover");
            respond(
                &server,
                &discover,
                json!({
                    "protocolVersion": "2026-07-28",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "modern"}
                }),
            );
            let list = recv_json(&server).await;
            assert_eq!(list["method"], "tools/list");
            respond(&server, &list, json!({"tools": []}));
            server.close();
        }
    });
    let client = McpClient::connect_with_transport(
        "auto",
        &mem_config(),
        transport,
        ClientOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(client.protocol_version(), Some("2026-07-28"));
    assert_eq!(client.server_info().unwrap()["name"], json!("modern"));
    client.list_tools().await.unwrap();
    task.await.unwrap();

    // stateless: server/discover is probed first.
    let (transport, server) = InMemoryTransport::pair();
    let task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            let discover = recv_json(&server).await;
            assert_eq!(discover["method"], "server/discover");
            respond(
                &server,
                &discover,
                json!({
                    "protocolVersion": "2026-07-28",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "stateless"}
                }),
            );
            let list = recv_json(&server).await;
            assert_eq!(list["method"], "tools/list");
            respond(&server, &list, json!({"tools": []}));
            server.close();
        }
    });
    let mut config = mem_config();
    config.protocol = "stateless".into();
    let client = McpClient::connect_with_transport(
        "stateless",
        &config,
        transport,
        ClientOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(client.protocol_version(), Some("2026-07-28"));
    client.list_tools().await.unwrap();
    task.await.unwrap();

    // legacy: -32022 is not retried via server/discover; the original error surfaces.
    let (transport, server) = InMemoryTransport::pair();
    let task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            let init = recv_json(&server).await;
            assert_eq!(init["method"], "initialize");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "error": {"code": -32022, "message": "Unsupported protocol version"}
            }));
            server.close();
        }
    });
    let mut config = mem_config();
    config.protocol = "legacy".into();
    let error = match McpClient::connect_with_transport(
        "legacy",
        &config,
        transport,
        ClientOptions::default(),
    )
    .await
    {
        Ok(_) => panic!("legacy mode must not fall back to server/discover"),
        Err(error) => error,
    };
    match error {
        McpError::Rpc { code, .. } => assert_eq!(code, -32022),
        other => panic!("expected original RPC error, got {other:?}"),
    }
    task.await.unwrap();

    // auto: handshake echoes an unsupported version and discover is rejected -> pin to offered.
    let (transport, server) = InMemoryTransport::pair();
    let task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            let init = recv_json(&server).await;
            respond(
                &server,
                &init,
                json!({
                    "protocolVersion": "2099-01-01",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "echoed"}
                }),
            );
            let discover = recv_json(&server).await;
            assert_eq!(discover["method"], "server/discover");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "id": discover["id"],
                "error": {"code": -32603, "message": "Server returned an error response"}
            }));
            let initialized = recv_json(&server).await;
            assert_eq!(initialized["method"], "notifications/initialized");
            let list = recv_json(&server).await;
            assert_eq!(list["method"], "tools/list");
            respond(&server, &list, json!({"tools": []}));
            server.close();
        }
    });
    let client = McpClient::connect_with_transport(
        "echoed",
        &mem_config(),
        transport,
        ClientOptions::default(),
    )
    .await
    .unwrap();
    assert_eq!(client.protocol_version(), Some("2025-03-26"));
    client.list_tools().await.unwrap();
    task.await.unwrap();
}

/* ----------------------------- Progress/cancellation/roots (in-memory) ----------------------------- */

#[tokio::test]
async fn progress_cancellation_and_roots_handling_in_memory() {
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let (transport, server) = InMemoryTransport::pair();
    let (cancelled_tx, mut cancelled_rx) = tokio::sync::mpsc::unbounded_channel();
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            let init = recv_json(&server).await;
            assert_eq!(init["method"], "initialize");
            assert_eq!(
                init["params"]["capabilities"]["roots"]["listChanged"],
                json!(true)
            );
            respond(
                &server,
                &init,
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "events"}
                }),
            );
            let initialized = recv_json(&server).await;
            assert_eq!(initialized["method"], "notifications/initialized");

            // Server-initiated roots/list.
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "id": 500,
                "method": "roots/list",
                "params": {}
            }));
            let roots_reply = recv_json(&server).await;
            assert_eq!(roots_reply["id"], json!(500));
            assert_eq!(
                roots_reply["result"]["roots"],
                json!([
                    {"uri": "file:///work/project", "name": "Project"},
                    {"uri": "file:///work/data"}
                ])
            );
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/message",
                "params": {"level": "info", "data": "roots-ready"}
            }));

            // Incoming cancelled/progress notifications are handled and broadcast.
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": {"requestId": 77, "reason": "server stop"}
            }));
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progressToken": "srv", "progress": 1, "total": 2, "message": "stage token=secret"}
            }));

            // Client progress request that times out and emits notifications/cancelled.
            let slow = recv_json(&server).await;
            assert_eq!(slow["method"], "slow/tool");
            assert_eq!(slow["params"]["_meta"]["progressToken"], json!("tok-1"));
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {"progressToken": "tok-1", "progress": 5, "total": 10, "message": "stage token=secret"}
            }));
            let cancelled = recv_json(&server).await;
            assert_eq!(cancelled["method"], "notifications/cancelled");
            assert_eq!(cancelled["params"]["requestId"], slow["id"]);
            assert!(
                cancelled["params"]["reason"]
                    .as_str()
                    .unwrap()
                    .contains("timed out")
            );
            cancelled_tx.send(cancelled).ok();

            let roots_changed = recv_json(&server).await;
            assert_eq!(roots_changed["method"], "notifications/roots/list_changed");
            server.close();
        }
    });

    let mut config = mem_config();
    config.tool_timeout = Duration::from_millis(150);
    let options = ClientOptions {
        roots: Some(Arc::new(FnRootsProvider(|| {
            vec![
                McpRoot::new("file:///work/project", Some("Project")).unwrap(),
                McpRoot::new("file:///work/data", None).unwrap(),
            ]
        }))),
        progress: Some(Arc::new(FnProgressHandler(move |update| {
            let _ = progress_tx.send(update.clone());
        }))),
        ..Default::default()
    };
    let mut client = McpClient::connect_with_transport("events", &config, transport, options)
        .await
        .unwrap();
    let mut notifications = client.subscribe_notifications();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let notification = notifications
                .recv()
                .await
                .expect("notification channel closed early");
            if notification.method == "notifications/message"
                && notification
                    .params
                    .as_ref()
                    .and_then(|params| params.get("data"))
                    .and_then(Value::as_str)
                    == Some("roots-ready")
            {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for roots response marker");

    // Wait for the server-initiated roots response to be sent, then timeout/cancel request.
    let timeout = Duration::from_millis(120);
    let error = client
        .request_with_progress(
            "slow/tool",
            Some(json!({"value": 1})),
            timeout,
            json!("tok-1"),
        )
        .await
        .unwrap_err();
    assert!(matches!(error, McpError::Timeout { .. }), "{error:?}");
    tokio::time::timeout(Duration::from_secs(2), cancelled_rx.recv())
        .await
        .expect("timed out waiting for cancellation")
        .unwrap();

    let first = tokio::time::timeout(Duration::from_secs(2), progress_rx.recv())
        .await
        .expect("timed out waiting for progress")
        .unwrap();
    assert_eq!(first.token, json!("srv"));
    assert_eq!(first.message.as_deref(), Some("stage [REDACTED]"));
    let second = tokio::time::timeout(Duration::from_secs(2), progress_rx.recv())
        .await
        .expect("timed out waiting for progress")
        .unwrap();
    assert_eq!(second.token, json!("tok-1"));
    assert_eq!(second.progress, 5.0);
    assert_eq!(second.total, Some(10.0));
    assert_eq!(second.message.as_deref(), Some("stage [REDACTED]"));

    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let notification = notifications
                .recv()
                .await
                .expect("notification channel closed early");
            if notification.method == "notifications/cancelled" {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for cancelled notification");
    client.notify_roots_list_changed().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task did not finish")
        .unwrap();
    client.shutdown().await;
}

#[tokio::test]
async fn roots_list_fails_closed_without_provider() {
    let (transport, server) = InMemoryTransport::pair();
    let task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            let init = recv_json(&server).await;
            assert!(init["params"]["capabilities"].get("roots").is_none());
            respond(
                &server,
                &init,
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "no-roots"}
                }),
            );
            let initialized = recv_json(&server).await;
            assert_eq!(initialized["method"], "notifications/initialized");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "id": 600,
                "method": "roots/list",
                "params": {}
            }));
            let reply = recv_json(&server).await;
            assert_eq!(reply["id"], json!(600));
            assert_eq!(reply["error"]["code"], json!(-32601));
            server.close();
        }
    });
    let mut client = McpClient::connect_with_transport(
        "no-roots",
        &mem_config(),
        transport,
        ClientOptions::default(),
    )
    .await
    .unwrap();
    assert!(client.notify_roots_list_changed().await.is_err());
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("server task did not finish")
        .unwrap();
    client.shutdown().await;
}

/* ----------------------------- Session call context hooks ----------------------------- */

#[tokio::test]
async fn call_context_binds_progress_and_cancel_for_shared_session_tools() {
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
    let (cancel_tx, mut cancel_rx) = tokio::sync::mpsc::unbounded_channel();
    let (transport, server) = InMemoryTransport::pair();
    let server_task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            let init = recv_json(&server).await;
            respond(
                &server,
                &init,
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "ctx-fake"}
                }),
            );
            let initialized = recv_json(&server).await;
            assert_eq!(initialized["method"], "notifications/initialized");
            let call = recv_json(&server).await;
            assert_eq!(call["method"], "tools/call");
            assert_eq!(call["params"]["name"], "slow");
            let token = call["params"]["_meta"]["progressToken"].clone();
            assert!(token.is_string(), "missing progress token: {call}");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {
                    "progressToken": token,
                    "progress": 1,
                    "total": 2,
                    "message": "stage token=secret-value"
                }
            }));
            let cancelled = recv_json(&server).await;
            assert_eq!(cancelled["method"], "notifications/cancelled");
            assert_eq!(cancelled["params"]["requestId"], call["id"]);
            assert!(
                cancelled["params"]["reason"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("cancelled")
            );
            let _ = cancel_tx.send(());
            server.close();
        }
    });
    let slot = CallContextSlot::new();
    let options = ClientOptions {
        call_context: Some(Arc::clone(&slot)),
        progress: Some(Arc::new(ContextProgressHandler::new(Arc::clone(&slot)))),
        ..Default::default()
    };
    let client = Arc::new(
        McpClient::connect_with_transport("ctx", &mem_config(), transport, options)
            .await
            .unwrap(),
    );
    let context = SessionInteractiveContext::new();
    context.set_progress(Arc::new(FnProgressHandler(move |update| {
        let _ = progress_tx.send(update.clone());
    })));
    let listed = ListedTool {
        name: "slow".to_owned(),
        description: String::new(),
        input_schema: None,
        read_only_hint: false,
        annotations: None,
    };
    let adapted = adapt_server_tools(
        "ctx",
        &[listed],
        &ToolFilter::default(),
        &builtin_tool_names(),
    )
    .remove(0);
    let tool = McpTool::new(adapted, Arc::clone(&client), TrustTier::Full)
        .with_call_context(Arc::clone(&context));
    let cancel = CancellationToken::new();
    let cancel_for_call = cancel.clone();
    let tool_for_call = tool.clone();
    let mut call_future = Box::pin(async move {
        tool_for_call
            .call_for_model_with_cancel(&json!({}), Some(cancel_for_call))
            .await
    });
    let update = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::select! {
            update = progress_rx.recv() => update,
            result = &mut call_future => panic!("tool finished before progress: {result}"),
        }
    })
    .await
    .expect("timed out waiting for progress")
    .expect("progress channel closed");
    assert_eq!(update.progress, 1.0);
    assert_eq!(update.total, Some(2.0));
    assert_eq!(update.message.as_deref(), Some("stage [REDACTED]"));
    // Simulate the runtime's cancellation select dropping the in-flight tool future. The
    // dropped future's guard must still cancel the detached request and notify the server.
    drop(call_future);
    let _ = cancel;
    tokio::time::timeout(Duration::from_secs(2), cancel_rx.recv())
        .await
        .expect("timed out waiting for cancellation notice")
        .expect("cancel channel closed");
    tokio::time::timeout(Duration::from_secs(2), server_task)
        .await
        .expect("server task did not finish")
        .unwrap();
    drop(tool);
}

/* ----------------------------- Host registry + in-memory server ----------------------------- */

#[tokio::test]
async fn host_sampling_handler_answers_in_memory_server_through_registry() {
    let registry = HostInteractiveRegistry::new();
    let (transport, server) = InMemoryTransport::pair();
    let task = tokio::spawn({
        let server = Arc::clone(&server);
        async move {
            let init = recv_json(&server).await;
            respond(
                &server,
                &init,
                json!({
                    "protocolVersion": "2025-03-26",
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "host-fake"}
                }),
            );
            let initialized = recv_json(&server).await;
            assert_eq!(initialized["method"], "notifications/initialized");
            server.send_json(&json!({
                "jsonrpc": "2.0",
                "id": 900,
                "method": "sampling/createMessage",
                "params": {
                    "messages": [{"role": "user", "content": {"type": "text", "text": "why?"}}],
                    "maxTokens": 32
                }
            }));
            let reply = recv_json(&server).await;
            assert_eq!(reply["id"], json!(900));
            assert_eq!(reply["result"]["content"]["text"], json!("because"));
            server.close();
        }
    });
    let options = ClientOptions {
        sampling: Some(Arc::new(HostSamplingHandler::new(
            "host-srv",
            Arc::clone(&registry),
        ))),
        ..Default::default()
    };
    let mut client =
        McpClient::connect_with_transport("host-srv", &mem_config(), transport, options)
            .await
            .unwrap();
    assert!(registry.wait_for_pending(1, Duration::from_secs(2)).await);
    let pending = registry.pending();
    assert_eq!(pending[0]["server"], json!("host-srv"));
    assert_eq!(pending[0]["method"], json!("sampling/createMessage"));
    let id = pending[0]["id"].as_str().unwrap().to_owned();
    registry
        .respond(
            &id,
            &json!({
                "role": "assistant",
                "content": {"type": "text", "text": "because"},
                "model": "host-model"
            }),
        )
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .expect("server task did not finish")
        .unwrap();
    client.shutdown().await;
}

/* ----------------------------- Streamable HTTP auth refresh ----------------------------- */

#[derive(Clone)]
struct HttpAuthState {
    required_token: Arc<Mutex<String>>,
    token_calls: Arc<AtomicUsize>,
}

async fn http_auth_token(State(state): State<HttpAuthState>) -> Json<Value> {
    state.token_calls.fetch_add(1, Ordering::SeqCst);
    Json(json!({
        "access_token": "fresh-token",
        "token_type": "Bearer",
        "refresh_token": "ref-2",
        "expires_in": 3600
    }))
}

async fn http_auth_post(
    State(state): State<HttpAuthState>,
    headers: HeaderMap,
    Json(message): Json<Value>,
) -> Response {
    let required = state.required_token.lock().unwrap().clone();
    let auth = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("");
    if auth != format!("Bearer {required}") {
        return (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    }
    let Some(id) = message.get("id").cloned() else {
        return StatusCode::ACCEPTED.into_response();
    };
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    match method {
        "initialize" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-03-26",
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "http-auth"}
            }
        }))
        .into_response(),
        "tools/list" => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {"tools": [{"name": "echo", "description": "echo"}]}
        }))
        .into_response(),
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "Method not found"}
        }))
        .into_response(),
    }
}

#[tokio::test]
async fn streamable_http_refreshes_a_mid_session_401_once_and_fails_closed() {
    let home = tempfile::tempdir().unwrap();
    let state = HttpAuthState {
        required_token: Arc::new(Mutex::new("old-token".to_owned())),
        token_calls: Arc::new(AtomicUsize::new(0)),
    };
    let app = Router::new()
        .route("/mcp", post(http_auth_post))
        .route("/token", post(http_auth_token))
        .with_state(state.clone());
    let base = spawn_router(app);
    let storage = TokenStorage::new("http-auth", Some(home.path()));
    storage
        .save_tokens(&OAuthToken {
            access_token: "old-token".into(),
            refresh_token: Some("ref-1".into()),
            expires_in: Some(3600),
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
    config.tool_timeout = Duration::from_secs(5);
    let client = McpClient::connect("http-auth", &config).await.unwrap();
    assert_eq!(state.token_calls.load(Ordering::SeqCst), 0);
    *state.required_token.lock().unwrap() = "fresh-token".to_owned();
    let tools = client.list_tools().await.unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(state.token_calls.load(Ordering::SeqCst), 1);
    let stored = storage.load_tokens().unwrap();
    assert_eq!(stored.access_token, "fresh-token");
    assert_eq!(stored.refresh_token.as_deref(), Some("ref-2"));

    // A persistently rejected token refreshes once, retries once, then fails closed.
    *state.required_token.lock().unwrap() = "never-accepted".to_owned();
    let error = client.list_tools().await.unwrap_err();
    assert!(matches!(error, McpError::Config(_)), "{error:?}");
    assert!(
        error.to_string().contains("authentication failed"),
        "{error}"
    );
    assert_eq!(state.token_calls.load(Ordering::SeqCst), 2);
}

/* ----------------------------- Content / sampling validation ----------------------------- */

#[test]
fn media_validation_and_result_shaping() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let result = CallToolResult::from_json(&json!({
        "content": [
            {"type": "text", "text": "shot"},
            {"type": "image", "mimeType": "image/png", "data": png},
            {"type": "audio", "mime_type": "audio/wav", "data": "UklGRg=="},
            {"type": "image", "mimeType": "image/png", "data": "!!!not-base64!!!"},
            {"type": "image", "mimeType": "application/pdf", "data": "AAAA"}
        ]
    }));
    let rendered = result.render_for_model("srv");
    let value: Value = serde_json::from_str(&rendered).unwrap();
    let text = value["result"].as_str().unwrap();
    assert!(text.contains("shot"), "{text}");
    assert!(text.contains("MCP image received (image/png"), "{text}");
    assert!(text.contains("MCP audio received (audio/wav"), "{text}");
    assert!(
        text.contains("image block rejected: image block could not be decoded"),
        "{text}"
    );
    assert!(
        text.contains("MIME type 'application/pdf' is not image/*"),
        "{text}"
    );
    assert!(!text.contains(png), "raw base64 must not be echoed: {text}");

    let embedded = CallToolResult::from_json(&json!({
        "content": [
            {"type": "resource", "resource": {"uri": "file:///a.bin", "mimeType": "application/octet-stream", "blob": "aGVsbG8="}},
            {"type": "resource", "resource": {"uri": "file:///b.bin", "mimeType": "application/octet-stream", "blob": "!!!bad!!!"}}
        ]
    }));
    let rendered: Value = serde_json::from_str(&embedded.render_for_model("srv")).unwrap();
    let text = rendered["result"].as_str().unwrap();
    assert!(
        text.contains("embedded resource received (5 bytes"),
        "{text}"
    );
    assert!(text.contains("could not be decoded"), "{text}");
}

#[test]
fn sampling_response_validation_shapes_text_image_audio_and_rejects_bad_blocks() {
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";
    let image = SamplingResponse::from_json(&json!({
        "role": "assistant",
        "content": {"type": "image", "mimeType": "image/png", "data": png},
        "model": "m",
        "stopReason": "endTurn"
    }))
    .unwrap();
    assert!(validate_sampling_response(&image).is_ok());

    let audio = SamplingResponse::from_json(&json!({
        "role": "assistant",
        "content": {"type": "audio", "mimeType": "audio/ogg", "data": "T2dnUw=="},
        "model": "m"
    }))
    .unwrap();
    assert!(validate_sampling_response(&audio).is_ok());

    for bad_content in [
        json!({"type": "image", "mimeType": "image/png", "data": "!!!"}),
        json!({"type": "audio", "mimeType": "image/png", "data": "AAAA"}),
        json!({"type": "bogus"}),
        json!({"type": "text"}),
    ] {
        let response = SamplingResponse {
            role: "assistant".to_owned(),
            content: bad_content,
            model: "m".to_owned(),
            stop_reason: None,
        };
        assert!(
            validate_sampling_response(&response).is_err(),
            "invalid content accepted: {response:?}"
        );
        assert!(SamplingResponse::from_json(&response.to_json()).is_err());
    }
    let empty_model = SamplingResponse {
        role: "assistant".to_owned(),
        content: json!({"type": "text", "text": "hi"}),
        model: "  ".to_owned(),
        stop_reason: None,
    };
    assert!(validate_sampling_response(&empty_model).is_err());
}

#[test]
fn sampling_request_sanitizes_messages_and_bounds_tokens() {
    let request = SamplingRequest::from_params(&json!({
        "messages": [{"role": "user", "content": {"type": "text", "text": "hi\u{e0041} there"}}],
        "maxTokens": 100000,
        "stopSequences": ["STOP"],
        "modelPreferences": {"hints": [{"name": "m"}]}
    }));
    assert_eq!(request.max_tokens, Some(4096));
    assert_eq!(request.stop_sequences, vec!["STOP"]);
    assert!(
        !request.messages[0]["content"]["text"]
            .as_str()
            .unwrap()
            .contains('\u{e0041}')
    );
}
