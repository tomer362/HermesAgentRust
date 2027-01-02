//! Dashboard webhook subscription endpoints (`/api/webhooks`, `/api/webhooks/enable`,
//! `/api/webhooks/{name}`, `/api/webhooks/{name}/enabled`), ported from upstream
//! `hermes_cli/web_routers/ops.py` over the same JSON store the CLI and gateway hot-reload.
//! Secrets are redacted on read and surfaced exactly once on create; a re-POST preserves an
//! existing route's signature pin unless an explicit scheme is sent.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, State};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::scope;
use super::{json_error, state_write_lock};
use crate::webhook::subscriptions::{self, ReplaceError};

/// Coalescing window for repeated auto-restart spawns of the same profile (upstream
/// `GATEWAY_RESTART_COOLDOWN_SECONDS`).
pub(in crate::api_server::dashboard) const GATEWAY_RESTART_COOLDOWN_SECONDS: f64 = 10.0;
const RESTART_LOG_MAX_BYTES: u64 = 256 * 1024;
const RESTART_REASON_MAX_CHARS: usize = 300;

/// Result of the best-effort post-enable gateway restart seam.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api_server::dashboard) struct GatewayRestartOutcome {
    pub started: bool,
    pub pid: Option<u32>,
    pub action: String,
    pub error: Option<String>,
    pub busy: bool,
}

/// Injectable gateway restart launcher used by `POST /api/webhooks/enable` and the gateway
/// lifecycle routes. The save stays authoritative: a failure is reported as `needs_restart`
/// with `restart_error` instead of failing the enable request.
pub(in crate::api_server::dashboard) trait GatewayRestartLauncher:
    Send + Sync
{
    fn restart(&self, profile: Option<&str>) -> GatewayRestartOutcome;

    /// Profile-root-aware restart entry (live-session refusal, restart log path and in-flight
    /// coalescing). Test launchers can keep implementing only `restart`.
    fn restart_in(
        &self,
        profile: Option<&str>,
        _profile_root: Option<&Path>,
    ) -> GatewayRestartOutcome {
        self.restart(profile)
    }
}

/// Decision for one restart request against the last spawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::api_server::dashboard) enum RestartDecision {
    Spawn,
    Reuse(u32),
    ConflictProfile,
}

/// Pure coalescing state: a live/recent spawn for the same profile is reused inside the
/// cooldown window; a concurrent request for another profile is refused.
#[derive(Debug)]
pub(in crate::api_server::dashboard) struct RestartCoalesce {
    cooldown_seconds: f64,
    last: Option<(String, f64, u32)>,
}

impl RestartCoalesce {
    pub(in crate::api_server::dashboard) fn new(cooldown_seconds: f64) -> Self {
        Self {
            cooldown_seconds,
            last: None,
        }
    }

    fn profile_key(profile: Option<&str>) -> String {
        profile
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("default")
            .to_owned()
    }

    pub(in crate::api_server::dashboard) fn decide(
        &self,
        profile: Option<&str>,
        now: f64,
    ) -> RestartDecision {
        let key = Self::profile_key(profile);
        let Some((last_profile, spawned_at, pid)) = &self.last else {
            return RestartDecision::Spawn;
        };
        if now - spawned_at >= self.cooldown_seconds {
            return RestartDecision::Spawn;
        }
        if *last_profile == key {
            RestartDecision::Reuse(*pid)
        } else {
            RestartDecision::ConflictProfile
        }
    }

    pub(in crate::api_server::dashboard) fn record(
        &mut self,
        profile: Option<&str>,
        now: f64,
        pid: u32,
    ) {
        self.last = Some((Self::profile_key(profile), now, pid));
    }
}

static PROCESS_RESTART_COALESCE: OnceLock<Mutex<RestartCoalesce>> = OnceLock::new();

fn process_restart_coalesce() -> &'static Mutex<RestartCoalesce> {
    PROCESS_RESTART_COALESCE
        .get_or_init(|| Mutex::new(RestartCoalesce::new(GATEWAY_RESTART_COOLDOWN_SECONDS)))
}

fn live_session_count(root: &Path) -> Option<String> {
    let record = crate::continuity::read_runtime_status(root)?;
    let pid = record
        .get("owner_pid")
        .or_else(|| record.get("pid"))
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())?;
    if !hermes_config::gateway_pid::is_alive(pid) {
        return None;
    }
    let active_turns = record
        .get("active_turns")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let active_sessions = record
        .get("sessions")
        .and_then(Value::as_array)
        .map(|sessions| {
            sessions
                .iter()
                .filter(|session| session.get("active").and_then(Value::as_bool) == Some(true))
                .count()
        })
        .unwrap_or(0);
    let count = active_turns.max(active_sessions);
    if count == 0 {
        return None;
    }
    let _ = record.get("gateway_state");
    Some(format!(
        "Refusing to restart the gateway: {count} live session(s) would be interrupted. Let them finish, or interrupt them deliberately: POST /api/gateway/restart?interrupt=true"
    ))
}

/// Refusal text when the profile gateway has live sessions, matching upstream
/// `live_session_refusal` (the dashboard reports `restart_busy` instead of spawning).
pub(in crate::api_server::dashboard) fn live_session_refusal(
    profile_root: &Path,
    _profile: Option<&str>,
) -> Option<String> {
    live_session_count(profile_root)
}

fn restart_log_path(profile_root: &Path) -> PathBuf {
    profile_root.join("logs").join("gateway-restart.log")
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
                continue;
            }
            continue;
        }
        out.push(ch);
    }
    out
}

/// Last non-empty log line from the `gateway-restart` section started for `pid`, bounded to 300
/// chars (upstream `_restart_log_last_line`).
pub(in crate::api_server::dashboard) fn restart_log_last_line(
    log_text: &str,
    pid: u32,
) -> Option<String> {
    let marker = format!("=== gateway-restart started pid {pid}");
    let start = log_text
        .rfind(&marker)
        .or_else(|| log_text.rfind("=== gateway-restart started"))?;
    let section = &log_text[start..];
    let section = section.split_once('\n').map_or("", |(_, body)| body);
    let section = section
        .split("\n=== gateway-restart started")
        .next()
        .unwrap_or(section);
    let last = section
        .lines()
        .map(|line| strip_ansi(line).trim().to_owned())
        .rfind(|line| !line.is_empty())?;
    Some(last.chars().take(RESTART_REASON_MAX_CHARS).collect())
}

fn read_restart_log_tail(profile_root: &Path) -> String {
    let path = restart_log_path(profile_root);
    let Ok(bytes) = std::fs::read(&path) else {
        return String::new();
    };
    let start = bytes.len().saturating_sub(RESTART_LOG_MAX_BYTES as usize);
    let slice = &bytes[start..];
    String::from_utf8_lossy(slice).into_owned()
}

fn append_restart_log(profile_root: &Path, line: &str) {
    let path = restart_log_path(profile_root);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        use std::io::Write;
        let _ = writeln!(file, "{line}");
    }
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

#[cfg(test)]
pub(in crate::api_server::dashboard) struct DisabledGatewayRestart;

#[cfg(test)]
impl GatewayRestartLauncher for DisabledGatewayRestart {
    fn restart(&self, _profile: Option<&str>) -> GatewayRestartOutcome {
        GatewayRestartOutcome {
            started: false,
            pid: None,
            action: "gateway-restart".to_owned(),
            error: Some(
                "automatic gateway restart is unavailable from this dashboard host; restart the gateway manually"
                    .to_owned(),
            ),
            busy: false,
        }
    }
}

#[cfg(not(test))]
pub(in crate::api_server::dashboard) struct ProcessGatewayRestart;

#[cfg(not(test))]
impl GatewayRestartLauncher for ProcessGatewayRestart {
    fn restart(&self, profile: Option<&str>) -> GatewayRestartOutcome {
        self.restart_in(profile, None)
    }

    fn restart_in(
        &self,
        profile: Option<&str>,
        profile_root: Option<&Path>,
    ) -> GatewayRestartOutcome {
        if let Some(root) = profile_root
            && let Some(refusal) = live_session_refusal(root, profile)
        {
            return GatewayRestartOutcome {
                started: false,
                pid: None,
                action: "gateway-restart".to_owned(),
                error: Some(refusal),
                busy: true,
            };
        }
        let now = now_secs();
        let mut coalesce = process_restart_coalesce()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match coalesce.decide(profile, now) {
            RestartDecision::Reuse(pid) => {
                return GatewayRestartOutcome {
                    started: true,
                    pid: Some(pid),
                    action: "gateway-restart".to_owned(),
                    error: None,
                    busy: false,
                };
            }
            RestartDecision::ConflictProfile => {
                return GatewayRestartOutcome {
                    started: false,
                    pid: None,
                    action: "gateway-restart".to_owned(),
                    error: Some(
                        "gateway restart already in progress for another profile".to_owned(),
                    ),
                    busy: true,
                };
            }
            RestartDecision::Spawn => {}
        }
        let executable = match std::env::current_exe() {
            Ok(path) => path,
            Err(error) => {
                return GatewayRestartOutcome {
                    started: false,
                    pid: None,
                    action: "gateway-restart".to_owned(),
                    error: Some(format!("resolve hermes executable: {error}")),
                    busy: false,
                };
            }
        };
        let mut command = std::process::Command::new(executable);
        if let Some(profile) = profile.map(str::trim).filter(|name| !name.is_empty())
            && profile != "default"
        {
            command.arg("--profile").arg(profile);
        }
        command
            .arg("gateway")
            .arg("restart")
            .stdin(std::process::Stdio::null());
        if let Some(root) = profile_root {
            let path = restart_log_path(root);
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let profile_key = profile
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or("default");
            append_restart_log(
                root,
                &format!("=== gateway-restart started profile={profile_key} at={now}"),
            );
            if let Ok(file) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&path)
                && let Ok(clone) = file.try_clone()
            {
                command.stdout(std::process::Stdio::from(file));
                command.stderr(std::process::Stdio::from(clone));
            } else {
                command
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
            }
        } else {
            command
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
        }
        match command.spawn() {
            Ok(child) => {
                let pid = child.id();
                coalesce.record(profile, now, pid);
                GatewayRestartOutcome {
                    started: true,
                    pid: Some(pid),
                    action: "gateway-restart".to_owned(),
                    error: None,
                    busy: false,
                }
            }
            Err(error) => {
                let detail = if let Some(root) = profile_root {
                    append_restart_log(root, &format!("spawn failed: {error}"));
                    let tail = read_restart_log_tail(root);
                    match restart_log_last_line(&tail, 0) {
                        Some(last) => format!("spawn gateway restart: {error}: {last}"),
                        None => format!("spawn gateway restart: {error}"),
                    }
                } else {
                    format!("spawn gateway restart: {error}")
                };
                GatewayRestartOutcome {
                    started: false,
                    pid: None,
                    action: "gateway-restart".to_owned(),
                    error: Some(detail),
                    busy: false,
                }
            }
        }
    }
}

pub(in crate::api_server::dashboard) fn default_gateway_restart_launcher()
-> std::sync::Arc<dyn GatewayRestartLauncher> {
    #[cfg(test)]
    {
        std::sync::Arc::new(DisabledGatewayRestart)
    }
    #[cfg(not(test))]
    {
        std::sync::Arc::new(ProcessGatewayRestart)
    }
}

fn resolve_root(state: &GatewayState, profile: Option<&str>) -> Result<PathBuf, Response> {
    let requested = profile.map(str::trim).filter(|value| !value.is_empty());
    match scope::resolve_requested(state, requested, true) {
        Ok(scope) => Ok(scope.root),
        Err(error) => Err(json_error(error.status(), error.detail())),
    }
}

fn normalize_name(raw: &str) -> String {
    subscriptions::normalize_route_name(raw)
}

/// `GET /api/webhooks`.
pub(super) async fn list_webhooks(State(state): State<GatewayState>, uri: Uri) -> Response {
    let profile = super::query_value(uri.query(), "profile");
    let root = match resolve_root(&state, profile.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || {
        let base = subscriptions::base_url(&root);
        let enabled = subscriptions::is_enabled(&root);
        let items: Vec<Value> = subscriptions::load_subscriptions(&root)
            .iter()
            .map(|(name, route)| subscriptions::route_summary(name, route, &base))
            .collect();
        json!({"enabled": enabled, "base_url": base, "subscriptions": items})
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read webhooks"),
    }
}

/// `POST /api/webhooks/enable`.
pub(super) async fn enable_webhooks(State(state): State<GatewayState>, uri: Uri) -> Response {
    let profile = super::query_value(uri.query(), "profile");
    let root = match resolve_root(&state, profile.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let enable_root = root.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        subscriptions::enable_platform(&enable_root)
    })
    .await;
    match result {
        Ok(Ok(())) => {
            let requested_profile = profile
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or_else(|| state.profile_name.clone());
            let launcher = state.dashboard.gateway_restart_launcher();
            let outcome = match live_session_refusal(&root, requested_profile.as_deref()) {
                Some(refusal) => GatewayRestartOutcome {
                    started: false,
                    pid: None,
                    action: "gateway-restart".to_owned(),
                    error: Some(refusal),
                    busy: true,
                },
                None => launcher.restart_in(requested_profile.as_deref(), Some(&root)),
            };
            let mut payload = json!({
                "ok": true,
                "platform": "webhook",
                "enabled": true,
                "needs_restart": !outcome.started,
                "restart_started": outcome.started,
                "restart_action": outcome.action,
            });
            if let Some(pid) = outcome.pid {
                payload["restart_pid"] = json!(pid);
            }
            if let Some(error) = outcome.error {
                payload["restart_error"] = json!(error);
            }
            if outcome.busy {
                payload["restart_busy"] = json!(true);
            }
            Json(payload).into_response()
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to enable webhook platform: {error:#}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to enable webhook platform",
        ),
    }
}

fn string_vec(body: &Map<String, Value>, key: &str) -> Result<Vec<String>, Response> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let Some(text) = item.as_str() else {
                    return Err(json_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        format!("{key} must be a list of strings"),
                    ));
                };
                out.push(text.trim().to_owned());
            }
            Ok(out)
        }
        Some(_) => Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{key} must be a list of strings"),
        )),
    }
}

fn optional_string(body: &Map<String, Value>, key: &str) -> Result<Option<String>, Response> {
    match body.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{key} must be a string"),
        )),
    }
}

fn dashboard_signature(
    requested: Option<&Value>,
    expected: Option<&Value>,
) -> Result<Option<Value>, (StatusCode, String)> {
    match requested {
        None | Some(Value::Null) => match expected {
            None => Ok(Some(Value::String("generic".to_owned()))),
            Some(stored) => Ok(stored.get("signature").cloned()),
        },
        Some(Value::String(text))
            if matches!(text.as_str(), "generic" | "github" | "gitlab" | "linear") =>
        {
            Ok(Some(Value::String(text.clone())))
        }
        Some(_) => Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "signature must be one of generic, github, gitlab, linear".to_owned(),
        )),
    }
}

/// `POST /api/webhooks` (create or replace a subscription).
pub(super) async fn create_webhook(
    State(state): State<GatewayState>,
    uri: Uri,
    body: Bytes,
) -> Response {
    let profile = super::query_value(uri.query(), "profile");
    let root = match resolve_root(&state, profile.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(raw_name) = payload.get("name").and_then(Value::as_str) else {
        return json_error(StatusCode::UNPROCESSABLE_ENTITY, "name is required");
    };
    let name = normalize_name(raw_name);
    if !subscriptions::valid_route_name(&name) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Invalid name. Use lowercase alphanumeric with hyphens/underscores.",
        );
    }
    let deliver = match optional_string(&payload, "deliver") {
        Ok(value) => value
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "log".to_owned()),
        Err(response) => return response,
    };
    let deliver_only = payload
        .get("deliver_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if deliver_only && deliver == "log" {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Direct delivery requires a real target (telegram, discord, \u{2026}), not 'log'.",
        );
    }
    let events = match string_vec(&payload, "events") {
        Ok(items) => items,
        Err(response) => return response,
    };
    let skills = match string_vec(&payload, "skills") {
        Ok(items) => items,
        Err(response) => return response,
    };
    let description = match optional_string(&payload, "description") {
        Ok(value) => value.unwrap_or_default(),
        Err(response) => return response,
    };
    let prompt = match optional_string(&payload, "prompt") {
        Ok(value) => value.unwrap_or_default(),
        Err(response) => return response,
    };
    let script = match optional_string(&payload, "script") {
        Ok(value) => value.unwrap_or_default(),
        Err(response) => return response,
    };
    let deliver_chat_id = match optional_string(&payload, "deliver_chat_id") {
        Ok(value) => value.unwrap_or_default(),
        Err(response) => return response,
    };
    let secret = match optional_string(&payload, "secret") {
        Ok(value) => value.filter(|value| !value.is_empty()),
        Err(response) => return response,
    };
    let requested_signature = payload.get("signature").cloned();

    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        if !subscriptions::is_enabled(&root) {
            return Err((
                StatusCode::BAD_REQUEST,
                "Webhook platform is not enabled. Enable it from the Webhooks page first."
                    .to_owned(),
            ));
        }
        let expected = subscriptions::load_subscriptions(&root).get(&name).cloned();
        let signature = dashboard_signature(requested_signature.as_ref(), expected.as_ref())?;
        let secret = secret.unwrap_or_else(subscriptions::generate_secret);
        // The dashboard builds events/skills/prompt/description/script above; reassemble route.
        let mut route = Map::new();
        route.insert(
            "description".to_owned(),
            Value::String(if description.is_empty() {
                format!("Dashboard-created subscription: {name}")
            } else {
                description
            }),
        );
        route.insert(
            "events".to_owned(),
            Value::Array(events.into_iter().map(Value::String).collect()),
        );
        route.insert("secret".to_owned(), Value::String(secret.clone()));
        route.insert("prompt".to_owned(), Value::String(prompt));
        route.insert(
            "skills".to_owned(),
            Value::Array(skills.into_iter().map(Value::String).collect()),
        );
        route.insert("deliver".to_owned(), Value::String(deliver));
        route.insert(
            "created_at".to_owned(),
            Value::String(chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()),
        );
        if let Some(signature) = signature {
            route.insert("signature".to_owned(), signature);
        }
        if !script.trim().is_empty() {
            route.insert("script".to_owned(), Value::String(script.trim().to_owned()));
        }
        if deliver_only {
            route.insert("deliver_only".to_owned(), Value::Bool(true));
        }
        if !deliver_chat_id.is_empty() {
            route.insert(
                "deliver_extra".to_owned(),
                json!({"chat_id": deliver_chat_id}),
            );
        }
        let published =
            subscriptions::replace_subscription(&root, &name, Value::Object(route), expected)
                .map_err(|error| match error {
                    ReplaceError::Conflict(message) => (StatusCode::CONFLICT, message),
                    ReplaceError::Io(message) => (StatusCode::INTERNAL_SERVER_ERROR, message),
                })?;
        let base = subscriptions::base_url(&root);
        let mut summary = subscriptions::route_summary(&name, &published, &base);
        if let Some(object) = summary.as_object_mut() {
            object.insert("secret".to_owned(), Value::String(secret));
        }
        Ok::<Value, (StatusCode, String)>(summary)
    })
    .await;
    match result {
        Ok(Ok(summary)) => Json(summary).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save webhook subscription",
        ),
    }
}

/// `DELETE /api/webhooks/{name}`.
pub(super) async fn delete_webhook(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    uri: Uri,
) -> Response {
    let profile = super::query_value(uri.query(), "profile");
    let root = match resolve_root(&state, profile.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let key = normalize_name(&name);
    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        subscriptions::mutate_subscriptions(&root, |subs| {
            if subs.remove(&key).is_none() {
                return Err(format!("No subscription named '{key}'"));
            }
            Ok(())
        })
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err(detail)) => {
            let status = if detail.starts_with("No subscription named") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            json_error(status, detail)
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to delete webhook subscription",
        ),
    }
}

/// `PUT /api/webhooks/{name}/enabled`.
pub(super) async fn set_webhook_enabled(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    uri: Uri,
    body: Bytes,
) -> Response {
    let profile = super::query_value(uri.query(), "profile");
    let root = match resolve_root(&state, profile.as_deref()) {
        Ok(root) => root,
        Err(response) => return response,
    };
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(enabled) = payload.get("enabled").and_then(Value::as_bool) else {
        return json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            "enabled must be a boolean",
        );
    };
    let key = normalize_name(&name);
    let result = tokio::task::spawn_blocking(move || {
        let _guard = state_write_lock();
        subscriptions::mutate_subscriptions(&root, |subs| {
            let Some(route) = subs.get_mut(&key) else {
                return Err(format!("No subscription named '{key}'"));
            };
            let Some(object) = route.as_object_mut() else {
                return Err(format!("No subscription named '{key}'"));
            };
            object.insert("enabled".to_owned(), Value::Bool(enabled));
            Ok(key.clone())
        })
    })
    .await;
    match result {
        Ok(Ok(key)) => Json(json!({"ok": true, "name": key, "enabled": enabled})).into_response(),
        Ok(Err(detail)) => {
            let status = if detail.starts_with("No subscription named") {
                StatusCode::NOT_FOUND
            } else {
                StatusCode::INTERNAL_SERVER_ERROR
            };
            json_error(status, detail)
        }
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update webhook subscription",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restart_coalesce_reuses_same_profile_and_refuses_another() {
        let mut coalesce = RestartCoalesce::new(GATEWAY_RESTART_COOLDOWN_SECONDS);
        assert!(now_secs() > 0.0);
        {
            let guard = process_restart_coalesce().lock().unwrap();
            assert_eq!(guard.decide(None, 0.0), RestartDecision::Spawn);
        }
        assert_eq!(coalesce.decide(None, 100.0), RestartDecision::Spawn);
        coalesce.record(Some("ops"), 100.0, 4242);
        assert_eq!(
            coalesce.decide(Some("ops"), 104.0),
            RestartDecision::Reuse(4242)
        );
        assert_eq!(
            coalesce.decide(Some("work"), 104.0),
            RestartDecision::ConflictProfile
        );
        assert_eq!(coalesce.decide(Some("ops"), 110.0), RestartDecision::Spawn);
        assert_eq!(coalesce.decide(Some("work"), 120.0), RestartDecision::Spawn);
    }

    #[test]
    fn restart_log_last_line_reads_pid_section_and_falls_back_to_latest() {
        let log = "=== gateway-restart started pid 11\nstarting old\nold last line\n\
=== gateway-restart started pid 22\n\x1b[31mERROR\x1b[0m spawn failed: boom\n\n";
        assert_eq!(
            restart_log_last_line(log, 22).as_deref(),
            Some("ERROR spawn failed: boom")
        );
        assert_eq!(
            restart_log_last_line(log, 11).as_deref(),
            Some("old last line")
        );
        // Pid-less header (written before spawn with profile/time) resolves as the latest section.
        let profile_log = "=== gateway-restart started profile=ops at=1\nRefusing: live session\n";
        assert_eq!(
            restart_log_last_line(profile_log, 99).as_deref(),
            Some("Refusing: live session")
        );
        assert!(restart_log_last_line("no header\n", 1).is_none());
        let long = format!("=== gateway-restart started pid 1\n{}\n", "x".repeat(400));
        assert_eq!(
            restart_log_last_line(&long, 1).unwrap().chars().count(),
            RESTART_REASON_MAX_CHARS
        );
        let directory = tempfile::tempdir().unwrap();
        append_restart_log(
            directory.path(),
            "=== gateway-restart started pid 22\nlog line from disk\n",
        );
        let tail = read_restart_log_tail(directory.path());
        assert_eq!(
            restart_log_last_line(&tail, 22).as_deref(),
            Some("log line from disk")
        );
        assert_eq!(
            restart_log_path(directory.path()),
            directory.path().join("logs/gateway-restart.log")
        );
        let _ = RESTART_LOG_MAX_BYTES;
    }

    #[test]
    fn live_session_refusal_reads_fresh_runtime_status_and_rejects_dead_pid() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path();
        assert!(live_session_refusal(root, None).is_none());
        let pid = std::process::id();
        std::fs::write(
            root.join(crate::continuity::RUNTIME_STATUS_FILE),
            json!({
                "owner_pid": pid,
                "gateway_state": "running",
                "active_turns": 2,
                "sessions": [{"session_key": "s1", "active": true}]
            })
            .to_string(),
        )
        .unwrap();
        let refusal = live_session_refusal(root, Some("work")).unwrap();
        assert!(refusal.contains("2 live session"), "{refusal}");
        assert!(refusal.contains("interrupt=true"), "{refusal}");

        // Idle runtime status allows the restart.
        std::fs::write(
            root.join(crate::continuity::RUNTIME_STATUS_FILE),
            json!({"owner_pid": pid, "active_turns": 0, "sessions": []}).to_string(),
        )
        .unwrap();
        assert!(live_session_refusal(root, None).is_none());

        // A stale record whose pid is gone is ignored.
        std::fs::write(
            root.join(crate::continuity::RUNTIME_STATUS_FILE),
            json!({"owner_pid": 4_000_000u32, "active_turns": 3}).to_string(),
        )
        .unwrap();
        assert!(live_session_refusal(root, None).is_none());
    }
}
