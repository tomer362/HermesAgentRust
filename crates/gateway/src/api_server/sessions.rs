//! `/api/sessions` CRUD, transcript/fork/model-lock and session chat routes.
//!
//! Mirrors the bounded session-control surface of the pinned `api_server.py`: stable
//! client-safe projections, title/retirement rules, model-lock persistence and sync/SSE chat
//! turns backed by the Rust profile session store.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use futures_util::stream;
use hermes_contracts::{TokenUsage, TurnEvent};
use hermes_runtime::{CommittedTurn, Session, TurnError, TurnInput, TurnLimits, run_turn};
use hermes_sqlite::{
    ForkSession, LockUpdate, NewSession, SessionListQuery, SessionPatch, SessionResourceError,
    create_session_api, delete_session_api, fork_session_api, get_session_api, list_sessions_api,
    patch_session_api, session_by_title, session_messages_api, set_session_lock_api,
};
use serde_json::{Map, Value, json};
use tokio::sync::mpsc;

use super::approval::RunGuard;
use super::messages::{Content, coerce_request_bool, normalize_multimodal};
use super::{
    API_SERVER_PLATFORM, GatewayState, RequestedSession, TURN_TIMEOUT, TurnRoute, TurnSurfaces,
    api_error, auth_error, authorized, echo_session_key, gateway_turn_error,
    idempotency_key_header, prepare_gateway_turn_with_surfaces,
    run_gateway_turn_with_route_surfaces, session_key_header, validate_session_id,
};

fn now_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

fn openai_error(status: StatusCode, message: &str, code: Option<&str>) -> Response {
    (
        status,
        Json(json!({"error": {
            "message": hermes_tools::redact::redact_sensitive_text(message, true),
            "type": "invalid_request_error",
            "param": null,
            "code": code,
        }})),
    )
        .into_response()
}

fn session_store_error(error: SessionResourceError, session_id: Option<&str>) -> Response {
    match error {
        SessionResourceError::NotFound => openai_error(
            StatusCode::NOT_FOUND,
            &format!("Session not found: {}", session_id.unwrap_or_default()),
            Some("session_not_found"),
        ),
        SessionResourceError::Exists(id) => openai_error(
            StatusCode::CONFLICT,
            &format!("Session already exists: {id}"),
            Some("session_exists"),
        ),
        SessionResourceError::Deleted(id) => openai_error(
            StatusCode::CONFLICT,
            &format!("Session was deleted; its id cannot be reused: {id}"),
            Some("session_deleted"),
        ),
        SessionResourceError::TitleConflict(_, _) => openai_error(
            StatusCode::BAD_REQUEST,
            &error.to_string(),
            Some("invalid_title"),
        ),
        SessionResourceError::InvalidTitle(message) => {
            openai_error(StatusCode::BAD_REQUEST, &message, Some("invalid_title"))
        }
        SessionResourceError::Invalid(message) => openai_error(
            StatusCode::BAD_REQUEST,
            &message,
            Some("invalid_session_id"),
        ),
        SessionResourceError::Store(message) => {
            eprintln!("[api_server] session store failed: {message}");
            openai_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "Session database unavailable",
                Some("session_db_unavailable"),
            )
        }
    }
}

fn parse_json_object(body: &Bytes) -> Result<Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(openai_error(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
            None,
        )),
        Err(_) => Err(openai_error(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
            None,
        )),
    }
}

fn parse_nonnegative_int(raw: Option<&String>, default: i64, maximum: i64) -> i64 {
    let Some(raw) = raw else { return default };
    match raw.trim().parse::<i64>() {
        Ok(value) if value >= 0 => value.min(maximum),
        _ => default,
    }
}

fn query_bool(query: &HashMap<String, String>, key: &str) -> bool {
    query
        .get(key)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn python_str(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|number| number != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn model_routes(profile_root: &Path) -> HashMap<String, RouteSpec> {
    let Ok(source) = hermes_tools::profile_config::read_config(profile_root) else {
        return HashMap::new();
    };
    let Ok(document) = hermes_config::document::parse_document(&source) else {
        return HashMap::new();
    };
    let Some(routes) = document
        .get("platforms")
        .and_then(|platforms| platforms.get("api_server"))
        .and_then(|config| config.get("model_routes"))
        .and_then(Value::as_object)
    else {
        return HashMap::new();
    };
    let mut out = HashMap::new();
    for (alias, config) in routes {
        let alias = alias.trim();
        let Some(config) = config.as_object() else {
            continue;
        };
        let text = |key: &str| {
            config
                .get(key)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let Some(model) = text("model") else {
            continue;
        };
        if alias.is_empty() {
            continue;
        }
        out.insert(
            alias.to_owned(),
            RouteSpec {
                model: Some(model),
                provider: text("provider"),
                api_key: text("api_key"),
                base_url: text("base_url"),
            },
        );
    }
    out
}

#[derive(Clone, Debug, Default)]
struct RouteSpec {
    model: Option<String>,
    provider: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct RuntimeRequest {
    requested_provider: String,
    requested_model: String,
    route: Option<RouteSpec>,
    route_source: String,
    require_model_lock: bool,
    model_options: Map<String, Value>,
    persisted_lock: bool,
}

impl RuntimeRequest {
    fn missing_lock_model(&self) -> bool {
        self.requested_provider.is_empty() && self.requested_model.is_empty()
    }
}

fn clean_runtime_id(value: Option<&Value>, max_len: usize) -> String {
    let text = match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => python_str(other),
    };
    let text = text.trim();
    if text.chars().count() > max_len || text.contains(['\r', '\n', '\0']) {
        return String::new();
    }
    text.to_owned()
}

fn split_provider_prefixed_model(model: &str) -> (String, String) {
    let text = model.trim();
    if let Some((provider, raw)) = text.split_once("::") {
        let valid_provider = (2..=64).contains(&provider.chars().count())
            && provider
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'));
        if valid_provider && !raw.trim().is_empty() {
            return (provider.to_owned(), raw.trim().to_owned());
        }
    }
    (String::new(), text.to_owned())
}

fn resolve_route(routes: &HashMap<String, RouteSpec>, alias: Option<&str>) -> Option<RouteSpec> {
    let alias = alias?.trim();
    if alias.is_empty() {
        return None;
    }
    routes.get(alias).cloned()
}

fn runtime_request_from_body(state: &GatewayState, body: &Value) -> RuntimeRequest {
    let raw_model = clean_runtime_id(body.get("model").or_else(|| body.get("model_id")), 200);
    let raw_provider =
        clean_runtime_id(body.get("provider").or_else(|| body.get("provider_id")), 80);
    let (prefixed_provider, split_model) = split_provider_prefixed_model(&raw_model);
    let provider = if !raw_provider.is_empty() {
        raw_provider
    } else {
        prefixed_provider
    };
    let mut model = if !split_model.is_empty() {
        split_model
    } else {
        raw_model.clone()
    };
    let routes = model_routes(&state.profile_root);
    let alias_route =
        resolve_route(&routes, Some(&raw_model)).or_else(|| resolve_route(&routes, Some(&model)));
    let mut route = alias_route;
    if model == state.model_name.as_ref() {
        model = String::new();
    }
    let mut route_source = if route.is_some() {
        "model_routes".to_owned()
    } else {
        "global".to_owned()
    };
    if route.is_none() && !model.is_empty() {
        route = Some(RouteSpec {
            model: Some(model.clone()),
            provider: (!provider.is_empty()).then(|| provider.clone()),
            api_key: None,
            base_url: None,
        });
        route_source = "raw_request".to_owned();
    }
    let model_options = body
        .get("model_options")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    RuntimeRequest {
        requested_provider: provider,
        requested_model: model,
        route,
        route_source,
        require_model_lock: coerce_request_bool(body.get("require_model_lock")),
        model_options,
        persisted_lock: false,
    }
}

fn runtime_request_from_lock(
    state: &GatewayState,
    session: &hermes_sqlite::ApiSession,
    body: &Value,
) -> Option<RuntimeRequest> {
    let config = serde_json::from_str::<Value>(session.model_config.as_deref()?).ok()?;
    let lock = config.get("browser_model_lock")?.as_object()?;
    if !coerce_request_bool(lock.get("confirmed")) {
        return None;
    }
    let model = clean_runtime_id(lock.get("model"), 200);
    let provider = clean_runtime_id(lock.get("provider"), 80);
    if model.is_empty() && provider.is_empty() {
        return None;
    }
    let route_source = clean_runtime_id(lock.get("route_source"), 64);
    let route = if route_source.eq_ignore_ascii_case("model_routes") {
        if model.is_empty() {
            None
        } else {
            resolve_route(&model_routes(&state.profile_root), Some(&model))
        }
    } else if model.is_empty() {
        None
    } else {
        Some(RouteSpec {
            model: Some(model.clone()),
            provider: (!provider.is_empty()).then(|| provider.clone()),
            api_key: None,
            base_url: None,
        })
    };
    let model_options = body
        .get("model_options")
        .and_then(Value::as_object)
        .cloned()
        .or_else(|| {
            lock.get("model_options")
                .and_then(Value::as_object)
                .cloned()
        })
        .unwrap_or_default();
    Some(RuntimeRequest {
        requested_provider: provider,
        requested_model: model.clone(),
        route,
        route_source: "session_model_lock".to_owned(),
        require_model_lock: true,
        model_options,
        persisted_lock: true,
    })
}

fn effective_runtime_request(
    state: &GatewayState,
    session: &hermes_sqlite::ApiSession,
    body: &Value,
) -> RuntimeRequest {
    let request = runtime_request_from_body(state, body);
    if !request.requested_model.is_empty() || !request.requested_provider.is_empty() {
        return request;
    }
    runtime_request_from_lock(state, session, body).unwrap_or(request)
}

fn runtime_lock_error(request: &RuntimeRequest) -> Option<Response> {
    if !request.require_model_lock {
        return None;
    }
    if request.missing_lock_model() {
        return Some(openai_error(
            StatusCode::BAD_REQUEST,
            "require_model_lock was set but no model/provider was provided",
            Some("missing_model"),
        ));
    }
    if request.route.is_none() || request.route_source == "global" {
        return Some(openai_error(
            StatusCode::CONFLICT,
            "Requested Browser model lock cannot be routed; refusing silent global fallback",
            Some("model_lock_unavailable"),
        ));
    }
    None
}

fn lock_payload(request: &RuntimeRequest, confirmed: bool) -> Value {
    json!({
        "provider": request.requested_provider,
        "model": request.requested_model,
        "model_options": Value::Object(request.model_options.clone()),
        "route_source": request.route_source,
        "confirmed": confirmed,
        "updated_at": now_secs_f64(),
    })
}

fn turn_route_for(request: &RuntimeRequest) -> Option<TurnRoute> {
    let route = request.route.as_ref()?;
    Some(TurnRoute {
        provider: route
            .provider
            .clone()
            .filter(|provider| !provider.is_empty())
            .or_else(|| {
                (!request.requested_provider.is_empty()).then(|| request.requested_provider.clone())
            }),
        model: route.model.clone().or_else(|| {
            (!request.requested_model.is_empty()).then(|| request.requested_model.clone())
        }),
        base_url: route.base_url.clone(),
        api_key: route.api_key.clone(),
    })
}

fn sanitize_runtime_metadata(
    provider: &str,
    model: &str,
    requested: &RuntimeRequest,
    route_source: &str,
    model_lock: &str,
) -> Value {
    let mut runtime = Map::new();
    runtime.insert("provider".to_owned(), json!(provider));
    runtime.insert("model".to_owned(), json!(model));
    runtime.insert(
        "route_source".to_owned(),
        json!(if route_source.is_empty() {
            "global"
        } else {
            route_source
        }),
    );
    if !requested.requested_model.is_empty() || !requested.requested_provider.is_empty() {
        runtime.insert(
            "requested".to_owned(),
            json!({
                "provider": requested.requested_provider,
                "model": requested.requested_model,
            }),
        );
    }
    if !model_lock.is_empty() {
        runtime.insert("model_lock".to_owned(), json!(model_lock));
    }
    Value::Object(runtime)
}

fn effective_runtime(
    session: &hermes_sqlite::ApiSession,
    request: &RuntimeRequest,
    lock_state: &str,
) -> Value {
    let route = request.route.as_ref();
    let provider = route
        .and_then(|route| route.provider.clone())
        .filter(|provider| !provider.is_empty())
        .or_else(|| {
            (!request.requested_provider.is_empty()).then(|| request.requested_provider.clone())
        })
        .unwrap_or_default();
    let model = route
        .and_then(|route| route.model.clone())
        .filter(|model| !model.is_empty())
        .or_else(|| (!request.requested_model.is_empty()).then(|| request.requested_model.clone()))
        .or_else(|| session.model.clone())
        .unwrap_or_default();
    let route_source = if request.route_source.is_empty() {
        "global"
    } else {
        request.route_source.as_str()
    };
    sanitize_runtime_metadata(&provider, &model, request, route_source, lock_state)
}

fn attach_session_headers(response: &mut Response, session_id: &str, key: Option<HeaderValue>) {
    if let Ok(value) = HeaderValue::from_str(session_id) {
        response.headers_mut().insert("X-Hermes-Session-Id", value);
    }
    echo_session_key(response, key);
}

async fn off_loop<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, SessionResourceError> + Send + 'static,
) -> Result<T, SessionResourceError> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|error| SessionResourceError::Store(error.to_string()))?
}

async fn acquire_turn_lease(root: &Path, session_id: &str) -> Option<hermes_sqlite::SessionLease> {
    let root = root.to_path_buf();
    let id = session_id.to_owned();
    tokio::task::spawn_blocking(move || hermes_sqlite::acquire_session_lease(&root, &id))
        .await
        .ok()
        .and_then(Result::ok)
}

/// `GET /api/sessions`.
pub(super) async fn list(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let limit = parse_nonnegative_int(query.get("limit"), 50, 200) as usize;
    let offset = parse_nonnegative_int(query.get("offset"), 0, 1_000_000) as usize;
    let source = query
        .get("source")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let include_children = query_bool(&query, "include_children");
    let title = query
        .get("title")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let include_hidden = title.is_some() && query_bool(&query, "include_hidden");
    let root = state.profile_root.clone();
    let list_query = SessionListQuery {
        limit,
        offset,
        source,
        title: title.clone(),
        include_children,
        include_hidden,
    };
    let page = match off_loop(move || list_sessions_api(&root, &list_query)).await {
        Ok(page) => page,
        Err(error) => return session_store_error(error, None),
    };
    let mut sessions = page.sessions;
    // Exact-title resolution also sees an ended/reset lineage row when the ordinary list is empty
    // (bounded substitute for upstream's reset_local_title_owner lookup).
    if sessions.is_empty()
        && let Some(title) = title.as_deref()
    {
        let root = state.profile_root.clone();
        let title = title.to_owned();
        if let Ok(Some(session)) =
            off_loop(move || session_by_title(&root, &title, include_hidden)).await
            && session.end_reason.as_deref() == Some("session_reset")
        {
            sessions.push(session);
        }
    }
    Json(json!({
        "object": "list",
        "data": sessions.iter().map(hermes_sqlite::ApiSession::to_json).collect::<Vec<_>>(),
        "limit": limit,
        "offset": offset,
        "has_more": page.has_more,
    }))
    .into_response()
}

fn normalize_session_source(value: Option<&Value>) -> String {
    let text = match value {
        None | Some(Value::Null) => "",
        Some(Value::String(text)) => text.trim(),
        Some(Value::Bool(_)) => "",
        Some(Value::Number(_)) => "",
        Some(Value::Array(_) | Value::Object(_)) => "",
    }
    .to_ascii_lowercase();
    let allowed = [
        "api_server",
        "hermes_browser",
        "browser",
        "cli",
        "telegram",
        "discord",
        "slack",
        "desktop",
        "dashboard",
        "bot_peer_dm",
    ];
    if !allowed.contains(&text.as_str()) {
        return "api_server".to_owned();
    }
    if text == "browser" {
        "hermes_browser".to_owned()
    } else {
        text
    }
}

async fn persist_runtime_lock(
    profile_root: &std::path::Path,
    session_id: &str,
    request: &RuntimeRequest,
) -> bool {
    if request.persisted_lock || !request.require_model_lock {
        return true;
    }
    if request.missing_lock_model() {
        return false;
    }
    let root = profile_root.to_path_buf();
    let id = session_id.to_owned();
    let model = (!request.requested_model.is_empty()).then(|| request.requested_model.clone());
    let lock = lock_payload(request, true);
    off_loop(move || {
        set_session_lock_api(
            &root,
            &id,
            LockUpdate {
                model,
                browser_model_lock: Some(lock),
            },
        )
        .map(|_| ())
    })
    .await
    .is_ok()
}

/// `POST /api/sessions`.
pub(super) async fn create(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let body = Value::Object(map.clone());
    let raw_id = map
        .get("id")
        .filter(|value| truthy(Some(value)))
        .or_else(|| map.get("session_id").filter(|value| truthy(Some(value))));
    let id = raw_id.map(|value| python_str(value).trim().to_owned());
    if let Some(id) = id.as_deref()
        && let Err(message) = validate_session_id(id)
    {
        return openai_error(StatusCode::BAD_REQUEST, message, Some("invalid_session_id"));
    }
    let system_prompt = match map.get("system_prompt") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "system_prompt must be a string",
                Some("invalid_system_prompt"),
            );
        }
    };
    let source = normalize_session_source(map.get("source"));
    let runtime_request = runtime_request_from_body(&state, &body);
    if let Some(response) = runtime_lock_error(&runtime_request) {
        return response;
    }
    let title = map
        .get("title")
        .filter(|value| !value.is_null())
        .map(python_str);
    let model = (!runtime_request.requested_model.is_empty())
        .then(|| runtime_request.requested_model.clone());
    let model_config = if !runtime_request.requested_model.is_empty()
        || !runtime_request.requested_provider.is_empty()
    {
        Some(json!({
            "browser_model_lock": lock_payload(&runtime_request, runtime_request.require_model_lock)
        }).to_string())
    } else {
        None
    };
    let root = state.profile_root.clone();
    let canonical_peer_bot_chat = source == "bot_peer_dm"
        && title.as_deref().map(str::trim) == Some(hermes_tools::messaging::BOT_CHAT_TITLE);
    let input = NewSession {
        id: id.clone(),
        source,
        title,
        system_prompt,
        model,
        model_config,
        hidden: canonical_peer_bot_chat,
        parent_session_id: None,
    };
    let session = match off_loop(move || create_session_api(&root, input)).await {
        Ok(session) => session,
        Err(error) => return session_store_error(error, id.as_deref()),
    };
    (
        StatusCode::CREATED,
        Json(json!({"object": "hermes.session", "session": session.to_json()})),
    )
        .into_response()
}

/// `GET /api/sessions/{session_id}`.
pub(super) async fn get(
    State(state): State<GatewayState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let root = state.profile_root.clone();
    let id = session_id.clone();
    match off_loop(move || get_session_api(&root, &id)).await {
        Ok(Some(session)) => Json(json!({
            "object": "hermes.session",
            "session": session.to_json(),
        }))
        .into_response(),
        Ok(None) => session_store_error(SessionResourceError::NotFound, Some(&session_id)),
        Err(error) => session_store_error(error, Some(&session_id)),
    }
}

/// `PATCH /api/sessions/{session_id}`.
pub(super) async fn patch(
    State(state): State<GatewayState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let root = state.profile_root.clone();
    let id = session_id.clone();
    match off_loop(move || get_session_api(&root, &id)).await {
        Ok(Some(_)) => {}
        Ok(None) => return session_store_error(SessionResourceError::NotFound, Some(&session_id)),
        Err(error) => return session_store_error(error, Some(&session_id)),
    }
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let allowed = [
        "title",
        "end_reason",
        "pinned",
        "archived",
        "hidden",
        "unread",
    ];
    let mut unknown: Vec<String> = map
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        return openai_error(
            StatusCode::BAD_REQUEST,
            &format!("Unsupported session fields: {}", unknown.join(", ")),
            Some("unsupported_session_field"),
        );
    }
    for flag in ["pinned", "archived", "hidden", "unread"] {
        if let Some(value) = map.get(flag)
            && !value.is_boolean()
        {
            return openai_error(
                StatusCode::BAD_REQUEST,
                &format!("'{flag}' must be a boolean"),
                Some("invalid_session_field"),
            );
        }
    }
    let title = map.get("title").map(|value| {
        if value.is_null() {
            None
        } else {
            Some(python_str(value))
        }
    });
    let end_reason = map
        .get("end_reason")
        .map(python_str)
        .filter(|reason| !reason.trim().is_empty());
    let patch = SessionPatch {
        title,
        end_reason,
        pinned: map.get("pinned").and_then(Value::as_bool),
        archived: map.get("archived").and_then(Value::as_bool),
        hidden: map.get("hidden").and_then(Value::as_bool),
        read: map
            .get("unread")
            .and_then(Value::as_bool)
            .map(|unread| !unread),
    };
    let root = state.profile_root.clone();
    let id = session_id.clone();
    match off_loop(move || patch_session_api(&root, &id, patch)).await {
        Ok(session) => Json(json!({
            "object": "hermes.session",
            "session": session.to_json(),
        }))
        .into_response(),
        Err(error) => session_store_error(error, Some(&session_id)),
    }
}

pub(super) fn scrub_session_files(profile_root: &Path, session_id: &str) {
    let dir = profile_root.join("sessions");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let transcript = format!("{session_id}.json");
    let snapshot = format!("session_{session_id}.json");
    let dump_prefix = format!("request_dump_{session_id}_");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == transcript
            || name == snapshot
            || (name.starts_with(&dump_prefix) && name.ends_with(".json"))
        {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    // Drop any gateway routing entries pointing at the deleted session.
    let route_file = dir.join("gateway_routes.json");
    let Ok(bytes) = std::fs::read(&route_file) else {
        return;
    };
    let Ok(Value::Object(mut routes)) = serde_json::from_slice::<Value>(&bytes) else {
        return;
    };
    let before = routes.len();
    routes.retain(|_, value| {
        value
            .get("session_id")
            .and_then(Value::as_str)
            .is_none_or(|id| id != session_id)
    });
    if routes.len() != before {
        let _ = std::fs::write(
            &route_file,
            serde_json::to_string_pretty(&Value::Object(routes)).unwrap_or_default() + "\n",
        );
    }
}

/// `DELETE /api/sessions/{session_id}`.
pub(super) async fn delete(
    State(state): State<GatewayState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let root = state.profile_root.clone();
    let id = session_id.clone();
    match off_loop(move || delete_session_api(&root, &id)).await {
        Ok(true) => {
            scrub_session_files(&state.profile_root, &session_id);
            Json(json!({
                "object": "hermes.session.deleted",
                "id": session_id,
                "deleted": true,
            }))
            .into_response()
        }
        Ok(false) => session_store_error(SessionResourceError::NotFound, Some(&session_id)),
        Err(error) => session_store_error(error, Some(&session_id)),
    }
}

/// `GET /api/sessions/{session_id}/messages`.
pub(super) async fn messages(
    State(state): State<GatewayState>,
    AxumPath(session_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let root = state.profile_root.clone();
    let id = session_id.clone();
    match off_loop(move || get_session_api(&root, &id)).await {
        Ok(Some(_)) => {}
        Ok(None) => return session_store_error(SessionResourceError::NotFound, Some(&session_id)),
        Err(error) => return session_store_error(error, Some(&session_id)),
    }
    let order = query.get("order").map(|value| value.trim().to_owned());
    if let Some(order) = order.as_deref()
        && !order.is_empty()
        && !matches!(order, "oldest" | "latest")
    {
        return openai_error(
            StatusCode::BAD_REQUEST,
            "order must be one of: oldest, latest",
            Some("invalid_pagination"),
        );
    }
    let order = order.filter(|order| !order.is_empty());
    let raw_limit = query.get("limit");
    let raw_offset = query
        .get("offset")
        .map(|value| value.as_str())
        .unwrap_or("0");
    let offset = match raw_offset.trim().parse::<i64>() {
        Ok(value) if value >= 0 => value as usize,
        _ => {
            return openai_error(
                StatusCode::BAD_REQUEST,
                "limit and offset must be non-negative integers",
                Some("invalid_pagination"),
            );
        }
    };
    let requested_limit = match raw_limit {
        None => None,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if value >= 0 => Some(value as usize),
            _ => {
                return openai_error(
                    StatusCode::BAD_REQUEST,
                    "limit and offset must be non-negative integers",
                    Some("invalid_pagination"),
                );
            }
        },
    };
    let default_page = requested_limit.is_none();
    let latest_page = order.as_deref() == Some("latest") || (order.is_none() && default_page);
    let limit = if default_page {
        500
    } else {
        requested_limit.unwrap_or(500).min(500)
    };
    let include_compacted = query_bool(&query, "include_compacted");
    let root = state.profile_root.clone();
    let id = session_id.clone();
    let order_for_query = order.clone();
    match off_loop(move || {
        session_messages_api(
            &root,
            &id,
            limit,
            offset,
            order_for_query.as_deref(),
            include_compacted,
            latest_page,
        )
    })
    .await
    {
        Ok(page) => Json(json!({
            "object": "list",
            "session_id": page.session_id,
            "data": page.messages,
            "pagination": {
                "limit": page.limit,
                "offset": page.offset,
                "order": page.order,
                "returned": page.messages.len(),
            },
        }))
        .into_response(),
        Err(error) => session_store_error(error, Some(&session_id)),
    }
}

/// `POST /api/sessions/{session_id}/fork`.
pub(super) async fn fork(
    State(state): State<GatewayState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let root = state.profile_root.clone();
    let id = session_id.clone();
    match off_loop(move || get_session_api(&root, &id)).await {
        Ok(Some(_)) => {}
        Ok(None) => return session_store_error(SessionResourceError::NotFound, Some(&session_id)),
        Err(error) => return session_store_error(error, Some(&session_id)),
    }
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let fork_id = map
        .get("id")
        .filter(|value| truthy(Some(value)))
        .or_else(|| map.get("session_id").filter(|value| truthy(Some(value))))
        .map(|value| python_str(value).trim().to_owned());
    if let Some(fork_id) = fork_id.as_deref()
        && let Err(message) = validate_session_id(fork_id)
    {
        return openai_error(StatusCode::BAD_REQUEST, message, Some("invalid_session_id"));
    }
    let title = map
        .get("title")
        .filter(|value| !value.is_null())
        .map(python_str);
    let root = state.profile_root.clone();
    let source = session_id.clone();
    match off_loop(move || fork_session_api(&root, &source, ForkSession { id: fork_id, title }))
        .await
    {
        Ok(fork) => (
            StatusCode::CREATED,
            Json(json!({"object": "hermes.session", "session": fork.to_json()})),
        )
            .into_response(),
        Err(error) => session_store_error(error, Some(&session_id)),
    }
}

/// `POST /api/sessions/{session_id}/model`.
pub(super) async fn model_lock(
    State(state): State<GatewayState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    let root = state.profile_root.clone();
    let id = session_id.clone();
    let session = match off_loop(move || get_session_api(&root, &id)).await {
        Ok(Some(session)) => session,
        Ok(None) => return session_store_error(SessionResourceError::NotFound, Some(&session_id)),
        Err(error) => return session_store_error(error, Some(&session_id)),
    };
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return response,
    };
    let value = Value::Object(map);
    let mut runtime_request = runtime_request_from_body(&state, &value);
    runtime_request.require_model_lock = true;
    if let Some(response) = runtime_lock_error(&runtime_request) {
        return response;
    }
    if !persist_runtime_lock(&state.profile_root, &session_id, &runtime_request).await {
        return openai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not persist the requested session model lock",
            Some("model_lock_persistence_failed"),
        );
    }
    let runtime = effective_runtime(&session, &runtime_request, "accepted");
    Json(json!({
        "object": "hermes.session.model_lock",
        "session_id": session_id,
        "runtime": runtime,
    }))
    .into_response()
}

struct SessionChatContext {
    body: Map<String, Value>,
    user_message: String,
    runtime: Value,
    turn_route: Option<TurnRoute>,
    system_prompt: Option<String>,
    session_key: Option<HeaderValue>,
    surfaces: TurnSurfaces,
}

fn parse_session_chat_message(body: &Map<String, Value>) -> Result<String, Response> {
    let raw = body
        .get("message")
        .filter(|value| truthy(Some(value)))
        .or_else(|| body.get("input").filter(|value| truthy(Some(value))));
    let visible = match raw {
        Some(Value::String(text)) => !text.trim().is_empty(),
        Some(Value::Array(parts)) => parts.iter().any(|part| match part {
            Value::String(text) => !text.trim().is_empty(),
            Value::Object(part) => {
                let kind = part
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                if matches!(kind.as_str(), "image_url" | "input_image") {
                    true
                } else {
                    part.get("text")
                        .map(|text| !python_str(text).trim().is_empty())
                        .unwrap_or(false)
                }
            }
            _ => false,
        }),
        Some(other) => !python_str(other).trim().is_empty(),
        None => false,
    };
    if !visible {
        return Err(openai_error(
            StatusCode::BAD_REQUEST,
            "Missing 'message' field",
            Some("missing_message"),
        ));
    }
    let raw = raw.expect("visible payload");
    match normalize_multimodal(raw) {
        Ok(Content::Text(text)) => {
            if text.trim().is_empty() {
                Err(openai_error(
                    StatusCode::BAD_REQUEST,
                    "Missing 'message' field",
                    Some("missing_message"),
                ))
            } else {
                Ok(text)
            }
        }
        Ok(Content::Image) => Err(openai_error(
            StatusCode::BAD_REQUEST,
            "Image inputs are not supported by this gateway yet.",
            Some("unsupported_content_type"),
        )),
        Err((code, message)) => Err(openai_error(StatusCode::BAD_REQUEST, &message, Some(&code))),
    }
}

async fn prepare_session_chat(
    state: &GatewayState,
    session_id: &str,
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<SessionChatContext, Response> {
    let session_key = session_key_header(headers)
        .map_err(|message| api_error(StatusCode::BAD_REQUEST, message, "invalid_request_error"))?;
    let root = state.profile_root.clone();
    let id = session_id.to_owned();
    let session = match off_loop(move || get_session_api(&root, &id)).await {
        Ok(Some(session)) => session,
        Ok(None) => {
            return Err(session_store_error(
                SessionResourceError::NotFound,
                Some(session_id),
            ));
        }
        Err(error) => return Err(session_store_error(error, Some(session_id))),
    };
    let map = parse_json_object(body)?;
    let user_message = parse_session_chat_message(&map)?;
    let turn_author = if let Some(author) = map.get("author") {
        if !author.is_null() && !author.is_object() {
            return Err(openai_error(
                StatusCode::BAD_REQUEST,
                "author must be an object",
                Some("invalid_author"),
            ));
        }
        author
            .is_object()
            .then(|| hermes_tools::messaging::author::parse_turn_author(author))
            .flatten()
    } else {
        None
    };
    let raw_system = map
        .get("system_message")
        .filter(|value| truthy(Some(value)))
        .or_else(|| map.get("instructions").filter(|value| truthy(Some(value))));
    let system_prompt = match raw_system {
        None => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(openai_error(
                StatusCode::BAD_REQUEST,
                "system_message must be a string",
                Some("invalid_system_message"),
            ));
        }
    };
    let value = Value::Object(map.clone());
    let runtime_request = effective_runtime_request(state, &session, &value);
    if let Some(response) = runtime_lock_error(&runtime_request) {
        return Err(response);
    }
    if !persist_runtime_lock(&state.profile_root, session_id, &runtime_request).await {
        return Err(openai_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not persist the requested session model lock",
            Some("model_lock_persistence_failed"),
        ));
    }
    let lock_active = runtime_request.require_model_lock;
    let mut route_request = runtime_request.clone();
    if !lock_active {
        let stored_model = session
            .model
            .as_deref()
            .map(str::trim)
            .filter(|model| !model.is_empty() && *model != state.model_name.as_ref());
        let routes = model_routes(&state.profile_root);
        if let Some(stored_model) = stored_model {
            if let Some(route) = resolve_route(&routes, Some(stored_model)) {
                route_request.route = Some(route);
                route_request.route_source = "model_routes".to_owned();
                route_request.requested_model = stored_model.to_owned();
                route_request.requested_provider = route_request
                    .route
                    .as_ref()
                    .and_then(|route| route.provider.clone())
                    .unwrap_or_default();
            } else if route_request.route.is_none() {
                route_request.route = Some(RouteSpec {
                    model: Some(stored_model.to_owned()),
                    provider: None,
                    api_key: None,
                    base_url: None,
                });
                route_request.route_source = "raw_request".to_owned();
                route_request.requested_model = stored_model.to_owned();
            }
        }
    }
    let runtime = effective_runtime(
        &session,
        &route_request,
        if route_request.require_model_lock {
            "confirmed"
        } else {
            ""
        },
    );
    let turn_route = turn_route_for(&route_request);
    let profile_env = hermes_config::credentials::ProfileEnv::load(&state.profile_root);
    let lookup = |name: &str| profile_env.resolve(name, |key| std::env::var(key).ok());
    let mut messaging =
        hermes_tools::messaging::MessagingContext::from_lookup(&state.profile_root, &lookup);
    messaging.profile_home = Some(state.profile_root.clone());
    messaging.session_id = Some(session_id.to_owned());
    messaging.session_title = session.title.clone().map(|title| title.trim().to_owned());
    messaging.turn_author = turn_author;
    let surfaces = TurnSurfaces {
        messaging_context: Some(messaging),
        bot_mode: Some(Arc::new(hermes_tools::messaging::BotModeRuntime::system())),
        ..Default::default()
    };
    Ok(SessionChatContext {
        body: map,
        user_message,
        runtime,
        turn_route,
        system_prompt,
        session_key,
        surfaces,
    })
}

fn usage_payload(usage: TokenUsage, runtime: Option<&Value>) -> Value {
    let input = usage
        .input_tokens
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_write_tokens);
    let mut object = Map::new();
    object.insert("input_tokens".to_owned(), json!(input));
    object.insert("output_tokens".to_owned(), json!(usage.output_tokens));
    object.insert(
        "total_tokens".to_owned(),
        json!(input.saturating_add(usage.output_tokens)),
    );
    if let Some(runtime) = runtime {
        object.insert("runtime".to_owned(), runtime.clone());
    }
    Value::Object(object)
}

/// `POST /api/sessions/{session_id}/chat`.
pub(super) async fn chat(
    State(state): State<GatewayState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    if let Some(response) = super::drain_refusal(&state.profile_root) {
        return response;
    }
    let started_at = std::time::Instant::now();
    let Some(slot) = state.runs.begin_turn() else {
        return super::runs::limited(state.runs.limit());
    };
    let context = match prepare_session_chat(&state, &session_id, &headers, &body).await {
        Ok(context) => context,
        Err(response) => return response,
    };
    let lease = acquire_turn_lease(&state.profile_root, &session_id).await;
    let turn = super::messages::ChatTurn {
        system_prompt: context.system_prompt.clone(),
        history: Vec::new(),
        user_message: context.user_message.clone(),
        first_user: String::new(),
    };
    let session_id_value = match validate_session_id(&session_id) {
        Ok(id) => id,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, message, None),
    };
    let root = state.profile_root.clone();
    let processes = Arc::clone(&state.processes);
    let reviews = Arc::clone(&state.reviews);
    let turn_route = context.turn_route.clone();
    let runtime = context.runtime.clone();
    let session_key_response = context.session_key.clone();
    let body_for_fingerprint = context.body.clone();
    let surfaces = context.surfaces.clone();
    let compute = async move {
        let _slot = slot;
        let _lease = lease;
        let result = run_gateway_turn_with_route_surfaces(
            &root,
            &processes,
            &reviews,
            &turn,
            RequestedSession::Explicit(session_id_value),
            turn_route.as_ref(),
            surfaces,
        )
        .await;
        result.map(
            |(session_id, answer, usage, _reasoning)| CompletedSessionChat {
                session_id,
                answer,
                usage,
                runtime,
            },
        )
    };
    // Buffered chat turns share upstream's `_run_idempotent` semantics.
    let key = idempotency_key_header(&headers);
    let outcome: Result<CompletedSessionChat, Arc<anyhow::Error>> = match key {
        Some(key) => {
            let route_key =
                super::idempotency::cache_key(&state.idempotency_scope, "session_chat", &key);
            let mut fingerprint_body = Value::Object(body_for_fingerprint);
            if let Some(object) = fingerprint_body.as_object_mut() {
                object.insert("session_id".to_owned(), json!(session_id));
            }
            let fingerprint = super::idempotency::request_fingerprint_with_keys(
                &fingerprint_body,
                &[
                    "session_id",
                    "message",
                    "input",
                    "system_message",
                    "instructions",
                    "model",
                    "provider",
                    "model_options",
                    "author",
                ],
            );
            state
                .session_chat_idempotency
                .get_or_set(route_key, fingerprint, compute)
                .await
                .map(|value| (*value).clone())
        }
        None => compute.await.map_err(Arc::new),
    };
    match outcome {
        Ok(completed) => {
            state
                .metrics
                .record(completed.usage, started_at.elapsed().as_secs_f64());
            let usage = usage_payload(
                completed.usage,
                (!completed.runtime.is_null()).then_some(&completed.runtime),
            );
            let mut response = Json(json!({
                "object": "hermes.session.chat.completion",
                "status": "completed",
                "session_id": completed.session_id,
                "message": {"role": "assistant", "content": completed.answer},
                "usage": usage,
                "runtime": completed.runtime,
            }))
            .into_response();
            attach_session_headers(&mut response, &completed.session_id, session_key_response);
            response
        }
        Err(error) => gateway_turn_error(&error),
    }
}

#[derive(Clone)]
pub(super) struct CompletedSessionChat {
    session_id: String,
    answer: String,
    usage: TokenUsage,
    runtime: Value,
}

fn terminal_fields(status: &str) -> Map<String, Value> {
    [
        ("completed".to_owned(), json!(status == "completed")),
        ("partial".to_owned(), json!(false)),
        ("interrupted".to_owned(), json!(status == "cancelled")),
    ]
    .into_iter()
    .collect()
}

/// `POST /api/sessions/{session_id}/chat/stream` — SSE wrapper over one session turn.
pub(super) async fn chat_stream(
    State(state): State<GatewayState>,
    AxumPath(session_id): AxumPath<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !authorized(&headers, &state.api_key) {
        return auth_error();
    }
    if let Some(response) = super::drain_refusal(&state.profile_root) {
        return response;
    }
    let Some(slot) = state.runs.begin_turn() else {
        return super::runs::limited(state.runs.limit());
    };
    let context = match prepare_session_chat(&state, &session_id, &headers, &body).await {
        Ok(context) => context,
        Err(response) => return response,
    };
    let lease = acquire_turn_lease(&state.profile_root, &session_id).await;
    let session_key_response = context.session_key.clone();
    let session_id_parsed = match validate_session_id(&session_id) {
        Ok(id) => id,
        Err(message) => return openai_error(StatusCode::BAD_REQUEST, message, None),
    };
    let message_id = format!("msg_{}", uuid::Uuid::new_v4().simple());
    let run_id = format!("run_{}", uuid::Uuid::new_v4().simple());
    let runtime = context.runtime.clone();
    let user_message = context.user_message.clone();
    let system_prompt = context.system_prompt.clone();
    let turn_route = context.turn_route.clone();
    let surfaces = context.surfaces.clone();
    let state_for_task = state.clone();
    let (frames_tx, frames_rx) = mpsc::unbounded_channel::<(String, Value)>();
    let (approval_tx, mut approval_rx) = mpsc::unbounded_channel::<Value>();
    let registry = Arc::clone(&state.approvals);
    let owner_scope = Arc::clone(&state.idempotency_scope);
    registry.register(&run_id, &owner_scope);
    let guard = RunGuard {
        registry: Arc::clone(&registry),
        run_id: run_id.clone(),
    };
    let cancel =
        state
            .runs
            .register_session_stream(&owner_scope, &run_id, &session_id, &state.model_name);
    let task_cancel = cancel.clone();
    let seq = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let session_id_for_frames = session_id.clone();
    let run_id_for_frames = run_id.clone();
    let frame = move |name: &str, mut payload: Value| -> (String, Value) {
        let seq = seq.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if let Some(object) = payload.as_object_mut() {
            object
                .entry("session_id".to_owned())
                .or_insert_with(|| json!(session_id_for_frames));
            object
                .entry("run_id".to_owned())
                .or_insert_with(|| json!(run_id_for_frames));
            object.entry("seq".to_owned()).or_insert_with(|| json!(seq));
            object
                .entry("ts".to_owned())
                .or_insert_with(|| json!(now_secs_f64()));
        }
        (name.to_owned(), payload)
    };
    let frame_for_task = frame.clone();
    let setup = super::StreamSetup {
        registry: Arc::clone(&state.approvals),
        clarify: Arc::clone(&state.clarify),
        run_id: run_id.clone(),
        events: approval_tx,
    };
    let session_id_for_task = session_id.clone();
    let message_id_for_task = message_id.clone();
    let run_id_for_task_status = run_id.clone();
    let task = tokio::spawn(async move {
        let _slot = slot;
        let _run_guard = guard;
        let _lease = lease;
        let send = |name: &str, payload: Value| {
            let _ = frames_tx.send(frame_for_task(name, payload));
        };
        state_for_task.runs.mark_running(&run_id_for_task_status);
        send(
            "run.started",
            json!({
                "user_message": {"role": "user", "content": user_message},
                "runtime": runtime,
            }),
        );
        let turn = super::messages::ChatTurn {
            system_prompt,
            history: Vec::new(),
            user_message: user_message.clone(),
            first_user: String::new(),
        };
        let mut prepared = match prepare_gateway_turn_with_surfaces(
            &state_for_task.profile_root,
            &state_for_task.processes,
            &state_for_task.reviews,
            RequestedSession::Explicit(session_id_parsed),
            Some(setup),
            &turn,
            API_SERVER_PLATFORM,
            turn_route.as_ref(),
            surfaces,
        )
        .await
        {
            Ok(prepared) => prepared,
            Err(error) => {
                let message =
                    hermes_tools::redact::redact_sensitive_text(&format!("{error:#}"), true);
                send("error", json!({"message": message}));
                let mut terminal = terminal_fields("failed");
                terminal.insert("error".to_owned(), json!(message));
                terminal.insert("output".to_owned(), json!(""));
                let mut run_payload = Value::Object(terminal.clone());
                if let Some(object) = run_payload.as_object_mut() {
                    object.insert("session_id".to_owned(), json!(session_id_for_task));
                    object.insert("message_id".to_owned(), json!(message_id_for_task));
                    object.insert("usage".to_owned(), json!({}));
                    object.insert("runtime".to_owned(), json!({}));
                }
                state_for_task
                    .runs
                    .finish(&run_id_for_task_status, "failed", terminal);
                send("run.failed", run_payload);
                send("done", json!({}));
                return;
            }
        };
        send(
            "message.started",
            json!({"message": {"id": message_id_for_task, "role": "assistant"}}),
        );
        let (outcome, usage) = {
            let calls = Arc::clone(&prepared.tools.calls);
            let results = Arc::clone(&prepared.tools.results);
            let (sender, mut receiver) = mpsc::channel(16);
            let task_cancel_inner = task_cancel.clone();
            let content = prepared.input_text(&user_message);
            let run = run_turn(
                &mut prepared.session,
                &mut prepared.model,
                &prepared.tools,
                TurnInput::New(content),
                sender,
                task_cancel_inner,
                TurnLimits {
                    max_model_calls: prepared.max_model_calls,
                    timeout: TURN_TIMEOUT,
                    compaction: Some(prepared.compaction.clone()),
                },
            );
            tokio::pin!(run);
            let mut usage = TokenUsage::default();
            let mut outcome: Option<Result<CommittedTurn, TurnError>> = None;
            loop {
                tokio::select! {
                    event = receiver.recv() => {
                        match event {
                            Some(TurnEvent::Text { delta }) if !delta.is_empty() => {
                                send("assistant.delta", json!({
                                    "message_id": message_id_for_task,
                                    "delta": delta,
                                }));
                            }
                            Some(TurnEvent::Reasoning { .. }) => {}
                            Some(TurnEvent::Usage { counts }) => {
                                usage = super::merge_usage(usage, counts);
                            }
                            Some(TurnEvent::ToolStarted { id, name }) => {
                                if name.starts_with('_') { continue; }
                                let arguments = calls.lock().ok().and_then(|calls| calls.get(&id).cloned()).map(|call| call.arguments).unwrap_or(Value::Null);
                                send("tool.started", json!({
                                    "message_id": message_id_for_task,
                                    "tool_name": name,
                                    "preview": super::tool_progress::preview(&name, &arguments),
                                    "args": arguments,
                                }));
                            }
                            Some(TurnEvent::ToolFinished { id }) | Some(TurnEvent::ToolBlocked { id }) => {
                                let call = calls.lock().ok().and_then(|calls| calls.get(&id).cloned());
                                let name = call.as_ref().map(|call| call.name.clone()).unwrap_or_default();
                                let result = results.lock().ok().and_then(|mut results| results.remove(&id));
                                let failed = result.as_deref().is_some_and(|result| super::runs::is_failure(&name, result));
                                let preview = result.as_deref().map(super::runs::tool_result_preview).unwrap_or_default();
                                send(if failed { "tool.failed" } else { "tool.completed" }, json!({
                                    "message_id": message_id_for_task,
                                    "tool_name": name,
                                    "preview": preview,
                                }));
                            }
                            Some(_) => {}
                            None => break,
                        }
                    }
                    Some(prompt) = approval_rx.recv() => {
                        let name = prompt
                            .get("event")
                            .and_then(Value::as_str)
                            .unwrap_or("approval.request")
                            .to_owned();
                        send(&name, prompt);
                    }
                    result = &mut run, if outcome.is_none() => {
                        outcome = Some(result);
                    }
                }
            }
            let outcome = match outcome {
                Some(outcome) => outcome,
                None => run.await,
            };
            (outcome, usage)
        };
        if outcome.is_ok() {
            prepared.review_after_turn().await;
        }
        let turn_messages = {
            let all = prepared.session.inner.load().await.unwrap_or_default();
            turn_transcript_messages(&all)
        };
        let runtime_meta = runtime;
        let effective_session_id = session_id_for_task;
        match outcome {
            Ok(committed) => {
                let mut terminal = terminal_fields("completed");
                terminal.insert("session_id".to_owned(), json!(effective_session_id));
                terminal.insert("message_id".to_owned(), json!(message_id_for_task));
                terminal.insert("output".to_owned(), json!(committed.response));
                let mut completed = Map::new();
                completed.insert("session_id".to_owned(), json!(effective_session_id));
                completed.insert("message_id".to_owned(), json!(message_id_for_task));
                completed.insert("content".to_owned(), json!(committed.response));
                completed.insert("runtime".to_owned(), runtime_meta.clone());
                completed.extend(terminal.clone());
                send("assistant.completed", Value::Object(completed));
                let mut run_payload = terminal.clone();
                run_payload.insert("messages".to_owned(), json!(turn_messages));
                run_payload.insert(
                    "usage".to_owned(),
                    usage_payload(usage, Some(&runtime_meta)),
                );
                run_payload.insert("runtime".to_owned(), runtime_meta.clone());
                let mut status = terminal;
                status.insert(
                    "usage".to_owned(),
                    usage_payload(usage, Some(&runtime_meta)),
                );
                status.insert("runtime".to_owned(), runtime_meta.clone());
                state_for_task
                    .runs
                    .finish(&run_id_for_task_status, "completed", status);
                send("run.completed", Value::Object(run_payload));
            }
            Err(TurnError::Cancelled) => {
                let terminal = terminal_fields("cancelled");
                let mut completed = terminal.clone();
                completed.insert("session_id".to_owned(), json!(effective_session_id));
                completed.insert("message_id".to_owned(), json!(message_id_for_task));
                completed.insert("content".to_owned(), json!("Operation interrupted."));
                completed.insert("runtime".to_owned(), runtime_meta.clone());
                send("assistant.completed", Value::Object(completed));
                let mut run_payload = terminal.clone();
                run_payload.insert("messages".to_owned(), json!(turn_messages));
                run_payload.insert(
                    "usage".to_owned(),
                    usage_payload(usage, Some(&runtime_meta)),
                );
                run_payload.insert("runtime".to_owned(), runtime_meta.clone());
                let mut status = terminal;
                status.insert(
                    "usage".to_owned(),
                    usage_payload(usage, Some(&runtime_meta)),
                );
                status.insert("runtime".to_owned(), runtime_meta.clone());
                state_for_task
                    .runs
                    .finish(&run_id_for_task_status, "cancelled", status);
                send("run.cancelled", Value::Object(run_payload));
            }
            Err(error) => {
                let mut terminal = terminal_fields("failed");
                let reason = match error {
                    TurnError::Budget => {
                        format!(
                            "max_iterations_reached({}/{})",
                            prepared.max_model_calls, prepared.max_model_calls
                        )
                    }
                    TurnError::Empty => "empty_response_exhausted".to_owned(),
                    _ => "The configured model request failed".to_owned(),
                };
                terminal.insert("turn_exit_reason".to_owned(), json!(reason));
                let mut completed = terminal.clone();
                completed.insert("session_id".to_owned(), json!(effective_session_id));
                completed.insert("message_id".to_owned(), json!(message_id_for_task));
                completed.insert("content".to_owned(), json!(""));
                completed.insert("runtime".to_owned(), runtime_meta.clone());
                send("assistant.completed", Value::Object(completed));
                let mut run_payload = terminal.clone();
                run_payload.insert("messages".to_owned(), json!(turn_messages));
                run_payload.insert(
                    "usage".to_owned(),
                    usage_payload(usage, Some(&runtime_meta)),
                );
                run_payload.insert("runtime".to_owned(), runtime_meta.clone());
                let mut status = terminal;
                status.insert(
                    "usage".to_owned(),
                    usage_payload(usage, Some(&runtime_meta)),
                );
                status.insert("runtime".to_owned(), runtime_meta.clone());
                state_for_task
                    .runs
                    .finish(&run_id_for_task_status, "failed", status);
                send("run.failed", Value::Object(run_payload));
            }
        }
        send("done", json!({}));
    });
    let stream = SessionSse {
        receiver: frames_rx,
        task: super::GatewayStreamTask {
            cancel,
            task: Some(task),
            cleanup_grace: Duration::from_secs(2),
        },
    };
    let body = stream::unfold(stream, |mut state| async move {
        state
            .next_event()
            .await
            .map(|event| (Ok::<_, std::convert::Infallible>(event), state))
    });
    let mut response = Sse::new(body)
        .keep_alive(
            KeepAlive::new()
                .interval(Duration::from_secs(10))
                .text("keepalive"),
        )
        .into_response();
    attach_session_headers(&mut response, &session_id, session_key_response);
    response
}

struct SessionSse {
    receiver: mpsc::UnboundedReceiver<(String, Value)>,
    #[allow(dead_code)]
    task: super::GatewayStreamTask<()>,
}

impl SessionSse {
    async fn next_event(&mut self) -> Option<Event> {
        let (name, payload) = self.receiver.recv().await?;
        Some(Event::default().event(name).data(payload.to_string()))
    }
}

/// Per-turn transcript slice after the last user row, in OpenAI wire shape (assistant and tool
/// rows only), matching upstream's `run.completed.messages` reconciliation payload.
fn turn_transcript_messages(messages: &[hermes_contracts::Message]) -> Vec<Value> {
    let last_user = messages
        .iter()
        .rposition(|message| matches!(message, hermes_contracts::Message::User { .. }));
    let start = last_user.map_or(0, |index| index + 1);
    let mut out = Vec::new();
    for message in &messages[start..] {
        let wire = match message {
            hermes_contracts::Message::User { .. } => continue,
            hermes_contracts::Message::Assistant { content, .. } => {
                json!({"role": "assistant", "content": content})
            }
            hermes_contracts::Message::AssistantToolCalls { calls, content, .. } => {
                let calls: Vec<Value> = calls
                    .iter()
                    .map(|call| {
                        json!({
                            "id": call.id,
                            "type": "function",
                            "function": {
                                "name": call.name,
                                "arguments": call.arguments.to_string(),
                            }
                        })
                    })
                    .collect();
                json!({
                    "role": "assistant",
                    "content": content.clone().unwrap_or_default(),
                    "tool_calls": calls,
                })
            }
            hermes_contracts::Message::Tool {
                tool_call_id,
                content,
                ..
            } => json!({
                "role": "tool",
                "tool_call_id": tool_call_id,
                "content": content,
            }),
        };
        out.push(wire);
    }
    out
}
