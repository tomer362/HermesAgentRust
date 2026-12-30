//! Ticket-authenticated ACP WebSocket relay (`/api/acp`).
//!
//! The gateway shares one multi-viewer [`hermes_acp::AcpServer`] across authenticated editor
//! connections. Each WebSocket carries newline-delimited ACP JSON-RPC frames bridged through
//! `serve_stdio`, so the stdio wire behavior is unchanged while the server broadcasts
//! `session/update` frames, replays bounded updates after a `lastSeenSeq` watermark, emits
//! `session/replay_gap`, attaches/detaches viewers and ends idle sessions when the last viewer
//! leaves. `/api/acp/sessions` exposes the credential-free relay snapshot for diagnostics.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use hermes_acp::AcpServer;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

use super::super::GatewayState;
use super::ws;

const MAX_ACP_FRAME_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_ACP_SESSIONS_LIMIT: usize = 100;
const MAX_ACP_SESSIONS_LIMIT: usize = 200;

fn parse_query_usize(
    query: &HashMap<String, String>,
    key: &str,
) -> Result<Option<usize>, Response> {
    let Some(raw) = query.get(key) else {
        return Ok(None);
    };
    raw.parse::<usize>().map(Some).map_err(|_| {
        (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "invalid_query",
                "detail": format!("{key} must be a non-negative integer"),
            })),
        )
            .into_response()
    })
}

pub(super) async fn acp_sessions(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let limit = match parse_query_usize(&query, "limit") {
        Ok(value) => value
            .unwrap_or(DEFAULT_ACP_SESSIONS_LIMIT)
            .min(MAX_ACP_SESSIONS_LIMIT),
        Err(response) => return response,
    };
    let offset = match parse_query_usize(&query, "offset") {
        Ok(value) => value.unwrap_or(0),
        Err(response) => return response,
    };
    Json(state.acp.relay_snapshot_page(limit, offset)).into_response()
}

/// Credential-free detail row for one live ACP relay session.
pub(super) async fn acp_session(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
) -> Response {
    match state.acp.relay_session(&session_id) {
        Some(session) => Json(json!({
            "object": "hermes.acp.session",
            "session": session,
            "replay_epoch": state.acp.replay_epoch(),
        }))
        .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(json!({
                "error": "acp_session_not_found",
                "detail": "No live ACP relay session with that id",
                "session_id": session_id,
            })),
        )
            .into_response(),
    }
}

pub(super) async fn acp_ws(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let auth = match ws::ws_authenticate(&state, &headers, &query, "acp", false) {
        Ok(auth) => auth,
        Err(reason) => {
            return (
                StatusCode::UNAUTHORIZED,
                Json(json!({
                    "error": "ws_ticket_invalid",
                    "detail": "Unauthorized WebSocket upgrade",
                    "reason": reason,
                })),
            )
                .into_response();
        }
    };
    if let Err(response) = ws::ws_profile_scope(&state, &query, false) {
        return response;
    }
    let Ok(permit) = state.dashboard.acp_slots.clone().try_acquire_owned() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": "too_many_acp_connections",
                "detail": "Too many open ACP WebSocket connections",
            })),
        )
            .into_response();
    };
    let (guard, cancel) = ws::register_connection(&state, &auth.principal);
    let server = Arc::clone(&state.acp);
    let upgrade = ws::with_selected_protocol(upgrade, &auth);
    upgrade
        .max_message_size(MAX_ACP_FRAME_BYTES)
        .max_frame_size(MAX_ACP_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _guard = guard;
            serve_acp_socket(server, socket, cancel).await;
        })
}

async fn serve_acp_socket(server: Arc<AcpServer>, socket: WebSocket, cancel: CancellationToken) {
    let (server_io, client_io) = tokio::io::duplex(2 * 1024 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let (mut client_read, mut client_write) = tokio::io::split(client_io);
    let server_task = tokio::spawn(async move {
        let _ = hermes_acp::serve_stdio((*server).clone(), server_read, server_write).await;
    });
    let (mut sink, mut incoming) = socket.split();
    let writer_cancel = cancel.clone();
    let stream_done = CancellationToken::new();
    let writer_stream_done = stream_done.clone();
    let writer_task = tokio::spawn(async move {
        let mut reader = BufReader::new(&mut client_read);
        let mut line = String::new();
        loop {
            line.clear();
            tokio::select! {
                biased;
                () = writer_cancel.cancelled() => {
                    ws::send_close(&mut sink, 4401, "Signed out").await;
                    return;
                }
                () = writer_stream_done.cancelled() => break,
                read = reader.read_line(&mut line) => {
                    let read = read.unwrap_or(0);
                    if read == 0 {
                        break;
                    }
                    let text = line.trim_end_matches(['\r', '\n']);
                    if text.is_empty() {
                        continue;
                    }
                    if sink
                        .send(Message::Text(text.to_owned().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
        let _ = sink.close().await;
    });
    loop {
        tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            message = incoming.next() => {
                let Some(message) = message else {
                    break;
                };
                let Ok(message) = message else {
                    break;
                };
                let payload: Vec<u8> = match message {
                    Message::Text(text) => text.as_str().as_bytes().to_vec(),
                    Message::Binary(bytes) => bytes.to_vec(),
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => continue,
                };
                if payload.len() > MAX_ACP_FRAME_BYTES {
                    break;
                }
                if client_write.write_all(&payload).await.is_err()
                    || client_write.write_all(b"\n").await.is_err()
                    || client_write.flush().await.is_err()
                {
                    break;
                }
            }
        }
    }
    stream_done.cancel();
    drop(client_write);
    let _ = tokio::time::timeout(Duration::from_secs(1), writer_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use async_trait::async_trait;
    use futures_util::{SinkExt, StreamExt};
    use hermes_contracts::TurnEvent;
    use hermes_rpc::backend::{RouteInfo, TurnFailure, TurnOutcome, TurnRunRequest, TurnRunner};
    use serde_json::{Value, json};
    use tokio::sync::mpsc;
    use tokio_tungstenite::tungstenite::Message;
    use tokio_util::sync::CancellationToken;

    use super::super::tests::{TOKEN, dashboard, spawn_gateway, test_root, test_state, ws_url};

    struct NoopRunner;

    #[async_trait]
    impl TurnRunner for NoopRunner {
        fn route_info(&self) -> RouteInfo {
            RouteInfo {
                model: "fake".to_owned(),
                provider: "fixture".to_owned(),
            }
        }

        async fn run(
            &self,
            _request: TurnRunRequest,
            _events: mpsc::Sender<TurnEvent>,
            _cancel: CancellationToken,
        ) -> Result<TurnOutcome, TurnFailure> {
            Ok(TurnOutcome {
                response: "ok".to_owned(),
                usage: Default::default(),
                model: "fake".to_owned(),
                provider: "fixture".to_owned(),
                transcript: None,
            })
        }
    }

    async fn mint_ticket(base: &str, socket: &str) -> String {
        let response = reqwest::Client::new()
            .post(format!("{base}/api/auth/ws-ticket"))
            .bearer_auth(TOKEN)
            .json(&json!({"socket": socket}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let body: Value = response.json().await.unwrap();
        body["ticket"].as_str().unwrap().to_owned()
    }

    async fn acp_request<S>(
        ws: &mut tokio_tungstenite::WebSocketStream<S>,
        id: u64,
        method: &str,
        params: Value,
    ) -> Value
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    {
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        ws.send(Message::Text(frame.to_string().into()))
            .await
            .unwrap();
        loop {
            let message = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
                .await
                .expect("timed out waiting for ACP WS response")
                .expect("ACP WS closed")
                .unwrap();
            let Message::Text(text) = message else {
                continue;
            };
            let value: Value = serde_json::from_str(text.as_str()).unwrap();
            if value.get("id").and_then(Value::as_u64) == Some(id) {
                return value;
            }
        }
    }

    #[tokio::test]
    async fn acp_ws_ticket_scoping_handshake_mcp_and_relay_snapshot() {
        let (directory, root) = test_root();
        let state = test_state(&root, dashboard(None), Arc::new(NoopRunner));
        let (base, handle) = spawn_gateway(state).await;
        let client = reqwest::Client::new();

        // The route requires authentication and the relay snapshot is dashboard-gated.
        let unauthenticated = client
            .get(format!("{base}/api/acp/sessions"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthenticated.status(), reqwest::StatusCode::UNAUTHORIZED);
        let before = client
            .get(format!("{base}/api/acp/sessions"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(before.status(), reqwest::StatusCode::OK);
        let before: Value = before.json().await.unwrap();
        assert_eq!(before["object"], "hermes.acp.relay");
        assert_eq!(before["connections"], 0);
        assert!(before["replay_epoch"].is_string());

        let ticket = mint_ticket(&base, "acp").await;
        let (mut ws, _) =
            tokio_tungstenite::connect_async(ws_url(&base, &format!("/api/acp?ticket={ticket}")))
                .await
                .expect("acp websocket connect");
        let init = acp_request(
            &mut ws,
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientInfo": {"name": "gateway-test"}}),
        )
        .await;
        assert_eq!(init["result"]["protocolVersion"], 1);
        assert_eq!(init["result"]["agentInfo"]["name"], "hermes-agent");

        let invalid = acp_request(
            &mut ws,
            2,
            "session/new",
            json!({
                "cwd": directory.path().to_string_lossy(),
                "mcpServers": [
                    {"name": "dup", "command": "one"},
                    {"name": "dup", "command": "two"}
                ]
            }),
        )
        .await;
        assert_eq!(invalid["error"]["code"], -32602);

        let created = acp_request(
            &mut ws,
            3,
            "session/new",
            json!({
                "cwd": directory.path().to_string_lossy(),
                "mcpServers": [{
                    "type": "stdio",
                    "name": "fs",
                    "command": "npx",
                    "args": ["-y", "server"],
                    "env": [{"name": "TOKEN", "value": "gateway-secret"}]
                }]
            }),
        )
        .await;
        let session_id = created["result"]["sessionId"].as_str().unwrap().to_owned();
        assert_eq!(
            created["result"]["_meta"]["hermes"]["editorMcp"]["servers"],
            json!(["fs"])
        );
        assert!(!created.to_string().contains("gateway-secret"));

        let snapshot = client
            .get(format!("{base}/api/acp/sessions"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        let snapshot: Value = snapshot.json().await.unwrap();
        assert_eq!(snapshot["connections"], 1);
        assert_eq!(snapshot["sessions"][0]["session_id"], session_id);
        assert_eq!(
            snapshot["sessions"][0]["viewers"].as_array().unwrap().len(),
            1
        );
        assert!(snapshot["sessions"][0]["model"].is_string());
        assert_eq!(snapshot["sessions"][0]["mode"], "default");

        // Session detail route is authenticated and returns the credential-free row, or 404.
        let detail = client
            .get(format!("{base}/api/acp/sessions/{session_id}"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(detail.status(), reqwest::StatusCode::OK);
        let detail: Value = detail.json().await.unwrap();
        assert_eq!(detail["object"], "hermes.acp.session");
        assert_eq!(detail["session"]["session_id"], session_id);
        assert_eq!(detail["session"]["editor_mcp"]["servers"], json!(["fs"]));
        assert!(!detail.to_string().contains("gateway-secret"));
        let missing = client
            .get(format!("{base}/api/acp/sessions/does-not-exist"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);
        let missing: Value = missing.json().await.unwrap();
        assert_eq!(missing["error"], "acp_session_not_found");

        // Second viewer attaches with an empty MCP list and inherits no conflict.
        let ticket2 = mint_ticket(&base, "acp").await;
        let (mut ws2, _) =
            tokio_tungstenite::connect_async(ws_url(&base, &format!("/api/acp?ticket={ticket2}")))
                .await
                .expect("second acp websocket connect");
        let init2 = acp_request(
            &mut ws2,
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientInfo": {"name": "gateway-test-2"}}),
        )
        .await;
        assert_eq!(init2["result"]["protocolVersion"], 1);
        let loaded = acp_request(
            &mut ws2,
            2,
            "session/load",
            json!({
                "cwd": directory.path().to_string_lossy(),
                "sessionId": session_id,
                "mcpServers": [],
                "lastSeenSeq": 0
            }),
        )
        .await;
        assert_eq!(loaded["result"]["sessionId"], session_id);
        assert_eq!(
            loaded["result"]["_meta"]["hermes"]["editorMcp"]["servers"],
            json!(["fs"])
        );

        // Closing one viewer keeps the session; closing both ends it.
        drop(ws);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let snapshot: Value = client
                .get(format!("{base}/api/acp/sessions"))
                .bearer_auth(TOKEN)
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            if snapshot["sessions"][0]["viewers"]
                .as_array()
                .is_some_and(|viewers| viewers.len() == 1)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "viewer detach did not register: {snapshot}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        drop(ws2);

        // Socket-scoped gateway tickets cannot open the ACP relay or vice versa.
        let gateway_ticket = mint_ticket(&base, "gateway").await;
        assert!(
            tokio_tungstenite::connect_async(ws_url(
                &base,
                &format!("/api/acp?ticket={gateway_ticket}")
            ))
            .await
            .is_err()
        );
        let acp_ticket = mint_ticket(&base, "acp").await;
        assert!(
            tokio_tungstenite::connect_async(ws_url(
                &base,
                &format!("/api/ws?ticket={acp_ticket}")
            ))
            .await
            .is_err()
        );
        handle.abort();
    }

    #[tokio::test]
    async fn acp_sessions_page_query_bounds_and_detail_auth() {
        let (directory, root) = test_root();
        let state = test_state(&root, dashboard(None), Arc::new(NoopRunner));
        let (base, handle) = spawn_gateway(state).await;
        let client = reqwest::Client::new();

        let unauthenticated_detail = client
            .get(format!("{base}/api/acp/sessions/any-session"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            unauthenticated_detail.status(),
            reqwest::StatusCode::UNAUTHORIZED
        );

        let ticket = mint_ticket(&base, "acp").await;
        let (mut ws, _) =
            tokio_tungstenite::connect_async(ws_url(&base, &format!("/api/acp?ticket={ticket}")))
                .await
                .expect("acp websocket connect");
        let init = acp_request(
            &mut ws,
            1,
            "initialize",
            json!({"protocolVersion": 1, "clientInfo": {"name": "gateway-test"}}),
        )
        .await;
        assert_eq!(init["result"]["protocolVersion"], 1);
        let created = acp_request(
            &mut ws,
            2,
            "session/new",
            json!({"cwd": directory.path().to_string_lossy(), "mcpServers": []}),
        )
        .await;
        let first_id = created["result"]["sessionId"].as_str().unwrap().to_owned();
        let created = acp_request(
            &mut ws,
            3,
            "session/new",
            json!({"cwd": directory.path().to_string_lossy(), "mcpServers": []}),
        )
        .await;
        let second_id = created["result"]["sessionId"].as_str().unwrap().to_owned();
        assert_ne!(first_id, second_id);

        let page = client
            .get(format!("{base}/api/acp/sessions?limit=1&offset=0"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(page.status(), reqwest::StatusCode::OK);
        let page: Value = page.json().await.unwrap();
        assert_eq!(page["total"], 2);
        assert_eq!(page["limit"], 1);
        assert_eq!(page["offset"], 0);
        assert_eq!(page["has_more"], true);
        assert_eq!(page["sessions"].as_array().unwrap().len(), 1);
        let row_one_id = page["sessions"][0]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();

        let second_page: Value = client
            .get(format!("{base}/api/acp/sessions?limit=1&offset=1"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(second_page["has_more"], false);
        assert_eq!(second_page["sessions"].as_array().unwrap().len(), 1);
        assert_ne!(
            second_page["sessions"][0]["session_id"].as_str().unwrap(),
            row_one_id
        );

        let clamped: Value = client
            .get(format!("{base}/api/acp/sessions?limit=9999"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(clamped["limit"], 200);
        assert_eq!(clamped["sessions"].as_array().unwrap().len(), 2);

        let invalid = client
            .get(format!("{base}/api/acp/sessions?limit=abc"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(invalid.status(), reqwest::StatusCode::BAD_REQUEST);
        let invalid: Value = invalid.json().await.unwrap();
        assert_eq!(invalid["error"], "invalid_query");
        let invalid_offset = client
            .get(format!("{base}/api/acp/sessions?offset=-1"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        assert_eq!(invalid_offset.status(), reqwest::StatusCode::BAD_REQUEST);

        let detail: Value = client
            .get(format!("{base}/api/acp/sessions/{first_id}"))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(detail["object"], "hermes.acp.session");
        assert_eq!(detail["session"]["session_id"], first_id);
        assert!(detail["replay_epoch"].is_string());
        assert_eq!(detail["session"]["pending_permissions"], json!([]));
        handle.abort();
    }
}
