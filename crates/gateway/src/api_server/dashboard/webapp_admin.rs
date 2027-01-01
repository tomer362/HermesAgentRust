//! Webapp-only routes: one-use window/launch handoffs, browser socket tickets, host-terminal
//! WebSocket and the Bot Desktop RFB display WebSocket.
//!
//! Bounded port of `hermes_cli/web_routers/{webapp,display}.py` +
//! `hermes_cli/web_server_surface.py` + `hermes_cli/web_session_sockets.py` +
//! `hermes_cli/web_host_terminal*`: surface policy table (`serve`/`dashboard`/`gateway`/`webapp`),
//! private-lifecycle handoff gating (webapp surface with `auth_required == false` only), one-use
//! 30s window tickets and 60s launch tickets bound to a credential generation (never storing the
//! token), same-origin window-session redemption, socket tickets scoped to one socket/profile,
//! ticket-only host terminal authorization (with injectable [`HostTerminalTransport`]) and
//! display tickets minted by `display.observe` (single-use, pinned to profile home + viewer id,
//! injectable [`DisplayTransport`]). Host/origin/auth checks run before upgrade; inner failures
//! close with upstream codes (4401/4403/4001/1003/4410).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Extension, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use hermes_exec::{CommandSpec, Signal};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::super::GatewayState;
use super::ws;
use super::{Principal, audit, json_error, scope};

pub(super) const WINDOW_TICKET_TTL_SECONDS: u64 = 30;
#[allow(dead_code)]
pub(super) const LAUNCH_TICKET_TTL_SECONDS: u64 = 60;
pub(super) const MAX_WINDOW_TICKETS: usize = 128;
const SOCKET_TICKET_TTL_SECONDS: u64 = 30;
const MAX_HOST_TERMINAL_MESSAGE_BYTES: usize = 512 * 1024;
const MAX_HOST_TERMINAL_INPUT_BYTES: usize = 64 * 1024;
const MAX_HOST_TERMINAL_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_DISPLAY_FRAME_BYTES: usize = 1024 * 1024;
const HOST_TERMINAL_META_PREFIX: &str = "\0HERMES_TERMINAL_META:";

#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub(super) struct SurfacePolicy {
    pub(super) serves_spa: bool,
    pub(super) html_token: bool,
    pub(super) host_terminal: bool,
    pub(super) launch_link: bool,
    pub(super) gateway_ticket: bool,
    pub(super) own_origin_cookie_writes: bool,
    pub(super) web_access: bool,
    pub(super) browser_files: bool,
    pub(super) desktop_plugins: bool,
    pub(super) ui_preferences: bool,
    pub(super) client_direct_voice: bool,
    pub(super) gateway_connections: bool,
}

pub(super) fn surface_policy(surface: &str) -> SurfacePolicy {
    match surface {
        "serve" => SurfacePolicy {
            serves_spa: false,
            html_token: true,
            host_terminal: false,
            launch_link: false,
            gateway_ticket: false,
            own_origin_cookie_writes: false,
            web_access: false,
            browser_files: false,
            desktop_plugins: false,
            ui_preferences: false,
            client_direct_voice: true,
            gateway_connections: false,
        },
        "dashboard" => SurfacePolicy {
            serves_spa: true,
            html_token: true,
            host_terminal: false,
            launch_link: false,
            gateway_ticket: false,
            own_origin_cookie_writes: false,
            web_access: false,
            browser_files: false,
            desktop_plugins: false,
            ui_preferences: false,
            client_direct_voice: true,
            gateway_connections: false,
        },
        "webapp" => SurfacePolicy {
            serves_spa: true,
            html_token: false,
            host_terminal: true,
            launch_link: true,
            gateway_ticket: true,
            own_origin_cookie_writes: true,
            web_access: true,
            browser_files: true,
            desktop_plugins: true,
            ui_preferences: true,
            client_direct_voice: false,
            gateway_connections: true,
        },
        _ => SurfacePolicy {
            serves_spa: true,
            html_token: true,
            host_terminal: false,
            launch_link: false,
            gateway_ticket: false,
            own_origin_cookie_writes: false,
            web_access: true,
            browser_files: false,
            desktop_plugins: false,
            ui_preferences: false,
            client_direct_voice: true,
            gateway_connections: false,
        },
    }
}

#[derive(Clone, Debug)]
pub(super) struct WindowTicketRecord {
    pub(super) expires_at: std::time::Instant,
    pub(super) generation: u64,
    pub(super) launch: bool,
}

pub(super) fn private_launch(state: &GateBackend) -> bool {
    let policy = surface_policy(&state.dashboard.ui_surface());
    policy.launch_link && !state.dashboard.auth_required()
}

pub(super) type GateBackend = GatewayState;

fn private_webapp_denied() -> Response {
    json_error(
        StatusCode::NOT_FOUND,
        "Private Webapp window handoff is unavailable",
    )
}

pub(super) fn random_url_token() -> String {
    let mut bytes = [0u8; 32];
    let first = uuid::Uuid::new_v4().simple();
    let second = uuid::Uuid::new_v4().simple();
    let mut raw = first.to_string();
    raw.push_str(&second.to_string());
    let source = raw.as_bytes();
    let count = source.len().min(bytes.len());
    bytes[..count].copy_from_slice(&source[..count]);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[allow(dead_code)]
pub(super) fn mint_launch_ticket(state: &GatewayState) -> Result<String, ()> {
    state
        .dashboard
        .mint_window_ticket(true, Duration::from_secs(LAUNCH_TICKET_TTL_SECONDS))
}

#[allow(dead_code)]
pub(super) fn mint_printed_launch_ticket(state: &GatewayState) -> Result<String, ()> {
    state
        .dashboard
        .mint_window_ticket(false, Duration::from_secs(LAUNCH_TICKET_TTL_SECONDS))
}

fn peer_is_server_user() -> bool {
    cfg!(target_os = "windows")
}

pub(super) fn default_launch_peer_owner() -> Arc<dyn Fn() -> bool + Send + Sync> {
    Arc::new(peer_is_server_user)
}

fn launch_peer_allowed(state: &GatewayState) -> bool {
    (state.dashboard.launch_peer_owner())()
}

fn host_terminal_request_allowed(state: &GatewayState) -> bool {
    let policy = surface_policy(&state.dashboard.ui_surface());
    if !policy.host_terminal {
        return false;
    }
    if state.dashboard.auth_required() {
        return true;
    }
    state
        .dashboard
        .bound_host()
        .as_deref()
        .is_none_or(super::is_loopback_host)
}

fn set_no_store_header(headers: &mut HeaderMap) {
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
}

// ---------------------------------------------------------------------------
// Ticket minting routes
// ---------------------------------------------------------------------------

/// `POST /api/webapp/window-ticket`.
pub(super) async fn issue_window_ticket(State(state): State<GatewayState>) -> Response {
    if !private_launch(&state) {
        return private_webapp_denied();
    }
    match state
        .dashboard
        .mint_window_ticket(false, Duration::from_secs(WINDOW_TICKET_TTL_SECONDS))
    {
        Ok(ticket) => {
            let mut response = Json(json!({"ticket": ticket})).into_response();
            set_no_store_header(response.headers_mut());
            response
        }
        Err(()) => json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many pending Webapp windows; try again shortly",
        ),
    }
}

struct SocketPolicy {
    policy_field: fn(&SurfacePolicy) -> bool,
    checks_profile: bool,
}

fn socket_policy(socket: &str) -> Option<SocketPolicy> {
    match socket {
        "gateway" => Some(SocketPolicy {
            policy_field: |policy| policy.gateway_ticket,
            checks_profile: true,
        }),
        "host-terminal" => Some(SocketPolicy {
            policy_field: |policy| policy.host_terminal,
            checks_profile: false,
        }),
        "speak-stream" | "transcribe-stream" => Some(SocketPolicy {
            policy_field: |policy| policy.gateway_ticket,
            checks_profile: false,
        }),
        "relay" => Some(SocketPolicy {
            policy_field: |policy| policy.gateway_connections,
            checks_profile: false,
        }),
        _ => None,
    }
}

/// `POST /api/webapp/socket-ticket?socket=&profile=`.
pub(super) async fn issue_socket_ticket(
    State(state): State<GatewayState>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let socket = query.get("socket").map(|value| value.trim()).unwrap_or("");
    let Some(spec) = socket_policy(socket) else {
        return json_error(StatusCode::BAD_REQUEST, "Unknown socket");
    };
    let surface = state.dashboard.ui_surface();
    let policy = surface_policy(&surface);
    if !(spec.policy_field)(&policy) {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Webapp {socket} tickets are unavailable on this surface"),
        );
    }
    let mut profile = None;
    if spec.checks_profile
        && let Some(raw) = query
            .get("profile")
            .map(|value| value.trim())
            .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case("current"))
    {
        match scope::resolve_requested_gated(&state, Some(raw), true) {
            Ok(resolved) => profile = Some(resolved.name),
            Err(error) => return json_error(error.status(), error.detail()),
        }
    }
    let ticket = state.dashboard.mint_ticket_scoped(
        &principal,
        Some(socket.to_owned()),
        profile,
        Duration::from_secs(SOCKET_TICKET_TTL_SECONDS),
    );
    audit::log(
        &state.profile_root,
        "ws_ticket_minted",
        &[
            ("provider", json!(principal.provider)),
            ("user_id", json!(principal.identity.user_id)),
            ("socket", json!(socket)),
            ("surface", json!(surface)),
        ],
    );
    let mut response = Json(json!({
        "ticket": ticket,
        "ttl_seconds": SOCKET_TICKET_TTL_SECONDS,
    }))
    .into_response();
    set_no_store_header(response.headers_mut());
    response
}

// ---------------------------------------------------------------------------
// Window handoff redemption and pages
// ---------------------------------------------------------------------------

/// `POST /webapp/window-session`.
pub(super) async fn redeem_window_ticket(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if !private_launch(&state) {
        return private_webapp_denied();
    }
    let origins: Vec<&str> = headers
        .get_all(header::ORIGIN)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .collect();
    let same_origin = origins.len() == 1
        && super::parse_origin(origins[0])
            .zip(super::request_authority(&headers))
            .is_some_and(|(origin, target)| origin == target);
    if !same_origin {
        return json_error(
            StatusCode::FORBIDDEN,
            "Webapp window handoff requires a same-origin request",
        );
    }
    let ticket = headers
        .get("x-hermes-window-ticket")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .trim();
    if ticket.is_empty() {
        return json_error(
            StatusCode::FORBIDDEN,
            "Webapp window link expired or was already used; open a new window",
        );
    }
    let peer_allowed = || launch_peer_allowed(&state);
    match state.dashboard.redeem_window_ticket(ticket, peer_allowed) {
        Ok(token) => {
            let mut response = Json(json!({"token": token})).into_response();
            set_no_store_header(response.headers_mut());
            response
        }
        Err(_) => json_error(
            StatusCode::FORBIDDEN,
            "Webapp window link expired or was already used; open a new window",
        ),
    }
}

const LAUNCH_SCRIPT: &str = r#"
const basePath = __BASE_PATH__;
const params = new URLSearchParams(location.hash.slice(1));
history.replaceState(null, '', location.pathname);
const ticket = params.get('ticket') || '';
const show = message => { document.getElementById('status').textContent = message; };
const fail = () => show('This launch link was already used or has expired. Run hermes webapp again for a new one.');
if (!/^[A-Za-z0-9_-]{43}$/.test(ticket)) {
  fail();
} else {
  fetch(`${basePath}/webapp/window-session`, {
    method: 'POST', credentials: 'same-origin', headers: {'X-Hermes-Window-Ticket': ticket}
  }).then(response => response.ok ? response.json() : Promise.reject()).then(({token}) => {
    if (typeof token !== 'string' || !/^[A-Za-z0-9_-]{43}$/.test(token)) throw new Error();
    try {
      sessionStorage.setItem(`hermes.webapp.session.v1:${JSON.stringify([location.origin, basePath])}`, token);
    } catch {
      show('This browser does not let the Webapp keep its sign-in in this tab. Allow site data for this '
        + 'address, then run hermes webapp again.');
      return;
    }
    const target = new URL(`${basePath}/`, location.origin);
    target.search = params.get('query') || '';
    location.replace(target.href);
  }).catch(fail);
}
"#;

const WINDOW_SCRIPT: &str = r#"
const basePath = __BASE_PATH__;
const params = new URLSearchParams(location.hash.slice(1));
history.replaceState(null, '', location.pathname);
const id = params.get('channel') || '';
const status = document.getElementById('status');
if (!/^[a-f0-9-]{36}$/.test(id)) {
  status.textContent = 'Open this window from an authorized Hermes Webapp tab.';
} else {
  const channel = new BroadcastChannel(`hermes.webapp.window:${id}`);
  let receiving = false;
  let finished = false;
  const controller = new AbortController();
  const fail = message => {
    if (finished) return;
    finished = true;
    controller.abort();
    status.textContent = message;
    channel.postMessage({type: 'error'});
    channel.close();
    clearTimeout(timeout);
  };
  const timeout = setTimeout(() => fail('This window link expired. Open a new window from the original tab.'), 30000);
  channel.onmessage = async event => {
    if (receiving) return;
    if (event.data?.error) { fail(event.data.error); return; }
    const ticket = event.data?.ticket;
    if (typeof ticket !== 'string' || !/^[A-Za-z0-9_-]{43}$/.test(ticket)) return;
    receiving = true;
    try {
      const response = await fetch(`${basePath}/webapp/window-session`, {
        method: 'POST', credentials: 'same-origin',
        headers: {'X-Hermes-Window-Ticket': ticket}, signal: controller.signal
      });
      if (!response.ok) throw new Error('Window authorization expired. Open a new window from the original tab.');
      const {token} = await response.json();
      if (finished) return;
      if (typeof token !== 'string' || !/^[A-Za-z0-9_-]{43}$/.test(token)) throw new Error('Invalid window authorization.');
      sessionStorage.setItem(`hermes.webapp.session.v1:${JSON.stringify([location.origin, basePath])}`, token);
      const target = new URL(`${basePath}/`, location.origin);
      target.search = params.get('query') || '';
      target.hash = params.get('route') || '/';
      channel.postMessage({type: 'done'});
      finished = true;
      clearTimeout(timeout);
      channel.close();
      location.replace(target.href);
    } catch (error) { fail(error.message || 'Could not authorize this window. Open it again from the original tab.'); }
  };
  channel.postMessage({type: 'ready'});
}
"#;

pub(super) fn normalise_prefix(raw: Option<&str>) -> String {
    let Some(raw) = raw else {
        return String::new();
    };
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() || !trimmed.starts_with('/') {
        return String::new();
    }
    let valid = trimmed.split('/').skip(1).all(|segment| {
        !segment.is_empty()
            && segment != "."
            && segment != ".."
            && segment.len() <= 64
            && segment
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.' | '~'))
    });
    if valid {
        trimmed.to_owned()
    } else {
        String::new()
    }
}

fn handoff_page(headers: &HeaderMap, title: &str, status: &str, script: &str) -> Response {
    let prefix = normalise_prefix(
        headers
            .get("x-forwarded-prefix")
            .and_then(|value| value.to_str().ok()),
    );
    let base_path_json = serde_json::to_string(&prefix)
        .unwrap_or_else(|_| "\"\"".to_owned())
        .replace("</", "<\\/");
    let script = script.replace("__BASE_PATH__", &base_path_json);
    let nonce = random_url_token();
    let html = format!(
        "<!doctype html><meta charset=\"utf-8\"><meta name=\"referrer\" content=\"no-referrer\"><title>{title}</title><p id=\"status\">{status}</p><script nonce=\"{nonce}\">{script}</script>"
    );
    let mut response = (StatusCode::OK, html).into_response();
    let response_headers = response.headers_mut();
    response_headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    response_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response_headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    let csp = format!(
        "default-src 'none'; script-src 'nonce-{nonce}'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
    );
    if let Ok(value) = HeaderValue::from_str(&csp) {
        response_headers.insert(header::CONTENT_SECURITY_POLICY, value);
    }
    response
}

/// `GET /webapp/launch`.
pub(super) async fn launch_page(State(state): State<GatewayState>, headers: HeaderMap) -> Response {
    if !private_launch(&state) {
        return private_webapp_denied();
    }
    handoff_page(
        &headers,
        "Opening Hermes",
        "Opening Hermes Webapp…",
        LAUNCH_SCRIPT,
    )
}

/// `GET /webapp/window`.
pub(super) async fn child_window_page(
    State(state): State<GatewayState>,
    headers: HeaderMap,
) -> Response {
    if !private_launch(&state) {
        return private_webapp_denied();
    }
    handoff_page(
        &headers,
        "Opening Hermes",
        "Authorizing this Hermes window…",
        WINDOW_SCRIPT,
    )
}

// ---------------------------------------------------------------------------
// Host terminal transport seam
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(super) enum HostTerminalCommand {
    Input(Vec<u8>),
    Resize { cols: u16, rows: u16 },
}

pub(super) struct HostTerminalSession {
    pub(super) pid: u32,
    pub(super) shell: String,
    pub(super) cwd: PathBuf,
    pub(super) output: mpsc::Receiver<Vec<u8>>,
    pub(super) commands: mpsc::Sender<HostTerminalCommand>,
}

#[async_trait]
pub(in crate::api_server::dashboard) trait HostTerminalTransport:
    Send + Sync
{
    async fn spawn(
        &self,
        profile_root: &Path,
        cwd: &Path,
        cols: u16,
        rows: u16,
    ) -> Result<HostTerminalSession, String>;
}

pub(in crate::api_server::dashboard) fn default_host_terminal_transport(
    runner: Arc<dyn super::pty::TerminalRunner>,
) -> Arc<dyn HostTerminalTransport> {
    Arc::new(DefaultHostTerminalTransport { runner })
}

struct DefaultHostTerminalTransport {
    runner: Arc<dyn super::pty::TerminalRunner>,
}

fn default_host_shell() -> (String, String) {
    if cfg!(target_os = "windows") {
        return ("cmd.exe".to_owned(), "cmd".to_owned());
    }
    if let Some(shell) = std::env::var("SHELL")
        .ok()
        .filter(|value| value.starts_with('/') && Path::new(value).is_file())
    {
        let name = Path::new(&shell)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("sh")
            .to_owned();
        return (shell, name);
    }
    for (path, name) in [
        ("/bin/zsh", "zsh"),
        ("/bin/bash", "bash"),
        ("/bin/sh", "sh"),
    ] {
        if Path::new(path).is_file() {
            return (path.to_owned(), name.to_owned());
        }
    }
    ("/bin/sh".to_owned(), "sh".to_owned())
}

#[async_trait]
impl HostTerminalTransport for DefaultHostTerminalTransport {
    async fn spawn(
        &self,
        profile_root: &Path,
        cwd: &Path,
        _cols: u16,
        _rows: u16,
    ) -> Result<HostTerminalSession, String> {
        let (shell_path, shell_name) = default_host_shell();
        let shell = if shell_name == "cmd" {
            format!("\"{shell_path}\"")
        } else {
            format!("exec \"{shell_path}\" -i")
        };
        let spec = CommandSpec {
            command: shell,
            cwd: cwd.to_path_buf(),
            env: vec![
                ("TERM".to_owned(), "xterm-256color".to_owned()),
                ("COLORTERM".to_owned(), "truecolor".to_owned()),
                ("HERMES_DESKTOP_TERMINAL".to_owned(), "1".to_owned()),
                ("HERMES_HOME".to_owned(), profile_root.display().to_string()),
            ],
            pty: true,
            ..CommandSpec::default()
        };
        let child = super::pty::spawn_direct(Arc::clone(&self.runner), spec)
            .await
            .map_err(|error| error.to_string())?;
        let super::pty::PtyChild {
            pid,
            output,
            control,
            kill,
            ..
        } = child;
        let (command_tx, mut command_rx) = mpsc::channel::<HostTerminalCommand>(64);
        let control_for_task = control;
        let kill_for_task = kill;
        let pid_for_task = pid;
        let runner_for_task = Arc::clone(&self.runner);
        tokio::spawn(async move {
            while let Some(command) = command_rx.recv().await {
                match command {
                    HostTerminalCommand::Input(data) => {
                        if let Some(control) = &control_for_task {
                            let _ = control.write(&data);
                        }
                    }
                    HostTerminalCommand::Resize { cols, rows } => {
                        if let Some(control) = &control_for_task {
                            let _ = control.resize(rows, cols);
                        }
                    }
                }
            }
            kill_for_task();
            runner_for_task.signal(pid_for_task, Signal::Kill);
        });
        Ok(HostTerminalSession {
            pid,
            shell: shell_name,
            cwd: cwd.to_path_buf(),
            output,
            commands: command_tx,
        })
    }
}

fn parse_dimension(raw: Option<&String>, default: u16, max: u16) -> Result<u16, Response> {
    let Some(raw) = raw
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    else {
        return Ok(default);
    };
    match raw.parse::<u32>() {
        Ok(value) if (1..=u32::from(max)).contains(&value) => Ok(value as u16),
        _ => Err(json_error(
            StatusCode::BAD_REQUEST,
            format!("dimension must be between 1 and {max}"),
        )),
    }
}

fn resolve_host_cwd(profile_root: &Path, raw: Option<&String>) -> Result<PathBuf, Response> {
    let Some(raw) = raw
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    else {
        return Ok(profile_root.to_path_buf());
    };
    let path = if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        PathBuf::from(home).join(rest)
    } else if raw == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        PathBuf::from(home)
    } else {
        let candidate = PathBuf::from(raw);
        if candidate.is_absolute() {
            candidate
        } else {
            profile_root.join(candidate)
        }
    };
    if path.is_dir() {
        Ok(path)
    } else {
        Err(json_error(
            StatusCode::BAD_REQUEST,
            "cwd must be an existing directory",
        ))
    }
}

async fn close_socket(socket: WebSocket, code: u16, reason: &str) {
    let (mut sink, _incoming) = socket.split();
    let _ = sink
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.to_owned().into(),
        })))
        .await;
    let _ = sink.close().await;
}

fn metadata_frame(token: &str, shell: &str, cwd: &Path, closed: bool) -> Message {
    let payload = if closed {
        json!({"terminalId": token, "closed": true})
    } else {
        json!({
            "shell": shell,
            "terminalId": token,
            "cwd": cwd.display().to_string(),
            "reconnected": false,
            "retentionSeconds": 900,
            "truncated": false,
        })
    };
    Message::Text(format!("{HOST_TERMINAL_META_PREFIX}{payload}").into())
}

fn host_terminal_input(bytes: &[u8]) -> HostTerminalCommand {
    if let Some((cols, rows)) = ws::parse_resize_escape(bytes) {
        return HostTerminalCommand::Resize { cols, rows };
    }
    if bytes.first() == Some(&b'{')
        && let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(bytes)
        && object.get("type").and_then(Value::as_str) == Some("resize")
        && let (Some(cols), Some(rows)) = (
            object.get("cols").and_then(Value::as_u64),
            object.get("rows").and_then(Value::as_u64),
        )
    {
        return HostTerminalCommand::Resize {
            cols: cols.clamp(1, 2000) as u16,
            rows: rows.clamp(1, 1000) as u16,
        };
    }
    HostTerminalCommand::Input(bytes.to_vec())
}

/// `WEBSOCKET /api/host-terminal`.
pub(super) async fn host_terminal_ws(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    let auth = match ws::ws_authenticate_ticket_only(&state, &headers, &query, "host-terminal") {
        Ok(auth) => auth,
        Err(reason) => return ws::reject_auth(reason),
    };
    if !ws::websocket_origin_allowed(&headers) {
        return json_error(StatusCode::FORBIDDEN, "Origin mismatch");
    }
    if !host_terminal_request_allowed(&state) {
        return json_error(
            StatusCode::FORBIDDEN,
            "host terminal requires authenticated Webapp",
        );
    }
    let profile = match ws::ws_profile_scope(&state, &query, true) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let cwd = match resolve_host_cwd(&profile.root, query.get("cwd")) {
        Ok(cwd) => cwd,
        Err(response) => return response,
    };
    let cols = match parse_dimension(query.get("cols"), 80, 2000) {
        Ok(cols) => cols,
        Err(response) => return response,
    };
    let rows = match parse_dimension(query.get("rows"), 24, 1000) {
        Ok(rows) => rows,
        Err(response) => return response,
    };
    let Ok(permit) = state
        .dashboard
        .host_terminal_slots
        .clone()
        .try_acquire_owned()
    else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many open host terminals",
        );
    };
    let (guard, cancel) = ws::register_connection(&state, &auth.principal);
    let transport = state.dashboard.host_terminal_transport();
    audit::log(
        &state.profile_root,
        "host_terminal_open",
        &[
            ("provider", json!(auth.principal.provider)),
            ("user_id", json!(auth.principal.identity.user_id)),
            ("profile", json!(profile.name)),
        ],
    );
    upgrade
        .max_message_size(MAX_HOST_TERMINAL_MESSAGE_BYTES)
        .max_frame_size(MAX_HOST_TERMINAL_MESSAGE_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _guard = guard;
            let session = match transport
                .spawn(&profile.root, &cwd, cols, rows)
                .await
            {
                Ok(session) => session,
                Err(_) => {
                    let (mut sink, _incoming) = socket.split();
                    let _ = sink
                        .send(Message::Text(
                            "\r\n\x1b[31mCould not start a host terminal.\x1b[0m\r\n"
                                .to_owned()
                                .into(),
                        ))
                        .await;
                    let _ = sink
                        .send(Message::Close(Some(CloseFrame {
                            code: 1011,
                            reason: "host terminal failed".into(),
                        })))
                        .await;
                    let _ = sink.close().await;
                    return;
                }
            };
            let HostTerminalSession {
                pid: _pid,
                shell,
                cwd,
                mut output,
                commands,
            } = session;
            let token = random_url_token();
            let (mut sink, mut incoming) = socket.split();
            if sink
                .send(metadata_frame(&token, &shell, &cwd, false))
                .await
                .is_err()
            {
                return;
            }
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        ws::send_close(&mut sink, 4401, "Signed out").await;
                        break;
                    }
                    chunk = output.recv() => {
                        match chunk {
                            Some(bytes) => {
                                for part in bytes.chunks(MAX_HOST_TERMINAL_OUTPUT_BYTES) {
                                    if sink.send(Message::Binary(part.to_vec().into())).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            None => {
                                let _ = sink.send(metadata_frame(&token, &shell, &cwd, true)).await;
                                ws::send_close(&mut sink, 4410, "Process exited").await;
                                break;
                            }
                        }
                    }
                    message = incoming.next() => {
                        let Some(message) = message else { break };
                        let Ok(message) = message else { break };
                        match message {
                            Message::Text(text) => {
                                let bytes = text.as_str().as_bytes();
                                if bytes.len() > MAX_HOST_TERMINAL_INPUT_BYTES {
                                    ws::send_close(&mut sink, 1009, "Message too big").await;
                                    break;
                                }
                                if commands.try_send(host_terminal_input(bytes)).is_err() {
                                    ws::send_close(&mut sink, 1013, "Terminal input busy").await;
                                    break;
                                }
                            }
                            Message::Binary(bytes) => {
                                if bytes.len() > MAX_HOST_TERMINAL_INPUT_BYTES {
                                    ws::send_close(&mut sink, 1009, "Message too big").await;
                                    break;
                                }
                                if commands.try_send(host_terminal_input(&bytes)).is_err() {
                                    ws::send_close(&mut sink, 1013, "Terminal input busy").await;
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

// ---------------------------------------------------------------------------
// Display transport seam + `/api/display/ws`
// ---------------------------------------------------------------------------

pub(super) struct DisplaySession {
    pub(super) inbound: mpsc::Receiver<Vec<u8>>,
    pub(super) outbound: mpsc::Sender<Vec<u8>>,
}

pub(in crate::api_server::dashboard) trait DisplayTransport:
    Send + Sync
{
    fn open(&self, profile_root: &Path) -> Result<DisplaySession, String>;
}

pub(in crate::api_server::dashboard) fn default_display_transport() -> Arc<dyn DisplayTransport> {
    Arc::new(UnavailableDisplayTransport)
}

struct UnavailableDisplayTransport;

impl DisplayTransport for UnavailableDisplayTransport {
    fn open(&self, _profile_root: &Path) -> Result<DisplaySession, String> {
        Err("Bot Desktop is not running".to_owned())
    }
}

/// `WEBSOCKET /api/display/ws?display_ticket=...`.
pub(super) async fn display_ws(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if !ws::websocket_origin_allowed(&headers) {
        return json_error(StatusCode::FORBIDDEN, "Origin mismatch");
    }
    let Ok(permit) = state.dashboard.display_slots.clone().try_acquire_owned() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Too many open display viewers",
        );
    };
    let (guard, cancel) = ws::register_connection(&state, &Principal::token(false));
    let ticket = query
        .get("display_ticket")
        .map(|value| value.trim().to_owned())
        .unwrap_or_default();
    let info = if ticket.is_empty() {
        None
    } else {
        state.ws_chat.consume_display_ticket(&ticket)
    };
    let transport = state.dashboard.display_transport();
    upgrade
        .max_message_size(MAX_DISPLAY_FRAME_BYTES)
        .max_frame_size(MAX_DISPLAY_FRAME_BYTES)
        .on_upgrade(move |socket| async move {
            let _permit = permit;
            let _guard = guard;
            let Some(info) = info else {
                close_socket(
                    socket,
                    4401,
                    "display ticket missing, expired or used",
                )
                .await;
                return;
            };
            let profile_root = PathBuf::from(&info.hermes_home);
            let session = match transport.open(&profile_root) {
                Ok(session) => session,
                Err(_) => {
                    close_socket(socket, 4001, "Bot Desktop is not running").await;
                    return;
                }
            };
            let DisplaySession {
                mut inbound,
                outbound,
            } = session;
            let (mut sink, mut incoming) = socket.split();
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        ws::send_close(&mut sink, 4401, "Signed out").await;
                        break;
                    }
                    frame = inbound.recv() => {
                        match frame {
                            Some(bytes) => {
                                for part in bytes.chunks(MAX_DISPLAY_FRAME_BYTES) {
                                    if sink.send(Message::Binary(part.to_vec().into())).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            None => {
                                ws::send_close(&mut sink, 4001, "Bot Desktop is not running").await;
                                break;
                            }
                        }
                    }
                    message = incoming.next() => {
                        let Some(message) = message else { break };
                        let Ok(message) = message else { break };
                        match message {
                            Message::Binary(bytes) => {
                                if bytes.len() > MAX_DISPLAY_FRAME_BYTES {
                                    ws::send_close(&mut sink, 1003, "RFB frame too large").await;
                                    break;
                                }
                                if outbound.send(bytes.to_vec()).await.is_err() {
                                    ws::send_close(&mut sink, 4001, "Bot Desktop is not running").await;
                                    break;
                                }
                            }
                            Message::Text(_) => {
                                ws::send_close(&mut sink, 1003, "RFB is binary").await;
                                break;
                            }
                            Message::Close(_) => break,
                            Message::Ping(_) | Message::Pong(_) => {}
                        }
                    }
                }
            }
        })
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/webapp/window-ticket", post(issue_window_ticket))
        .route("/api/webapp/socket-ticket", post(issue_socket_ticket))
        .route("/webapp/window-session", post(redeem_window_ticket))
        .route("/webapp/launch", get(launch_page))
        .route("/webapp/window", get(child_window_page))
        .route("/api/host-terminal", get(host_terminal_ws))
        .route("/api/display/ws", get(display_ws))
}
