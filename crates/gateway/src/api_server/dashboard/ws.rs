//! Ticket-authenticated dashboard WebSockets: `/api/ws` JSON-RPC chat, `/api/pty` raw PTY
//! bridge, `/api/console` JSON command console and `/api/pub` + `/api/events` event sidecars.
//!
//! Bounded port of upstream `hermes_cli/web_routers/chat_ws.py`, `hermes_cli/pty_session.py`
//! and `hermes_cli/console_engine.py`. Upgrades share a single auth gate (single-use ticket in
//! the `hermes-gateway-ticket.*` subprotocol or `?ticket=`, deployment token, cookie/bearer,
//! and the process-lifetime `?internal=` credential for server-spawned `/api/ws` + `/api/pub`
//! clients). Tickets can be scoped to one socket and the served profile, and sockets opened
//! under a cookie session are closed when that session logs out.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use hermes_exec::{CommandSpec, Signal};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;

use super::super::GatewayState;
use super::{
    AuthOutcome, DashboardState, Identity, Principal, audit, authenticate, console, json_error,
    percent_encode, pty, scope, workspaces,
};

pub(super) fn is_ws_path(path: &str) -> bool {
    matches!(
        path,
        "/api/ws"
            | "/api/acp"
            | "/api/pty"
            | "/api/console"
            | "/api/pub"
            | "/api/events"
            | "/api/mcp/snapshots/ws"
            | "/api/host-terminal"
            | "/api/display/ws"
            | "/api/audio/speak-stream"
            | "/api/audio/transcribe-stream"
    )
}

pub(super) const GATEWAY_WS_PROTOCOL: &str = "hermes-gateway";
const GATEWAY_WS_TICKET_PREFIX: &str = "hermes-gateway-ticket.";

const MAX_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_PTY_MESSAGE_BYTES: usize = 128 * 1024;
const MAX_PTY_INPUT_BYTES: usize = 64 * 1024;
const MAX_PTY_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_PTY_COMMAND_CHARS: usize = 4096;
const MAX_ATTACH_TOKEN_CHARS: usize = 256;
const MAX_CONSOLE_MESSAGE_BYTES: usize = 128 * 1024;
const MAX_CONSOLE_LINE_CHARS: usize = 4096;
const MAX_CONSOLE_OUTPUT_CHARS: usize = 50_000;
const CONSOLE_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const MAX_EVENT_FRAME_BYTES: usize = 1024 * 1024;
const MAX_EVENT_CHANNEL_CHARS: usize = 128;

pub(super) struct AuthenticatedWs {
    pub(super) principal: Principal,
    pub(super) protocol: Option<&'static str>,
}

fn unauthorized(reason: &'static str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(json!({
            "error": "ws_ticket_invalid",
            "detail": "Unauthorized WebSocket upgrade",
            "reason": reason,
        })),
    )
        .into_response()
}

fn route_matches_named_socket(route_kind: &str, named: &str) -> bool {
    match named {
        "gateway" | "ws" => route_kind == "gateway",
        other => other == route_kind,
    }
}

fn ticket_from_subprotocol(headers: &HeaderMap) -> Result<Option<String>, &'static str> {
    let mut ticket: Option<String> = None;
    for value in headers.get_all(header::SEC_WEBSOCKET_PROTOCOL) {
        let Ok(raw) = value.to_str() else {
            return Err("ticket_invalid");
        };
        for part in raw.split(',') {
            let part = part.trim();
            let Some(rest) = part.strip_prefix(GATEWAY_WS_TICKET_PREFIX) else {
                continue;
            };
            if rest.is_empty() || ticket.is_some() {
                return Err("ticket_invalid");
            }
            ticket = Some(rest.to_owned());
        }
    }
    Ok(ticket)
}

pub(super) fn ws_authenticate(
    state: &GatewayState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    route_kind: &str,
    allow_internal: bool,
) -> Result<AuthenticatedWs, &'static str> {
    let protocol_ticket = ticket_from_subprotocol(headers)?;
    let query_ticket = query
        .get("ticket")
        .map(String::as_str)
        .filter(|ticket| !ticket.is_empty());
    let ticket = protocol_ticket.as_deref().or(query_ticket);
    if let Some(ticket) = ticket {
        let claims = match state.dashboard.consume_ticket(ticket) {
            Ok(claims) => claims,
            Err(reason) => {
                audit::log(
                    &state.profile_root,
                    "ws_ticket_rejected",
                    &[("reason", json!(reason))],
                );
                return Err(reason);
            }
        };
        if let Some(named) = claims.socket.as_deref()
            && !route_matches_named_socket(route_kind, named)
        {
            audit::log(
                &state.profile_root,
                "ws_ticket_rejected",
                &[("reason", json!("ticket_socket_mismatch"))],
            );
            return Err("ticket_invalid");
        }
        if let Some(ticket_profile) = claims.profile.as_deref() {
            let Ok(ticket_scope) = scope::resolve_requested(state, Some(ticket_profile), false)
            else {
                audit::log(
                    &state.profile_root,
                    "ws_ticket_rejected",
                    &[("reason", json!("ticket_profile_invalid"))],
                );
                return Err("ticket_invalid");
            };
            if let Some(requested) = query
                .get("profile")
                .map(String::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("current"))
            {
                let matches = scope::resolve_requested(state, Some(requested), false)
                    .is_ok_and(|resolved| resolved.name.eq_ignore_ascii_case(&ticket_scope.name));
                if !matches {
                    audit::log(
                        &state.profile_root,
                        "ws_ticket_rejected",
                        &[("reason", json!("ticket_profile_mismatch"))],
                    );
                    return Err("ticket_profile_mismatch");
                }
            }
        }
        let protocol = protocol_ticket.as_ref().map(|_| GATEWAY_WS_PROTOCOL);
        return Ok(AuthenticatedWs {
            principal: Principal {
                provider: claims.provider,
                via_cookie: false,
                identity: claims.identity,
                session_id: claims.session_id,
            },
            protocol,
        });
    }
    if let Some(token) = query
        .get("token")
        .map(String::as_str)
        .filter(|token| !token.is_empty())
    {
        if state.dashboard.token_matches(token) {
            return Ok(AuthenticatedWs {
                principal: Principal::token(false),
                protocol: None,
            });
        }
        audit::log(
            &state.profile_root,
            "ws_ticket_rejected",
            &[("reason", json!("token_mismatch"))],
        );
        return Err("token_mismatch");
    }
    if let Some(internal) = query
        .get("internal")
        .map(String::as_str)
        .filter(|value| !value.is_empty())
    {
        if !allow_internal {
            audit::log(
                &state.profile_root,
                "ws_ticket_rejected",
                &[("reason", json!("internal_not_allowed"))],
            );
            return Err("internal_not_allowed");
        }
        if state.dashboard.internal_credential_matches(internal) {
            return Ok(AuthenticatedWs {
                principal: Principal {
                    provider: "server-internal",
                    via_cookie: false,
                    identity: Identity {
                        user_id: "server-internal".to_owned(),
                        email: String::new(),
                        display_name: "Server internal".to_owned(),
                        org_id: String::new(),
                        expires_at: 0,
                        issuer: String::new(),
                    },
                    session_id: None,
                },
                protocol: None,
            });
        }
        audit::log(
            &state.profile_root,
            "ws_ticket_rejected",
            &[("reason", json!("internal_invalid"))],
        );
        return Err("internal_invalid");
    }
    match authenticate(&state.dashboard, headers) {
        AuthOutcome::Authenticated(principal) => Ok(AuthenticatedWs {
            principal,
            protocol: None,
        }),
        AuthOutcome::Unauthenticated(reason) => {
            audit::log(
                &state.profile_root,
                "ws_ticket_rejected",
                &[("reason", json!(reason))],
            );
            Err(reason)
        }
    }
}

pub(super) fn reject_auth(reason: &'static str) -> Response {
    unauthorized(reason)
}

/// Origin guard for WebSocket upgrades: when an `Origin` header is present it must match the
/// listener authority; non-web origins (packaged Electron `file://`, `app://`, `null`) are trusted
/// because the credential check is the auth boundary there.
pub(super) fn websocket_origin_allowed(headers: &HeaderMap) -> bool {
    let origins: Vec<&str> = headers
        .get_all(header::ORIGIN)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    if origins.is_empty() {
        return true;
    }
    if origins.len() != 1 {
        return false;
    }
    let origin = origins[0].trim();
    let lower = origin.to_ascii_lowercase();
    if lower == "null" || (!lower.starts_with("http://") && !lower.starts_with("https://")) {
        return true;
    }
    let Some(parsed) = super::parse_origin(origin) else {
        return false;
    };
    super::request_authority(headers).is_some_and(|target| parsed == target)
}

/// Accept only a one-use socket ticket minted for *route_kind* (`host-terminal` never accepts a
/// standing token/cookie credential or an unnamed ticket).
pub(super) fn ws_authenticate_ticket_only(
    state: &GatewayState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
    route_kind: &str,
) -> Result<AuthenticatedWs, &'static str> {
    let protocol_ticket = ticket_from_subprotocol(headers)?;
    let query_ticket = query
        .get("ticket")
        .map(String::as_str)
        .filter(|ticket| !ticket.is_empty());
    let Some(ticket) = protocol_ticket.as_deref().or(query_ticket) else {
        audit::log(
            &state.profile_root,
            "ws_ticket_rejected",
            &[
                ("reason", json!("no_credential")),
                ("socket", json!(route_kind)),
            ],
        );
        return Err("no_credential");
    };
    let claims = match state.dashboard.consume_ticket(ticket) {
        Ok(claims) => claims,
        Err(reason) => {
            audit::log(
                &state.profile_root,
                "ws_ticket_rejected",
                &[("reason", json!(reason)), ("socket", json!(route_kind))],
            );
            return Err(reason);
        }
    };
    if claims.socket.as_deref() != Some(route_kind) {
        audit::log(
            &state.profile_root,
            "ws_ticket_rejected",
            &[
                ("reason", json!("ticket_socket_mismatch")),
                ("socket", json!(route_kind)),
            ],
        );
        return Err("ticket_invalid");
    }
    if let Some(ticket_profile) = claims.profile.as_deref() {
        let Ok(ticket_scope) = scope::resolve_requested(state, Some(ticket_profile), false) else {
            audit::log(
                &state.profile_root,
                "ws_ticket_rejected",
                &[
                    ("reason", json!("ticket_profile_invalid")),
                    ("socket", json!(route_kind)),
                ],
            );
            return Err("ticket_invalid");
        };
        if let Some(requested) = query
            .get("profile")
            .map(String::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("current"))
        {
            let matches = scope::resolve_requested(state, Some(requested), false)
                .is_ok_and(|resolved| resolved.name.eq_ignore_ascii_case(&ticket_scope.name));
            if !matches {
                audit::log(
                    &state.profile_root,
                    "ws_ticket_rejected",
                    &[
                        ("reason", json!("ticket_profile_mismatch")),
                        ("socket", json!(route_kind)),
                    ],
                );
                return Err("ticket_profile_mismatch");
            }
        }
    }
    let protocol = protocol_ticket.as_ref().map(|_| GATEWAY_WS_PROTOCOL);
    Ok(AuthenticatedWs {
        principal: Principal {
            provider: claims.provider,
            via_cookie: false,
            identity: claims.identity,
            session_id: claims.session_id,
        },
        protocol,
    })
}

pub(super) fn ws_profile_scope(
    state: &GatewayState,
    query: &HashMap<String, String>,
    allow_sibling: bool,
) -> Result<scope::ProfileScope, Response> {
    match scope::resolve_requested(
        state,
        query.get("profile").map(String::as_str),
        allow_sibling,
    ) {
        Ok(resolved) => Ok(resolved),
        Err(error) => {
            if !allow_sibling && matches!(error, scope::ProfileScopeError::NotFound(_)) {
                return Err((
                    StatusCode::FORBIDDEN,
                    axum::Json(json!({
                        "error": "profile_scope_mismatch",
                        "detail": "profile_scope_mismatch",
                    })),
                )
                    .into_response());
            }
            Err(json_error(error.status(), error.detail()))
        }
    }
}

pub(super) fn with_selected_protocol(
    upgrade: WebSocketUpgrade,
    auth: &AuthenticatedWs,
) -> WebSocketUpgrade {
    if auth.protocol.is_some() {
        upgrade.protocols([GATEWAY_WS_PROTOCOL])
    } else {
        upgrade
    }
}

pub(super) struct ConnectionGuard {
    dashboard: Arc<DashboardState>,
    id: u64,
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.dashboard.unregister_ws_connection(self.id);
    }
}

pub(super) fn register_connection(
    state: &GatewayState,
    principal: &Principal,
) -> (ConnectionGuard, CancellationToken) {
    let (id, cancel) = state
        .dashboard
        .register_ws_connection(principal.session_id.clone());
    (
        ConnectionGuard {
            dashboard: Arc::clone(&state.dashboard),
            id,
        },
        cancel,
    )
}

pub(super) async fn send_close(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    code: u16,
    reason: &str,
) {
    let frame = CloseFrame {
        code,
        reason: reason.to_owned().into(),
    };
    let _ = sink.send(Message::Close(Some(frame))).await;
    let _ = sink.close().await;
}

// ---------------------------------------------------------------------------
// /api/ws: ticket-authenticated JSON-RPC chat (upstream tui_gateway protocol)
// ---------------------------------------------------------------------------

pub(super) async fn gateway_ws(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let auth = match ws_authenticate(&state, &headers, &query, "gateway", true) {
        Ok(auth) => auth,
        Err(reason) => return reject_auth(reason),
    };
    if let Err(response) = ws_profile_scope(&state, &query, false) {
        return response;
    }
    let Ok(permit) = state.dashboard.ws_slots.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many open dashboard WebSocket connections",
        );
    };
    let (guard, cancel) = register_connection(&state, &auth.principal);
    let rpc = Arc::clone(&state.ws_chat);
    let upgrade = with_selected_protocol(upgrade, &auth);
    upgrade
        .max_message_size(MAX_WS_FRAME_BYTES)
        .max_frame_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _guard = guard;
            serve_rpc_socket(rpc, socket, cancel).await;
        })
}

async fn serve_rpc_socket(
    rpc: Arc<hermes_rpc::RpcServer>,
    socket: WebSocket,
    cancel: CancellationToken,
) {
    let (server_io, client_io) = tokio::io::duplex(2 * 1024 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let (mut client_read, mut client_write) = tokio::io::split(client_io);
    let server_task = tokio::spawn(async move {
        let _ = hermes_rpc::transport::serve_stdio((*rpc).clone(), server_read, server_write).await;
    });
    let (mut sink, mut incoming) = socket.split();
    let writer_cancel = cancel.clone();
    let writer_task = tokio::spawn(async move {
        let mut reader = BufReader::new(&mut client_read);
        let mut line = String::new();
        loop {
            line.clear();
            tokio::select! {
                biased;
                _ = writer_cancel.cancelled() => {
                    send_close(&mut sink, 4401, "Signed out").await;
                    return;
                }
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
            _ = cancel.cancelled() => break,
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
                if payload.len() > MAX_WS_FRAME_BYTES {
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
    drop(client_write);
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(1), writer_task).await;
}

// ---------------------------------------------------------------------------
// /api/pty: raw PTY bridge with keep-alive registry and replay ring
// ---------------------------------------------------------------------------

fn default_shell_command() -> String {
    if Path::new("/bin/bash").exists() {
        "exec /bin/bash -i".to_owned()
    } else {
        "exec /bin/sh -i".to_owned()
    }
}

enum Outbound {
    Binary(Vec<u8>),
    Text(String),
    Close(u16, String),
}

enum PtyInput {
    Data(Vec<u8>),
    Resize(u16, u16),
    Cancel,
    Oversize,
}

pub(super) fn parse_resize_escape(bytes: &[u8]) -> Option<(u16, u16)> {
    let rest = bytes.strip_prefix(b"\x1b[RESIZE:")?.strip_suffix(b"]")?;
    let text = std::str::from_utf8(rest).ok()?;
    let (cols, rows) = text.split_once(';')?;
    Some((cols.parse().ok()?, rows.parse().ok()?))
}

fn classify_pty_input(bytes: &[u8]) -> PtyInput {
    if bytes.len() > MAX_PTY_INPUT_BYTES {
        return PtyInput::Oversize;
    }
    if let Some((cols, rows)) = parse_resize_escape(bytes) {
        return PtyInput::Resize(rows, cols);
    }
    if bytes.first() == Some(&b'{')
        && let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(bytes)
    {
        match object.get("type").and_then(Value::as_str) {
            Some("cancel") => return PtyInput::Cancel,
            Some("resize") => {
                let cols = object.get("cols").and_then(Value::as_u64);
                let rows = object.get("rows").and_then(Value::as_u64);
                if let (Some(cols), Some(rows)) = (cols, rows) {
                    return PtyInput::Resize(
                        rows.clamp(1, 1000) as u16,
                        cols.clamp(1, 2000) as u16,
                    );
                }
            }
            Some("input") => {
                if let Some(data) = object.get("data").and_then(Value::as_str) {
                    return PtyInput::Data(data.as_bytes().to_vec());
                }
            }
            _ => {}
        }
    }
    PtyInput::Data(bytes.to_vec())
}

fn parse_pty_size(query: &HashMap<String, String>) -> Result<Option<(u16, u16)>, Response> {
    let parse_dimension = |name: &str, max: u16| -> Result<Option<u16>, Response> {
        let Some(raw) = query
            .get(name)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
        else {
            return Ok(None);
        };
        let value = raw.parse::<u32>().map_err(|_| {
            json_error(
                StatusCode::BAD_REQUEST,
                format!("Invalid PTY {name} dimension"),
            )
        })?;
        Ok(Some(value.clamp(1, u32::from(max)) as u16))
    };
    let cols = parse_dimension("cols", 2000)?;
    let rows = parse_dimension("rows", 1000)?;
    Ok(match (rows, cols) {
        (Some(rows), Some(cols)) => Some((rows, cols)),
        (Some(rows), None) => Some((rows, 120)),
        (None, Some(cols)) => Some((30, cols)),
        (None, None) => None,
    })
}

fn raw_query_value(query: &HashMap<String, String>, name: &str) -> Option<String> {
    query
        .get(name)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn is_truthy_flag(query: &HashMap<String, String>, name: &str) -> bool {
    query
        .get(name)
        .map(|value| value.trim().to_ascii_lowercase())
        .is_some_and(|value| matches!(value.as_str(), "1" | "true" | "yes" | "on"))
}

fn pty_host_headers(headers: &HeaderMap) -> Option<(String, &'static str)> {
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())?
        .trim();
    if host.is_empty() {
        return None;
    }
    let https = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(',').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("https"));
    Some((host.to_owned(), if https { "wss" } else { "ws" }))
}

#[allow(clippy::too_many_arguments)]
fn build_pty_spec(
    state: &GatewayState,
    profile: &scope::ProfileScope,
    command: String,
    cwd: PathBuf,
    headers: &HeaderMap,
    resume: Option<&str>,
    workspace_cwd: Option<&Path>,
    channel: Option<&str>,
    marker_path: Option<&Path>,
) -> CommandSpec {
    let mut env: Vec<(String, String)> = vec![
        ("TERM".to_owned(), "xterm-256color".to_owned()),
        ("HERMES_PTY_HOST".to_owned(), "dashboard".to_owned()),
        ("HERMES_TUI_DASHBOARD".to_owned(), "1".to_owned()),
        ("HERMES_TUI_DISABLE_MOUSE".to_owned(), "1".to_owned()),
        ("HERMES_TUI_INLINE".to_owned(), "1".to_owned()),
        ("COLORTERM".to_owned(), "truecolor".to_owned()),
        (
            "HERMES_HOME".to_owned(),
            profile.root.to_string_lossy().into_owned(),
        ),
    ];
    if let Some(path) = marker_path {
        env.push((
            "HERMES_TUI_ACTIVE_SESSION_FILE".to_owned(),
            path.to_string_lossy().into_owned(),
        ));
    }
    if let Some((host, scheme)) = pty_host_headers(headers) {
        let (cred_name, credential) = state.dashboard.sidecar_credential();
        let encoded = percent_encode(&credential);
        if let Some(channel) = channel {
            env.push((
                "HERMES_TUI_SIDECAR_URL".to_owned(),
                format!("{scheme}://{host}/api/pub?channel={channel}&{cred_name}={encoded}"),
            ));
        }
        env.push((
            "HERMES_TUI_GATEWAY_URL".to_owned(),
            format!("{scheme}://{host}/api/ws?{cred_name}={encoded}"),
        ));
    }
    if let Some(resume) = resume {
        env.push(("HERMES_TUI_RESUME".to_owned(), resume.to_owned()));
    }
    if let Some(workspace) = workspace_cwd {
        let rendered = workspace.to_string_lossy().into_owned();
        env.push(("HERMES_CWD".to_owned(), rendered.clone()));
        env.push(("HERMES_TUI_CWD".to_owned(), rendered));
    }
    CommandSpec {
        command,
        cwd,
        env,
        pty: true,
        ..CommandSpec::default()
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn pty_ws(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let auth = match ws_authenticate(&state, &headers, &query, "pty", false) {
        Ok(auth) => auth,
        Err(reason) => return reject_auth(reason),
    };
    let command = raw_query_value(&query, "command")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(default_shell_command);
    if command.chars().count() > MAX_PTY_COMMAND_CHARS {
        return json_error(StatusCode::BAD_REQUEST, "PTY command is too long");
    }
    let cwd_pick = match workspaces::resolve_chat_cwd(query.get("cwd").map(String::as_str)) {
        Ok(cwd) => cwd,
        Err(detail) => return json_error(StatusCode::BAD_REQUEST, detail),
    };
    let profile = match ws_profile_scope(&state, &query, true) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let raw_attach = raw_query_value(&query, "attach");
    if let Some(attach) = raw_attach.as_deref()
        && (attach.chars().count() > MAX_ATTACH_TOKEN_CHARS || attach.contains('\0'))
    {
        return json_error(StatusCode::BAD_REQUEST, "Invalid PTY attach token");
    }
    let raw_resume = raw_query_value(&query, "resume");
    let profile_param = raw_query_value(&query, "profile");
    let initial_size = match parse_pty_size(&query) {
        Ok(size) => size,
        Err(response) => return response,
    };
    let Ok(permit) = state.dashboard.pty_slots.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many open dashboard terminals",
        );
    };
    let (guard, connection_cancel) = register_connection(&state, &auth.principal);
    let upgrade = with_selected_protocol(upgrade, &auth);
    upgrade
        .max_message_size(MAX_PTY_MESSAGE_BYTES)
        .max_frame_size(MAX_PTY_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _guard = guard;
            let channel = pty::channel_from_query(&query);
            let force_fresh = is_truthy_flag(&query, "fresh");
            let markers = state.dashboard.pty_markers();
            let marker_preexisting = channel
                .as_deref()
                .is_some_and(|channel| pty::marker_preexisting(&markers, channel));
            let mut resume = raw_resume.clone();
            let mut marker_path = None;
            if let Some(channel) = channel.as_deref() {
                match pty::marker_file_for_channel(&markers, channel) {
                    Ok(path) => {
                        marker_path = Some(path.clone());
                        if force_fresh {
                            resume = None;
                            pty::clear_marker_file(&path);
                        } else if resume.is_none() {
                            resume = pty::read_active_session_file(&path);
                        }
                    }
                    Err(error) => {
                        send_pty_start_failure(
                            socket,
                            format!(
                                "Chat unavailable: failed to create active-session marker: {error}"
                            ),
                        )
                        .await;
                        return;
                    }
                }
            } else if force_fresh {
                resume = None;
            }
            let implicit_resume =
                if channel.is_some() && !force_fresh && resume.is_some() && resume != raw_resume {
                    resume.clone()
                } else {
                    None
                };
            let initial_text = implicit_resume
                .map(|session_id| json!({"type": "resume", "id": session_id}).to_string());
            let effective_marker_preexisting = if force_fresh {
                false
            } else {
                marker_preexisting
            };
            let workspace_cwd = if resume.is_none() {
                cwd_pick.as_deref()
            } else {
                None
            };
            let spec = build_pty_spec(
                &state,
                &profile,
                command,
                cwd_pick.clone().unwrap_or_else(|| profile.root.clone()),
                &headers,
                resume.as_deref(),
                workspace_cwd,
                channel.as_deref(),
                marker_path.as_deref(),
            );
            if let Some(raw_attach) = raw_attach {
                let holder_pid = pty::lease_holder_pid(&profile.root, raw_resume.as_deref());
                let registry_resume = raw_resume.clone();
                let key = if registry_resume.is_some() || profile_param.is_some() {
                    format!(
                        "{}\0{}\0{}",
                        raw_attach,
                        profile_param.as_deref().unwrap_or(""),
                        registry_resume.as_deref().unwrap_or("")
                    )
                } else {
                    raw_attach.clone()
                };
                run_keepalive_pty(
                    socket,
                    state,
                    spec,
                    raw_attach,
                    raw_resume,
                    &key,
                    channel,
                    marker_path,
                    markers,
                    effective_marker_preexisting,
                    initial_text,
                    initial_size,
                    holder_pid,
                    connection_cancel,
                )
                .await;
            } else {
                let cleanup = if !effective_marker_preexisting {
                    match (channel, marker_path) {
                        (Some(channel), Some(path)) => {
                            Some(pty::marker_cleanup(markers, channel, path))
                        }
                        _ => None,
                    }
                } else {
                    None
                };
                run_legacy_pty(
                    socket,
                    state.dashboard.terminal_runner(),
                    spec,
                    initial_text,
                    initial_size,
                    cleanup,
                )
                .await;
            }
        })
}

#[allow(clippy::too_many_arguments)]
async fn run_keepalive_pty(
    socket: WebSocket,
    state: GatewayState,
    spec: CommandSpec,
    raw_attach: String,
    raw_resume: Option<String>,
    key: &str,
    channel: Option<String>,
    marker_path: Option<PathBuf>,
    markers: pty::MarkerMap,
    marker_preexisting: bool,
    initial_text: Option<String>,
    initial_size: Option<(u16, u16)>,
    holder_pid: Option<u32>,
    connection_cancel: CancellationToken,
) {
    let registry = state.dashboard.pty_registry();
    registry.close_other_sessions(&raw_attach, key).await;
    registry
        .close_orphaned_sessions(raw_resume.as_deref(), key, holder_pid)
        .await;
    let cleanup = match (channel.as_ref(), marker_path.as_ref()) {
        (Some(channel), Some(path)) => Some(pty::marker_cleanup(
            markers.clone(),
            channel.clone(),
            path.clone(),
        )),
        _ => None,
    };
    let attached_result = registry.attach_or_spawn(key, spec, cleanup).await;
    let (session, created) = match attached_result {
        Ok(result) => result,
        Err(error) => {
            if !marker_preexisting
                && let (Some(channel), Some(path)) = (channel.as_deref(), marker_path.as_deref())
            {
                pty::discard_marker(&markers, Some(channel), path);
            }
            send_pty_start_failure(socket, format!("Chat unavailable: {error}")).await;
            return;
        }
    };
    if created {
        if let (Some(channel), Some(path)) = (channel.as_deref(), marker_path.as_deref()) {
            pty::ensure_marker_mapping(&markers, channel, path);
        }
    } else if !marker_preexisting
        && let (Some(channel), Some(path)) = (channel.as_deref(), marker_path.as_deref())
    {
        pty::discard_marker(&markers, Some(channel), path);
    }

    let (mut sink, mut incoming) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<pty::PtyOutbound>(64);
    let viewer_cancel = CancellationToken::new();
    let close_reason: Arc<Mutex<Option<(u16, String)>>> = Arc::new(Mutex::new(None));
    let (viewer_id, attached, _truncated) = session.attach(
        out_tx,
        viewer_cancel.clone(),
        Arc::clone(&close_reason),
        initial_text,
        !created,
    );
    if attached {
        if let Some((rows, cols)) = initial_size {
            session.resize(viewer_id, rows, cols);
        }
        if !created {
            let _ = session.write(viewer_id, pty::TUI_FORCE_REDRAW).await;
        }
    }
    let writer_viewer_cancel = viewer_cancel.clone();
    let writer_connection_cancel = connection_cancel.clone();
    let writer_close_reason = Arc::clone(&close_reason);
    let writer_session = Arc::clone(&session);
    let mut writer_task = tokio::spawn(async move {
        loop {
            tokio::select! {
                biased;
                _ = writer_viewer_cancel.cancelled() => {
                    let frame = writer_close_reason
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .take();
                    let (code, reason) = frame.unwrap_or((1000, String::new()));
                    send_close(&mut sink, code, &reason).await;
                    return;
                }
                _ = writer_connection_cancel.cancelled() => {
                    send_close(&mut sink, 4401, "Signed out").await;
                    return;
                }
                item = out_rx.recv() => {
                    match item {
                        Some(pty::PtyOutbound::Binary(bytes)) => {
                            match tokio::time::timeout(
                                pty::VIEWER_SEND_TIMEOUT,
                                sink.send(Message::Binary(bytes.into())),
                            )
                            .await
                            {
                                Ok(Ok(())) => {}
                                Ok(Err(_)) => break,
                                Err(_) => {
                                    writer_session.record_replay_timeout();
                                    send_close(
                                        &mut sink,
                                        pty::WS_CLOSE_VIEWER_STALLED,
                                        pty::WS_CLOSE_VIEWER_STALLED_REASON,
                                    )
                                    .await;
                                    return;
                                }
                            }
                        }
                        Some(pty::PtyOutbound::Text(text)) => {
                            if sink.send(Message::Text(text.into())).await.is_err() {
                                break;
                            }
                        }
                        Some(pty::PtyOutbound::Close(code, reason)) => {
                            send_close(&mut sink, code, &reason).await;
                            return;
                        }
                        None => break,
                    }
                }
            }
        }
        let _ = sink.close().await;
    });

    if !attached {
        if tokio::time::timeout(Duration::from_secs(2), &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
        }
        return;
    }

    let mut writer_done = false;
    loop {
        tokio::select! {
            biased;
            _ = &mut writer_task => {
                writer_done = true;
                break;
            }
            _ = connection_cancel.cancelled() => break,
            message = incoming.next() => {
                let Some(message) = message else {
                    break;
                };
                let Ok(message) = message else {
                    break;
                };
                let raw: Option<Vec<u8>> = match message {
                    Message::Text(text) => Some(text.as_str().as_bytes().to_vec()),
                    Message::Binary(bytes) => Some(bytes.to_vec()),
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => None,
                };
                let Some(raw) = raw else { continue; };
                match classify_pty_input(&raw) {
                    PtyInput::Data(data) => {
                        let delivered = session.write(viewer_id, &data).await;
                        if !delivered {
                            if !session.is_alive() {
                                *close_reason
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                                    Some((
                                        pty::WS_CLOSE_STALLED_INPUT,
                                        pty::WS_CLOSE_STALLED_INPUT_REASON.to_owned(),
                                    ));
                                viewer_cancel.cancel();
                            }
                            break;
                        }
                    }
                    PtyInput::Resize(rows, cols) => {
                        session.resize(viewer_id, rows, cols);
                    }
                    PtyInput::Cancel => break,
                    PtyInput::Oversize => {
                        *close_reason
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner) =
                            Some((1009, "input too large".to_owned()));
                        viewer_cancel.cancel();
                        break;
                    }
                }
            }
        }
    }
    session.detach(viewer_id);
    if !writer_done
        && tokio::time::timeout(Duration::from_millis(800), &mut writer_task)
            .await
            .is_err()
    {
        writer_task.abort();
    }
}

async fn run_legacy_pty(
    socket: WebSocket,
    runner: Arc<dyn pty::TerminalRunner>,
    spec: CommandSpec,
    initial_text: Option<String>,
    initial_size: Option<(u16, u16)>,
    marker_cleanup: Option<pty::MarkerCleanup>,
) {
    let child = match pty::spawn_direct(runner, spec).await {
        Ok(child) => child,
        Err(error) => {
            if let Some(cleanup) = marker_cleanup.as_ref() {
                cleanup();
            }
            send_pty_start_failure(socket, format!("Chat unavailable: {error}")).await;
            return;
        }
    };
    let pty::PtyChild {
        pid: _,
        output: mut pty_rx,
        control,
        mut exit,
        kill,
    } = child;
    if let Some((rows, cols)) = initial_size
        && let Some(control) = control.as_ref()
    {
        let _ = control.resize(rows, cols);
    }
    let (out_tx, mut out_rx) = mpsc::channel::<Outbound>(128);
    let (mut sink, mut incoming) = socket.split();
    let writer_task = tokio::spawn(async move {
        while let Some(item) = out_rx.recv().await {
            match item {
                Outbound::Binary(bytes) => {
                    if sink.send(Message::Binary(bytes.into())).await.is_err() {
                        return;
                    }
                }
                Outbound::Text(text) => {
                    if sink.send(Message::Text(text.into())).await.is_err() {
                        return;
                    }
                }
                Outbound::Close(code, reason) => {
                    send_close(&mut sink, code, &reason).await;
                    return;
                }
            }
        }
    });
    if let Some(text) = initial_text {
        let _ = out_tx.send(Outbound::Text(text)).await;
    }
    let mut total_output = 0usize;
    let mut pty_open = true;
    let mut exited = false;
    let mut cancelled = false;
    loop {
        tokio::select! {
            biased;
            result = exit.as_mut() => {
                let _ = result;
                exited = true;
                let _ = out_tx.send(Outbound::Close(1000, String::new())).await;
                break;
            }
            message = incoming.next() => {
                let Some(message) = message else { break; };
                let Ok(message) = message else { break; };
                let raw: Option<Vec<u8>> = match message {
                    Message::Text(text) => Some(text.as_str().as_bytes().to_vec()),
                    Message::Binary(bytes) => Some(bytes.to_vec()),
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => None,
                };
                let Some(raw) = raw else { continue; };
                match classify_pty_input(&raw) {
                    PtyInput::Data(data) => {
                        if let Some(control) = control.as_ref()
                            && control.write(&data).is_err()
                        {
                            break;
                        }
                    }
                    PtyInput::Resize(rows, cols) => {
                        if let Some(control) = control.as_ref() {
                            let _ = control.resize(rows, cols);
                        }
                    }
                    PtyInput::Cancel => {
                        cancelled = true;
                        break;
                    }
                    PtyInput::Oversize => {
                        let _ = out_tx.send(Outbound::Text("\r\n[PTY input limit exceeded]\r\n".to_owned())).await;
                        let _ = out_tx.send(Outbound::Close(1009, "input too large".to_owned())).await;
                        cancelled = true;
                        break;
                    }
                }
            }
            chunk = pty_rx.recv(), if pty_open => {
                match chunk {
                    Some(bytes) => {
                        total_output = total_output.saturating_add(bytes.len());
                        if total_output > MAX_PTY_OUTPUT_BYTES {
                            let _ = out_tx.send(Outbound::Text("\r\n[PTY output limit reached]\r\n".to_owned())).await;
                            let _ = out_tx.send(Outbound::Close(1009, "output too large".to_owned())).await;
                            cancelled = true;
                            break;
                        }
                        if out_tx.send(Outbound::Binary(bytes)).await.is_err() {
                            break;
                        }
                    }
                    None => pty_open = false,
                }
            }
        }
    }
    drop(control);
    if !exited {
        (kill)();
        let _ = tokio::time::timeout(Duration::from_secs(1), exit.as_mut()).await;
    } else {
        let _ = cancelled;
    }
    if let Some(cleanup) = marker_cleanup.as_ref() {
        cleanup();
    }
    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_secs(1), writer_task).await;
}

async fn send_pty_start_failure(mut socket: WebSocket, message: String) {
    let text = format!(
        "\r\n\x1b[31m{}\x1b[0m\r\n",
        message.replace(['\r', '\n'], " ")
    );
    let _ = socket.send(Message::Text(text.into())).await;
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code: 1011,
            reason: "pty start failed".into(),
        })))
        .await;
    let _ = socket.close().await;
}

// ---------------------------------------------------------------------------
// /api/console: curated command engine + shell fallback over the terminal runner
// ---------------------------------------------------------------------------

enum ConsoleEvent {
    Output {
        stream: &'static str,
        bytes: Vec<u8>,
    },
    Done(i64),
}

struct ActiveConsole {
    id: u64,
    command: String,
    runner: Arc<dyn pty::TerminalRunner>,
    pid: u32,
    events: mpsc::Receiver<ConsoleEvent>,
    started: Instant,
    output_chars: usize,
    cancelled: bool,
    timed_out: bool,
    truncated: bool,
}

enum ConsoleItem {
    Socket(Option<Result<Message, axum::Error>>),
    Event(Option<ConsoleEvent>),
    Timeout,
    SignedOut,
}

pub(super) async fn console_ws(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let auth = match ws_authenticate(&state, &headers, &query, "console", false) {
        Ok(auth) => auth,
        Err(reason) => return reject_auth(reason),
    };
    let requested_label = raw_query_value(&query, "profile");
    let profile = match ws_profile_scope(&state, &query, true) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let Ok(permit) = state.dashboard.console_slots.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many open dashboard console connections",
        );
    };
    let (guard, cancel) = register_connection(&state, &auth.principal);
    let upgrade = with_selected_protocol(upgrade, &auth);
    upgrade
        .max_message_size(MAX_CONSOLE_MESSAGE_BYTES)
        .max_frame_size(MAX_CONSOLE_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _guard = guard;
            run_console(
                socket,
                state,
                profile,
                requested_label.unwrap_or_else(|| "current".to_owned()),
                cancel,
            )
            .await;
        })
}

async fn console_send(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    frame: Value,
) {
    let _ = sink.send(Message::Text(frame.to_string().into())).await;
}

async fn console_send_complete(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    id: Option<u64>,
    status: &str,
    command: Option<&str>,
    prompt: &str,
) {
    let mut frame = serde_json::Map::new();
    frame.insert("type".to_owned(), json!("complete"));
    if let Some(id) = id {
        frame.insert("id".to_owned(), json!(id));
    }
    frame.insert("status".to_owned(), json!(status));
    if let Some(command) = command {
        frame.insert("command".to_owned(), json!(command));
    }
    frame.insert("prompt".to_owned(), json!(prompt));
    console_send(sink, Value::Object(frame)).await;
}

async fn console_send_error(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    message: &str,
    id: Option<u64>,
    command: Option<&str>,
    prompt: Option<&str>,
) {
    let mut frame = serde_json::Map::new();
    frame.insert("type".to_owned(), json!("error"));
    if let Some(id) = id {
        frame.insert("id".to_owned(), json!(id));
    }
    frame.insert("message".to_owned(), json!(message));
    if let Some(command) = command {
        frame.insert("command".to_owned(), json!(command));
    }
    if let Some(prompt) = prompt {
        frame.insert("prompt".to_owned(), json!(prompt));
    }
    console_send(sink, Value::Object(frame)).await;
}

fn spawn_console_reader(
    mut stream: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
    name: &'static str,
    tx: mpsc::Sender<ConsoleEvent>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = [0u8; 4096];
        loop {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if tx
                        .send(ConsoleEvent::Output {
                            stream: name,
                            bytes: buffer[..count].to_vec(),
                        })
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        }
    })
}

async fn spawn_console_command(
    runner: Arc<dyn pty::TerminalRunner>,
    cwd: &Path,
    id: u64,
    command: String,
) -> io::Result<ActiveConsole> {
    let spec = CommandSpec {
        command: command.clone(),
        cwd: cwd.to_path_buf(),
        timeout: CONSOLE_COMMAND_TIMEOUT.as_secs(),
        ..CommandSpec::default()
    };
    let spawn_runner = Arc::clone(&runner);
    let spawned = tokio::task::spawn_blocking(move || spawn_runner.spawn(spec))
        .await
        .map_err(|error| io::Error::other(error.to_string()))??;
    let pid = spawned.pid;
    let (tx, events) = mpsc::channel::<ConsoleEvent>(64);
    let mut readers = Vec::new();
    if let Some(stdout) = spawned.stdout {
        readers.push(spawn_console_reader(stdout, "stdout", tx.clone()));
    }
    if let Some(stderr) = spawned.stderr {
        readers.push(spawn_console_reader(stderr, "stderr", tx.clone()));
    }
    let mut exit = spawned.exit;
    tokio::spawn(async move {
        let code = exit.as_mut().await.unwrap_or(-1);
        for reader in readers {
            let _ = reader.await;
        }
        let _ = tx.send(ConsoleEvent::Done(code)).await;
    });
    Ok(ActiveConsole {
        id,
        command,
        runner,
        pid,
        events,
        started: Instant::now(),
        output_chars: 0,
        cancelled: false,
        timed_out: false,
        truncated: false,
    })
}

async fn finish_console_command(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    active: &ActiveConsole,
    exit_code: i64,
) {
    if active.cancelled {
        console_send_complete(
            sink,
            Some(active.id),
            "cancelled",
            Some(&active.command),
            console::PROMPT,
        )
        .await;
    } else if active.timed_out {
        console_send_error(
            sink,
            "Command timed out. Hermes Console returned to the prompt.",
            Some(active.id),
            Some(&active.command),
            None,
        )
        .await;
        console_send_complete(
            sink,
            Some(active.id),
            "timeout",
            Some(&active.command),
            console::PROMPT,
        )
        .await;
    } else if active.truncated {
        console_send_error(
            sink,
            "Console output limit exceeded.",
            Some(active.id),
            Some(&active.command),
            None,
        )
        .await;
        console_send_complete(
            sink,
            Some(active.id),
            "error",
            Some(&active.command),
            console::PROMPT,
        )
        .await;
    } else if exit_code == 0 {
        console_send_complete(
            sink,
            Some(active.id),
            "ok",
            Some(&active.command),
            console::PROMPT,
        )
        .await;
    } else {
        console_send_error(
            sink,
            &format!("Command exited with status {exit_code}."),
            Some(active.id),
            Some(&active.command),
            None,
        )
        .await;
        console_send_complete(
            sink,
            Some(active.id),
            "error",
            Some(&active.command),
            console::PROMPT,
        )
        .await;
    }
}

async fn send_console_result(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    result: console::ConsoleResult,
    command_id: u64,
) -> bool {
    let command = result.command.clone();
    match result.status {
        console::ConsoleStatus::Ok => {
            if !result.output.is_empty() {
                console_send(
                    sink,
                    json!({
                        "type": "output",
                        "id": command_id,
                        "stream": "stdout",
                        "data": result.output,
                        "command": command,
                    }),
                )
                .await;
            }
            console_send_complete(
                sink,
                Some(command_id),
                "ok",
                Some(&command),
                console::PROMPT,
            )
            .await;
        }
        console::ConsoleStatus::Error => {
            console_send_error(
                sink,
                if result.output.is_empty() {
                    "Command failed."
                } else {
                    result.output.as_str()
                },
                Some(command_id),
                Some(&command),
                None,
            )
            .await;
            console_send_complete(
                sink,
                Some(command_id),
                "error",
                Some(&command),
                console::PROMPT,
            )
            .await;
        }
        console::ConsoleStatus::ConfirmRequired => {
            console_send(
                sink,
                json!({
                    "type": "confirm_required",
                    "id": command_id,
                    "command": command,
                    "message": if result.confirmation_message.is_empty() {
                        format!("Run `{command}`?")
                    } else {
                        result.confirmation_message.clone()
                    },
                    "prompt": console::PROMPT,
                }),
            )
            .await;
            console_send_complete(
                sink,
                Some(command_id),
                "confirm_required",
                Some(&command),
                console::PROMPT,
            )
            .await;
        }
        console::ConsoleStatus::Clear => {
            console_send(sink, json!({"type": "clear", "id": command_id})).await;
            console_send_complete(
                sink,
                Some(command_id),
                "clear",
                Some(&command),
                console::PROMPT,
            )
            .await;
        }
        console::ConsoleStatus::Exit => {
            console_send_complete(sink, Some(command_id), "exit", Some(&command), "").await;
            return false;
        }
    }
    true
}

async fn run_console(
    socket: WebSocket,
    state: GatewayState,
    profile_scope: scope::ProfileScope,
    profile_label: String,
    cancel: CancellationToken,
) {
    let (mut sink, mut incoming) = socket.split();
    console_send(
        &mut sink,
        json!({"type": "ready", "profile": profile_label, "prompt": console::PROMPT}),
    )
    .await;
    let runner = state.dashboard.terminal_runner();
    let mut engine = console::ConsoleEngine::new(console::profile_scope(
        &profile_scope.name,
        &profile_scope.root,
    ));
    let mut active: Option<ActiveConsole> = None;
    let mut pending_confirmation: Option<String> = None;
    let mut command_id = 0u64;
    loop {
        let item = if let Some(command) = active.as_mut() {
            let remaining = CONSOLE_COMMAND_TIMEOUT.saturating_sub(command.started.elapsed());
            let sleep = tokio::time::sleep(remaining);
            tokio::pin!(sleep);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => ConsoleItem::SignedOut,
                message = incoming.next() => ConsoleItem::Socket(message),
                event = command.events.recv() => ConsoleItem::Event(event),
                _ = &mut sleep => ConsoleItem::Timeout,
            }
        } else {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => ConsoleItem::SignedOut,
                message = incoming.next() => ConsoleItem::Socket(message),
            }
        };
        match item {
            ConsoleItem::SignedOut => {
                send_close(&mut sink, 4401, "Signed out").await;
                break;
            }
            ConsoleItem::Timeout => {
                if let Some(command) = active.as_mut() {
                    command.timed_out = true;
                    command.runner.signal(command.pid, Signal::Kill);
                }
            }
            ConsoleItem::Event(Some(ConsoleEvent::Output { stream, bytes })) => {
                if let Some(command) = active.as_mut() {
                    let text = String::from_utf8_lossy(&bytes);
                    let remaining = MAX_CONSOLE_OUTPUT_CHARS.saturating_sub(command.output_chars);
                    let data: String = text.chars().take(remaining).collect();
                    command.output_chars =
                        command.output_chars.saturating_add(data.chars().count());
                    if !data.is_empty() {
                        console_send(
                            &mut sink,
                            json!({
                                "type": "output",
                                "id": command.id,
                                "stream": stream,
                                "data": data,
                                "command": command.command,
                            }),
                        )
                        .await;
                    }
                    if command.output_chars >= MAX_CONSOLE_OUTPUT_CHARS {
                        command.truncated = true;
                        command.runner.signal(command.pid, Signal::Kill);
                    }
                }
            }
            ConsoleItem::Event(Some(ConsoleEvent::Done(code))) => {
                if let Some(command) = active.as_ref() {
                    finish_console_command(&mut sink, command, code).await;
                }
                active = None;
            }
            ConsoleItem::Event(None) => {
                if let Some(command) = active.as_ref() {
                    finish_console_command(&mut sink, command, 0).await;
                }
                active = None;
            }
            ConsoleItem::Socket(None) => break,
            ConsoleItem::Socket(Some(Err(_))) => break,
            ConsoleItem::Socket(Some(Ok(message))) => {
                let raw: Option<Vec<u8>> = match message {
                    Message::Text(text) => Some(text.as_str().as_bytes().to_vec()),
                    Message::Binary(bytes) => Some(bytes.to_vec()),
                    Message::Close(_) => break,
                    Message::Ping(_) | Message::Pong(_) => None,
                };
                let Some(raw) = raw else { continue };
                let payload: Value = match serde_json::from_slice(&raw) {
                    Ok(Value::Object(object)) => Value::Object(object),
                    Ok(_) | Err(_) => {
                        console_send_error(
                            &mut sink,
                            "Console frames must be JSON objects.",
                            None,
                            None,
                            Some(console::PROMPT),
                        )
                        .await;
                        continue;
                    }
                };
                let frame_type = payload
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                match frame_type.as_str() {
                    "ping" => {
                        console_send(
                            &mut sink,
                            json!({"type": "pong", "prompt": console::PROMPT}),
                        )
                        .await;
                    }
                    "cancel" => {
                        if let Some(command) = active.as_mut() {
                            command.cancelled = true;
                            command.runner.signal(command.pid, Signal::Kill);
                        } else if pending_confirmation.take().is_some() {
                            console_send_complete(
                                &mut sink,
                                None,
                                "cancelled",
                                None,
                                console::PROMPT,
                            )
                            .await;
                        } else {
                            console_send_complete(&mut sink, None, "idle", None, console::PROMPT)
                                .await;
                        }
                    }
                    "confirm" => {
                        if active.is_some() {
                            console_send_error(
                                &mut sink,
                                "A console command is already running.",
                                None,
                                None,
                                Some(console::PROMPT),
                            )
                            .await;
                            continue;
                        }
                        let Some(pending) = pending_confirmation.as_deref() else {
                            console_send_error(
                                &mut sink,
                                "No command is waiting for confirmation.",
                                None,
                                None,
                                Some(console::PROMPT),
                            )
                            .await;
                            continue;
                        };
                        let command = payload
                            .get("command")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|command| !command.is_empty())
                            .unwrap_or(pending);
                        if command != pending {
                            console_send_error(
                                &mut sink,
                                "Confirmation does not match the pending command.",
                                None,
                                None,
                                Some(console::PROMPT),
                            )
                            .await;
                            continue;
                        }
                        let command = pending.to_owned();
                        pending_confirmation = None;
                        command_id += 1;
                        let result = engine.execute(&command, true).await;
                        if !send_console_result(&mut sink, result, command_id).await {
                            let _ = sink
                                .send(Message::Close(Some(CloseFrame {
                                    code: 1000,
                                    reason: String::new().into(),
                                })))
                                .await;
                            break;
                        }
                    }
                    "input" | "command" => {
                        if active.is_some() {
                            console_send_error(
                                &mut sink,
                                "A console command is already running.",
                                None,
                                None,
                                Some(console::PROMPT),
                            )
                            .await;
                            continue;
                        }
                        let line = payload
                            .get("line")
                            .or_else(|| payload.get("command"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_owned();
                        if line.is_empty() {
                            console_send_complete(&mut sink, None, "ok", None, console::PROMPT)
                                .await;
                            continue;
                        }
                        if line.chars().count() > MAX_CONSOLE_LINE_CHARS {
                            console_send_error(
                                &mut sink,
                                "Console command is too long.",
                                None,
                                None,
                                Some(console::PROMPT),
                            )
                            .await;
                            continue;
                        }
                        if pending_confirmation.is_some() {
                            console_send_error(
                                &mut sink,
                                "Confirm or cancel the pending command before running another one.",
                                None,
                                None,
                                Some(console::PROMPT),
                            )
                            .await;
                            continue;
                        }
                        command_id += 1;
                        if engine.should_run_in_shell(&line) {
                            match spawn_console_command(
                                Arc::clone(&runner),
                                &profile_scope.root,
                                command_id,
                                line.clone(),
                            )
                            .await
                            {
                                Ok(command) => active = Some(command),
                                Err(error) => {
                                    console_send_error(
                                        &mut sink,
                                        &format!("Failed to start command: {error}"),
                                        Some(command_id),
                                        Some(&line),
                                        None,
                                    )
                                    .await;
                                    console_send_complete(
                                        &mut sink,
                                        Some(command_id),
                                        "error",
                                        Some(&line),
                                        console::PROMPT,
                                    )
                                    .await;
                                }
                            }
                        } else {
                            let result = engine.execute(&line, false).await;
                            if result.status == console::ConsoleStatus::ConfirmRequired {
                                pending_confirmation = Some(result.command.clone());
                            }
                            if !send_console_result(&mut sink, result, command_id).await {
                                let _ = sink
                                    .send(Message::Close(Some(CloseFrame {
                                        code: 1000,
                                        reason: String::new().into(),
                                    })))
                                    .await;
                                break;
                            }
                        }
                    }
                    other => {
                        console_send_error(
                            &mut sink,
                            &format!(
                                "Unsupported console frame: {}",
                                if other.is_empty() { "?" } else { other }
                            ),
                            None,
                            None,
                            Some(console::PROMPT),
                        )
                        .await;
                    }
                }
            }
        }
    }
    if let Some(command) = active.as_ref() {
        command.runner.signal(command.pid, Signal::Kill);
    }
    let _ = sink.close().await;
}

// ---------------------------------------------------------------------------
// /api/pub + /api/events: bounded channel broadcast sidecars
// ---------------------------------------------------------------------------

fn valid_channel(channel: &str) -> bool {
    !channel.is_empty()
        && channel.chars().count() <= MAX_EVENT_CHANNEL_CHARS
        && channel
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

fn event_channel(query: &HashMap<String, String>) -> Result<String, Response> {
    let channel = query.get("channel").map(String::as_str).unwrap_or("");
    if !valid_channel(channel) {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid channel (1-128 characters: letters, digits, ., _, -)",
        ));
    }
    Ok(channel.to_owned())
}

fn acquire_event_permit(
    state: &GatewayState,
) -> Result<tokio::sync::OwnedSemaphorePermit, Response> {
    state
        .dashboard
        .ws_slots
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            json_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Too many open dashboard WebSocket connections",
            )
        })
}

pub(super) async fn pub_ws(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let auth = match ws_authenticate(&state, &headers, &query, "pub", true) {
        Ok(auth) => auth,
        Err(reason) => return reject_auth(reason),
    };
    if let Err(response) = ws_profile_scope(&state, &query, false) {
        return response;
    }
    let channel = match event_channel(&query) {
        Ok(channel) => channel,
        Err(response) => return response,
    };
    let permit = match acquire_event_permit(&state) {
        Ok(permit) => permit,
        Err(response) => return response,
    };
    let (guard, cancel) = register_connection(&state, &auth.principal);
    let dashboard = state.dashboard.clone();
    let upgrade = with_selected_protocol(upgrade, &auth);
    upgrade
        .max_message_size(MAX_EVENT_FRAME_BYTES)
        .max_frame_size(MAX_EVENT_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _guard = guard;
            let (mut sink, mut incoming) = socket.split();
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        send_close(&mut sink, 4401, "Signed out").await;
                        break;
                    }
                    message = incoming.next() => {
                        let Some(message) = message else { break };
                        let Ok(message) = message else { break };
                        match message {
                            Message::Text(text) => {
                                if text.as_str().len() > MAX_EVENT_FRAME_BYTES {
                                    break;
                                }
                                if dashboard
                                    .broadcast_event(&channel, text.as_str().to_owned())
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Message::Binary(bytes) => {
                                if bytes.len() > MAX_EVENT_FRAME_BYTES {
                                    break;
                                }
                                if let Ok(text) = String::from_utf8(bytes.to_vec())
                                    && dashboard.broadcast_event(&channel, text).is_err()
                                {
                                    break;
                                }
                            }
                            Message::Close(_) => break,
                            Message::Ping(_) | Message::Pong(_) => {}
                        }
                    }
                }
            }
        })
}

pub(super) async fn events_ws(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let auth = match ws_authenticate(&state, &headers, &query, "events", false) {
        Ok(auth) => auth,
        Err(reason) => return reject_auth(reason),
    };
    if let Err(response) = ws_profile_scope(&state, &query, false) {
        return response;
    }
    let channel = match event_channel(&query) {
        Ok(channel) => channel,
        Err(response) => return response,
    };
    let receiver = match state.dashboard.subscribe_channel(&channel) {
        Ok(receiver) => receiver,
        Err(message) => return json_error(StatusCode::SERVICE_UNAVAILABLE, message),
    };
    let permit = match acquire_event_permit(&state) {
        Ok(permit) => permit,
        Err(response) => {
            state.dashboard.cleanup_channel(&channel);
            return response;
        }
    };
    let (guard, cancel) = register_connection(&state, &auth.principal);
    let dashboard = state.dashboard.clone();
    let upgrade = with_selected_protocol(upgrade, &auth);
    upgrade
        .max_message_size(MAX_EVENT_FRAME_BYTES)
        .max_frame_size(MAX_EVENT_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _guard = guard;
            let (mut sink, mut incoming) = socket.split();
            let mut receiver: broadcast::Receiver<String> = receiver;
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        send_close(&mut sink, 4401, "Signed out").await;
                        break;
                    }
                    result = receiver.recv() => {
                        match result {
                            Ok(payload) => {
                                if sink.send(Message::Text(payload.into())).await.is_err() {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                                let warning = json!({"type": "lagged", "channel": channel, "skipped": skipped});
                                if sink.send(Message::Text(warning.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                    message = incoming.next() => {
                        match message {
                            Some(Ok(Message::Close(_))) | None => break,
                            Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {}
                            Some(Ok(_)) => {}
                            Some(Err(_)) => break,
                        }
                    }
                }
            }
            dashboard.cleanup_channel(&channel);
        })
}
