//! Dashboard bindings for MCP supervisor snapshot push events.
//!
//! Mounts the [`hermes_tools::mcp::subscribe_snapshot_frames`] framing seam on three routes:
//! `GET /api/mcp/snapshots` (authenticated JSON of retained latest events), `GET
//! /api/mcp/snapshots/stream` (authenticated SSE `event: mcp.snapshot` frames) and
//! `GET /api/mcp/snapshots/ws` (ticket/token-authenticated WebSocket JSON text frames). All
//! three resolve the optional `?profile=` scope like other dashboard routes and filter events to
//! that profile; events published without a profile (unscoped process-wide supervisors) are
//! delivered to every profile stream. The hub is injectable through
//! [`super::DashboardState::set_mcp_snapshot_hub`] and defaults to the process-wide
//! [`hermes_tools::mcp::global_snapshot_hub`].

use std::collections::HashMap;
use std::convert::Infallible;
use std::path::Path;
use std::time::Duration;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use hermes_tools::mcp::{SnapshotEvent, SnapshotStreamMode, subscribe_snapshot_frames_filtered};
use serde_json::json;
use tokio::sync::broadcast;

use super::super::GatewayState;
use super::ws;
use super::{json_error, scope};

const SNAPSHOT_STREAM_CAPACITY: usize = 64;
const SNAPSHOT_KEEPALIVE: Duration = Duration::from_secs(15);
const MAX_SNAPSHOT_FRAME_BYTES: usize = 256 * 1024;

/// A snapshot event belongs to `profile_root` when it is unscoped (`profile: None`) or its
/// normalized owner path matches the resolved dashboard profile.
fn event_matches_profile(event: &SnapshotEvent, profile_root: &Path) -> bool {
    let Some(event_profile) = event.profile.as_deref() else {
        return true;
    };
    if event_profile == profile_root {
        return true;
    }
    let wanted = profile_root
        .canonicalize()
        .unwrap_or_else(|_| profile_root.to_path_buf());
    event_profile == wanted
}

/// `GET /api/mcp/snapshots`: retained latest supervisor events visible to the resolved profile.
pub(super) async fn snapshot_list(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let hub = state.dashboard.mcp_snapshot_hub();
    let snapshots: Vec<serde_json::Value> = hub
        .latest_events(None)
        .into_iter()
        .filter(|event| event_matches_profile(event, &scope.root))
        .map(|event| event.to_json())
        .collect();
    Json(json!({
        "profile": scope.name,
        "snapshots": snapshots,
    }))
    .into_response()
}

/// `GET /api/mcp/snapshots/stream`: authenticated Server-Sent Events stream of
/// `event: mcp.snapshot` frames from [`subscribe_snapshot_frames_filtered`].
pub(super) async fn snapshot_sse(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let hub = state.dashboard.mcp_snapshot_hub();
    let profile_root = scope.root;
    let (receiver, subscription) = subscribe_snapshot_frames_filtered(
        &hub,
        SnapshotStreamMode::Sse,
        SNAPSHOT_STREAM_CAPACITY,
        move |event| event_matches_profile(event, &profile_root),
    );
    let keepalive = tokio::time::interval_at(
        tokio::time::Instant::now() + SNAPSHOT_KEEPALIVE,
        SNAPSHOT_KEEPALIVE,
    );
    let stream = futures_util::stream::unfold(
        (receiver, subscription, keepalive),
        |(mut receiver, subscription, mut keepalive)| async move {
            loop {
                tokio::select! {
                    biased;
                    result = receiver.recv() => match result {
                        Ok(frame) => {
                            return Some((
                                Ok::<Bytes, Infallible>(Bytes::from(frame)),
                                (receiver, subscription, keepalive),
                            ));
                        }
                        // A slow client misses frames rather than backing up the hub callback;
                        // the next retained/updated frame is the resumable state.
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => return None,
                    },
                    _ = keepalive.tick() => {
                        return Some((
                            Ok::<Bytes, Infallible>(Bytes::from_static(b": keepalive\n\n")),
                            (receiver, subscription, keepalive),
                        ));
                    }
                }
            }
        },
    );
    let mut response = Response::new(Body::from_stream(stream));
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    headers.insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

/// `GET /api/mcp/snapshots/ws`: WebSocket binding of the same snapshot frame stream.
pub(super) async fn snapshot_ws(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let auth = match ws::ws_authenticate(&state, &headers, &query, "mcp-snapshots", false) {
        Ok(auth) => auth,
        Err(reason) => return ws::reject_auth(reason),
    };
    let scope = match ws::ws_profile_scope(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let Ok(permit) = state.dashboard.ws_slots.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many open dashboard WebSocket connections",
        );
    };
    let (guard, cancel) = ws::register_connection(&state, &auth.principal);
    let hub = state.dashboard.mcp_snapshot_hub();
    let profile_root = scope.root;
    let (mut receiver, subscription) = subscribe_snapshot_frames_filtered(
        &hub,
        SnapshotStreamMode::WebSocket,
        SNAPSHOT_STREAM_CAPACITY,
        move |event| event_matches_profile(event, &profile_root),
    );
    let upgrade = ws::with_selected_protocol(upgrade, &auth);
    upgrade
        .max_message_size(MAX_SNAPSHOT_FRAME_BYTES)
        .max_frame_size(MAX_SNAPSHOT_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _guard = guard;
            let (mut sink, mut incoming) = socket.split();
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        ws::send_close(&mut sink, 4401, "Signed out").await;
                        break;
                    }
                    result = receiver.recv() => match result {
                        Ok(frame) => {
                            if sink.send(Message::Text(frame.into())).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(skipped)) => {
                            let warning = json!({
                                "type": "lagged",
                                "socket": "mcp-snapshots",
                                "skipped": skipped,
                            });
                            if sink
                                .send(Message::Text(warning.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                    message = incoming.next() => match message {
                        Some(Ok(Message::Close(_))) | None => break,
                        Some(Ok(Message::Ping(_)))
                        | Some(Ok(Message::Pong(_)))
                        | Some(Ok(_)) => {}
                        Some(Err(_)) => break,
                    }
                }
            }
            drop(subscription);
        })
}
