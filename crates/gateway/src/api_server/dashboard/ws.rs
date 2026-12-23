//! Ticket-authenticated dashboard WebSockets: `/api/ws` JSON-RPC chat, `/api/pty` raw PTY
//! bridge and `/api/console` JSON command console.
//!
//! Bounded port of upstream `hermes_cli/web_routers/chat_ws.py` and
//! `hermes_cli/web_server_chat.py` gates. Chat upgrades accept a single-use ticket minted by
//! `POST /api/auth/ws-ticket` (or the deployment token / session cookie fallback), then
//! bridge the existing `hermes-rpc` JSON-RPC server (streaming, replay, resume) over
//! WebSocket frames. PTY/console upgrades share the same auth gate and bridge the local
//! terminal execution backend (`hermes-exec`) with frame-size, output and concurrency caps,
//! killing the child process on disconnect/cancel.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use futures_util::{SinkExt, StreamExt};
use hermes_exec::{CommandSpec, ExecBackend, Signal};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{broadcast, mpsc};

use super::super::GatewayState;
use super::{AuthOutcome, Principal, audit, authenticate, json_error};

pub(super) fn is_ws_path(path: &str) -> bool {
    matches!(
        path,
        "/api/ws" | "/api/pty" | "/api/console" | "/api/pub" | "/api/events"
    )
}

const MAX_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_PTY_MESSAGE_BYTES: usize = 128 * 1024;
const MAX_PTY_INPUT_BYTES: usize = 64 * 1024;
const MAX_PTY_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_PTY_COMMAND_CHARS: usize = 4096;
const MAX_CONSOLE_MESSAGE_BYTES: usize = 128 * 1024;
const MAX_CONSOLE_LINE_CHARS: usize = 4096;
const MAX_CONSOLE_OUTPUT_CHARS: usize = 50_000;
const CONSOLE_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
const CONSOLE_PROMPT: &str = "hermes> ";
const MAX_EVENT_FRAME_BYTES: usize = 1024 * 1024;
const MAX_EVENT_CHANNEL_CHARS: usize = 128;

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

fn ws_authenticate(
    state: &GatewayState,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<Principal, &'static str> {
    if let Some(ticket) = query
        .get("ticket")
        .map(String::as_str)
        .filter(|ticket| !ticket.is_empty())
    {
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
        return Ok(Principal {
            provider: claims.provider,
            via_cookie: false,
            identity: claims.identity,
        });
    }
    if let Some(token) = query
        .get("token")
        .map(String::as_str)
        .filter(|token| !token.is_empty())
    {
        if state.dashboard.token_matches(token) {
            return Ok(Principal::token(false));
        }
        audit::log(
            &state.profile_root,
            "ws_ticket_rejected",
            &[("reason", json!("token_mismatch"))],
        );
        return Err("token_mismatch");
    }
    match authenticate(&state.dashboard, headers) {
        AuthOutcome::Authenticated(principal) => Ok(principal),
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

fn reject_auth(reason: &'static str) -> Response {
    match reason {
        "no_cookie" | "invalid_or_expired_session" | "token_mismatch" | "ticket_invalid" => {
            unauthorized(reason)
        }
        _ => unauthorized(reason),
    }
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
    let _principal = match ws_authenticate(&state, &headers, &query) {
        Ok(principal) => principal,
        Err(reason) => return reject_auth(reason),
    };
    let Ok(permit) = state.dashboard.ws_slots.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many open dashboard WebSocket connections",
        );
    };
    let rpc = Arc::clone(&state.ws_chat);
    upgrade
        .max_message_size(MAX_WS_FRAME_BYTES)
        .max_frame_size(MAX_WS_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            serve_rpc_socket(rpc, socket).await;
        })
}

async fn serve_rpc_socket(rpc: Arc<hermes_rpc::RpcServer>, socket: WebSocket) {
    let (server_io, client_io) = tokio::io::duplex(2 * 1024 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let (mut client_read, mut client_write) = tokio::io::split(client_io);
    let server_task = tokio::spawn(async move {
        let _ = hermes_rpc::transport::serve_stdio((*rpc).clone(), server_read, server_write).await;
    });
    let (mut sink, mut incoming) = socket.split();
    let writer_task = tokio::spawn(async move {
        let mut reader = BufReader::new(&mut client_read);
        let mut line = String::new();
        loop {
            line.clear();
            let read = reader.read_line(&mut line).await.unwrap_or_default();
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
        let _ = sink.close().await;
    });
    loop {
        let Some(message) = incoming.next().await else {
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
    drop(client_write);
    let _ = tokio::time::timeout(Duration::from_secs(2), server_task).await;
    let _ = tokio::time::timeout(Duration::from_secs(1), writer_task).await;
}

// ---------------------------------------------------------------------------
// /api/pty: raw PTY bridge
// ---------------------------------------------------------------------------

fn default_shell_command() -> String {
    if Path::new("/bin/bash").exists() {
        "exec /bin/bash -i".to_owned()
    } else {
        "exec /bin/sh -i".to_owned()
    }
}

pub(super) async fn pty_ws(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let principal = match ws_authenticate(&state, &headers, &query) {
        Ok(principal) => principal,
        Err(reason) => return reject_auth(reason),
    };
    let command = query
        .get("command")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(default_shell_command);
    if command.chars().count() > MAX_PTY_COMMAND_CHARS {
        return json_error(StatusCode::BAD_REQUEST, "PTY command is too long");
    }
    let cwd = match query.get("cwd").filter(|value| !value.trim().is_empty()) {
        Some(raw) => match std::fs::canonicalize(raw.trim()) {
            Ok(path) if path.is_dir() => path,
            _ => return json_error(StatusCode::BAD_REQUEST, "Invalid PTY working directory"),
        },
        None => state.profile_root.clone(),
    };
    let Ok(permit) = state.dashboard.pty_slots.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many open dashboard terminals",
        );
    };
    upgrade
        .max_message_size(MAX_PTY_MESSAGE_BYTES)
        .max_frame_size(MAX_PTY_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _principal = principal;
            run_pty(socket, command, cwd).await;
        })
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

fn parse_resize_escape(bytes: &[u8]) -> Option<(u16, u16)> {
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

async fn spawn_output_reader(
    mut stream: Box<dyn tokio::io::AsyncRead + Send + Unpin>,
    tx: mpsc::Sender<Vec<u8>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = [0u8; 8192];
        loop {
            match stream.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if tx.send(buffer[..count].to_vec()).await.is_err() {
                        break;
                    }
                }
            }
        }
    })
}

async fn run_pty(socket: WebSocket, command: String, cwd: PathBuf) {
    let backend = match hermes_exec::resolve("local") {
        Ok(backend) => backend,
        Err(error) => {
            send_pty_start_failure(socket, format!("Chat unavailable: {error}")).await;
            return;
        }
    };
    let spec = CommandSpec {
        command,
        cwd,
        pty: true,
        ..CommandSpec::default()
    };
    let spawned = match backend.spawn(&spec) {
        Ok(spawned) => spawned,
        Err(error) => {
            send_pty_start_failure(socket, format!("Chat unavailable: {error}")).await;
            return;
        }
    };
    let hermes_exec::Spawned {
        pid,
        stdout,
        stderr,
        control,
        exit,
        ..
    } = spawned;
    let mut exit = exit;
    let (pty_tx, mut pty_rx) = mpsc::channel::<Vec<u8>>(64);
    let mut readers = Vec::new();
    if let Some(stdout) = stdout {
        readers.push(spawn_output_reader(stdout, pty_tx.clone()).await);
    }
    if let Some(stderr) = stderr {
        readers.push(spawn_output_reader(stderr, pty_tx.clone()).await);
    }
    drop(pty_tx);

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
                    let frame = CloseFrame {
                        code,
                        reason: reason.into(),
                    };
                    let _ = sink.send(Message::Close(Some(frame))).await;
                    let _ = sink.close().await;
                    return;
                }
            }
        }
    });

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
        backend.signal(pid, Signal::Kill);
        let _ = tokio::time::timeout(Duration::from_secs(1), exit.as_mut()).await;
    } else {
        let _ = cancelled;
    }
    for reader in readers {
        reader.abort();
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
// /api/console: JSON command console over the terminal runtime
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
    backend: Arc<dyn ExecBackend>,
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
}

pub(super) async fn console_ws(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let principal = match ws_authenticate(&state, &headers, &query) {
        Ok(principal) => principal,
        Err(reason) => return reject_auth(reason),
    };
    let Ok(permit) = state.dashboard.console_slots.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many open dashboard console connections",
        );
    };
    upgrade
        .max_message_size(MAX_CONSOLE_MESSAGE_BYTES)
        .max_frame_size(MAX_CONSOLE_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _principal = principal;
            run_console(socket, state).await;
        })
}

async fn console_send(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    frame: Value,
) {
    let _ = sink.send(Message::Text(frame.to_string().into())).await;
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

fn spawn_console_command(
    backend: Arc<dyn ExecBackend>,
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
    let spawned = backend.spawn(&spec)?;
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
        backend,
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
        console_send(
            sink,
            json!({
                "type": "complete",
                "id": active.id,
                "status": "cancelled",
                "command": active.command,
                "prompt": CONSOLE_PROMPT,
            }),
        )
        .await;
    } else if active.timed_out {
        console_send(
            sink,
            json!({
                "type": "error",
                "id": active.id,
                "message": "Command timed out. Hermes Console returned to the prompt.",
                "command": active.command,
            }),
        )
        .await;
        console_send(
            sink,
            json!({
                "type": "complete",
                "id": active.id,
                "status": "timeout",
                "command": active.command,
                "prompt": CONSOLE_PROMPT,
            }),
        )
        .await;
    } else if active.truncated {
        console_send(
            sink,
            json!({
                "type": "error",
                "id": active.id,
                "message": "Console output limit exceeded.",
                "command": active.command,
            }),
        )
        .await;
        console_send(
            sink,
            json!({
                "type": "complete",
                "id": active.id,
                "status": "error",
                "command": active.command,
                "prompt": CONSOLE_PROMPT,
            }),
        )
        .await;
    } else if exit_code == 0 {
        console_send(
            sink,
            json!({
                "type": "complete",
                "id": active.id,
                "status": "ok",
                "command": active.command,
                "prompt": CONSOLE_PROMPT,
            }),
        )
        .await;
    } else {
        console_send(
            sink,
            json!({
                "type": "error",
                "id": active.id,
                "message": format!("Command exited with status {exit_code}."),
                "command": active.command,
            }),
        )
        .await;
        console_send(
            sink,
            json!({
                "type": "complete",
                "id": active.id,
                "status": "error",
                "command": active.command,
                "prompt": CONSOLE_PROMPT,
            }),
        )
        .await;
    }
}

async fn run_console(socket: WebSocket, state: GatewayState) {
    let (mut sink, mut incoming) = socket.split();
    console_send(
        &mut sink,
        json!({"type": "ready", "profile": "current", "prompt": CONSOLE_PROMPT}),
    )
    .await;
    let backend = match hermes_exec::resolve("local") {
        Ok(backend) => backend,
        Err(error) => {
            console_send(&mut sink, json!({"type": "error", "message": format!("Console unavailable: {error}"), "prompt": ""})).await;
            let _ = sink
                .send(Message::Close(Some(CloseFrame {
                    code: 1011,
                    reason: "console unavailable".into(),
                })))
                .await;
            return;
        }
    };
    let mut active: Option<ActiveConsole> = None;
    let mut command_id = 0u64;
    loop {
        let item = if let Some(command) = active.as_mut() {
            let remaining = CONSOLE_COMMAND_TIMEOUT.saturating_sub(command.started.elapsed());
            let sleep = tokio::time::sleep(remaining);
            tokio::pin!(sleep);
            tokio::select! {
                message = incoming.next() => ConsoleItem::Socket(message),
                event = command.events.recv() => ConsoleItem::Event(event),
                _ = &mut sleep => ConsoleItem::Timeout,
            }
        } else {
            ConsoleItem::Socket(incoming.next().await)
        };
        match item {
            ConsoleItem::Timeout => {
                if let Some(command) = active.as_mut() {
                    command.timed_out = true;
                    command.backend.signal(command.pid, Signal::Kill);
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
                        command.backend.signal(command.pid, Signal::Kill);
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
                    Ok(_) => {
                        console_send(
                            &mut sink,
                            json!({"type": "error", "message": "Console frames must be JSON objects.", "prompt": CONSOLE_PROMPT}),
                        )
                        .await;
                        continue;
                    }
                    Err(_) => {
                        console_send(
                            &mut sink,
                            json!({"type": "error", "message": "Console frames must be JSON objects.", "prompt": CONSOLE_PROMPT}),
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
                        console_send(&mut sink, json!({"type": "pong", "prompt": CONSOLE_PROMPT}))
                            .await;
                    }
                    "cancel" => {
                        if let Some(command) = active.as_mut() {
                            command.cancelled = true;
                            command.backend.signal(command.pid, Signal::Kill);
                        } else {
                            console_send(
                                &mut sink,
                                json!({"type": "complete", "status": "idle", "prompt": CONSOLE_PROMPT}),
                            )
                            .await;
                        }
                    }
                    "confirm" => {
                        console_send(
                            &mut sink,
                            json!({
                                "type": "error",
                                "message": "No command is waiting for confirmation.",
                                "prompt": CONSOLE_PROMPT,
                            }),
                        )
                        .await;
                    }
                    "input" | "command" => {
                        if active.is_some() {
                            console_send(
                                &mut sink,
                                json!({
                                    "type": "error",
                                    "message": "A console command is already running.",
                                    "prompt": CONSOLE_PROMPT,
                                }),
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
                            console_send(
                                &mut sink,
                                json!({"type": "complete", "status": "ok", "prompt": CONSOLE_PROMPT}),
                            )
                            .await;
                            continue;
                        }
                        if line.chars().count() > MAX_CONSOLE_LINE_CHARS {
                            console_send(
                                &mut sink,
                                json!({
                                    "type": "error",
                                    "message": "Console command is too long.",
                                    "prompt": CONSOLE_PROMPT,
                                }),
                            )
                            .await;
                            continue;
                        }
                        command_id += 1;
                        match spawn_console_command(
                            Arc::clone(&backend),
                            &state.profile_root,
                            command_id,
                            line.clone(),
                        ) {
                            Ok(command) => active = Some(command),
                            Err(error) => {
                                console_send(
                                    &mut sink,
                                    json!({
                                        "type": "error",
                                        "id": command_id,
                                        "message": format!("Failed to start command: {error}"),
                                        "command": line,
                                    }),
                                )
                                .await;
                                console_send(
                                    &mut sink,
                                    json!({
                                        "type": "complete",
                                        "id": command_id,
                                        "status": "error",
                                        "command": line,
                                        "prompt": CONSOLE_PROMPT,
                                    }),
                                )
                                .await;
                            }
                        }
                    }
                    other => {
                        console_send(
                            &mut sink,
                            json!({
                                "type": "error",
                                "message": format!("Unsupported console frame: {}", if other.is_empty() { "?" } else { other }),
                                "prompt": CONSOLE_PROMPT,
                            }),
                        )
                        .await;
                    }
                }
            }
        }
    }
    if let Some(command) = active.as_ref() {
        command.backend.signal(command.pid, Signal::Kill);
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
    if let Err(reason) = ws_authenticate(&state, &headers, &query) {
        return reject_auth(reason);
    }
    let channel = match event_channel(&query) {
        Ok(channel) => channel,
        Err(response) => return response,
    };
    let permit = match acquire_event_permit(&state) {
        Ok(permit) => permit,
        Err(response) => return response,
    };
    let dashboard = state.dashboard.clone();
    upgrade
        .max_message_size(MAX_EVENT_FRAME_BYTES)
        .max_frame_size(MAX_EVENT_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let (_sink, mut incoming) = socket.split();
            while let Some(message) = incoming.next().await {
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
        })
}

pub(super) async fn events_ws(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if let Err(reason) = ws_authenticate(&state, &headers, &query) {
        return reject_auth(reason);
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
    let dashboard = state.dashboard.clone();
    upgrade
        .max_message_size(MAX_EVENT_FRAME_BYTES)
        .max_frame_size(MAX_EVENT_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let (mut sink, mut incoming) = socket.split();
            let mut receiver: broadcast::Receiver<String> = receiver;
            loop {
                tokio::select! {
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
