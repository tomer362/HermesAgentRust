//! Dashboard session depth handlers: import/prune/bulk-delete/empty sweeps, search, timeline,
//! around, mutation snapshots/receipts and richer listing. Every handler preserves the shared
//! dashboard auth/CSRF gate and the existing API-key compatibility dispatch.

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use hermes_sqlite::{
    DashboardListQuery, DashboardPatch, DashboardPruneQuery, DashboardSearchQuery,
    DashboardSessionError, ReceiptIdentity, count_empty_sessions, dashboard_bulk_delete,
    dashboard_delete_session, dashboard_import_sessions, dashboard_latest_descendant,
    dashboard_list_sessions, dashboard_mutation_snapshot, dashboard_owner_backfill,
    dashboard_patch_session, dashboard_prune_sessions, dashboard_search_sessions,
    dashboard_session_detail, dashboard_session_messages, dashboard_session_messages_around,
    dashboard_session_timeline, delete_empty_sessions, validate_dashboard_import,
};
use hermes_tools::setup_beat;
use serde_json::{Map, Value, json};

use super::super::{GatewayState, auth_error, authorized, validate_session_id};
use super::{
    finish_dashboard_response, gate_check, json_error, parse_bool_text, parse_nonnegative_i64,
    query_value, resolve_profile, use_gateway_session_handler,
};

enum Client {
    Gateway,
    Dashboard,
}

fn check_access(
    state: &GatewayState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
) -> Result<Client, Response> {
    if use_gateway_session_handler(state, headers) {
        if !authorized(headers, &state.api_key) {
            return Err(auth_error());
        }
        return Ok(Client::Gateway);
    }
    if let Err(response) = gate_check(state, method, uri.path(), uri.query(), headers) {
        return Err(finish_dashboard_response(response, uri.path()));
    }
    Ok(Client::Dashboard)
}

fn complete(client: Client, response: Response, uri: &Uri) -> Response {
    match client {
        Client::Dashboard => finish_dashboard_response(response, uri.path()),
        Client::Gateway => response,
    }
}

fn corpus_error(message: impl Into<String>) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({"detail": {
            "error": "state_db_corrupt",
            "message": message.into(),
        }})),
    )
        .into_response()
}

fn session_error(error: DashboardSessionError) -> Response {
    match error {
        DashboardSessionError::NotFound => json_error(StatusCode::NOT_FOUND, "Session not found"),
        DashboardSessionError::Busy(_) => json_error(StatusCode::CONFLICT, "session_busy"),
        DashboardSessionError::RevisionConflict => {
            json_error(StatusCode::CONFLICT, "revision_conflict")
        }
        DashboardSessionError::StaleGeneration => {
            json_error(StatusCode::CONFLICT, "stale_generation")
        }
        DashboardSessionError::StaleEpoch => json_error(StatusCode::CONFLICT, "stale_epoch"),
        DashboardSessionError::IdentityRequired => {
            json_error(StatusCode::CONFLICT, "mutation_identity_required")
        }
        DashboardSessionError::AdmissionConflict => {
            json_error(StatusCode::CONFLICT, "admission_conflict")
        }
        DashboardSessionError::InvalidParams(message) => {
            json_error(StatusCode::BAD_REQUEST, message)
        }
        DashboardSessionError::ImportInvalid(errors) => (
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": {"errors": errors}})),
        )
            .into_response(),
        DashboardSessionError::InvalidTitle(message) => {
            json_error(StatusCode::BAD_REQUEST, message)
        }
        DashboardSessionError::Deleted(id) => json_error(
            StatusCode::CONFLICT,
            format!("Session was deleted; its id cannot be reused: {id}"),
        ),
        DashboardSessionError::Exists(id) => json_error(
            StatusCode::CONFLICT,
            format!("Session already exists: {id}"),
        ),
        DashboardSessionError::Corrupt(reason) => corpus_error(format!(
            "state.db corrupt — run `hermes doctor` (then `hermes doctor --fix` or `hermes sessions repair`). {reason}"
        )),
        DashboardSessionError::Store(_) => {
            json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error")
        }
    }
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, DashboardSessionError> + Send + 'static,
) -> Result<T, Response> {
    match tokio::task::spawn_blocking(operation).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(session_error(error)),
        Err(_) => Err(json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Internal server error",
        )),
    }
}

fn profile_name(state: &GatewayState) -> String {
    state
        .profile_name
        .clone()
        .unwrap_or_else(|| "default".to_owned())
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

fn csv(value: Option<String>) -> Vec<String> {
    value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_json_object(body: &Bytes) -> Result<Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => Ok(map),
        Ok(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
        )),
        Err(_) => Err(json_error(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
        )),
    }
}

fn parse_receipt_body(map: &Map<String, Value>) -> Result<Option<ReceiptIdentity>, Response> {
    let request_id = map.get("request_id");
    let expected_revision = map.get("expected_revision");
    let expected_generation = map.get("expected_generation");
    if request_id.is_none() && expected_revision.is_none() && expected_generation.is_none() {
        return Ok(None);
    }
    let Some(request_id) = request_id
        .and_then(Value::as_str)
        .filter(|id| !id.trim().is_empty())
    else {
        return Err(json_error(
            StatusCode::CONFLICT,
            "mutation_identity_required",
        ));
    };
    let Some(expected_revision) = expected_revision
        .and_then(Value::as_i64)
        .filter(|v| *v >= 0)
    else {
        return Err(json_error(
            StatusCode::CONFLICT,
            "mutation_identity_required",
        ));
    };
    let expected_generation = match expected_generation {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => match number.as_i64().filter(|value| *value >= 0) {
            Some(value) => Some(value),
            None => {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "expected_generation must be a non-negative integer",
                ));
            }
        },
        Some(_) => {
            return Err(json_error(
                StatusCode::BAD_REQUEST,
                "expected_generation must be a non-negative integer",
            ));
        }
    };
    Ok(Some(ReceiptIdentity {
        request_id: request_id.to_owned(),
        expected_revision,
        expected_generation,
    }))
}

fn parse_receipt_query(uri: &Uri) -> Result<Option<ReceiptIdentity>, Response> {
    let query = uri.query();
    let request_id = query_value(query, "request_id");
    let expected_revision = query_value(query, "expected_revision");
    let expected_generation = query_value(query, "expected_generation");
    if request_id.is_none() && expected_revision.is_none() && expected_generation.is_none() {
        return Ok(None);
    }
    let Some(request_id) = request_id.filter(|id| !id.trim().is_empty()) else {
        return Err(json_error(
            StatusCode::CONFLICT,
            "mutation_identity_required",
        ));
    };
    let Some(expected_revision) = expected_revision
        .and_then(|raw| raw.trim().parse::<i64>().ok())
        .filter(|value| *value >= 0)
    else {
        return Err(json_error(
            StatusCode::CONFLICT,
            "mutation_identity_required",
        ));
    };
    let expected_generation = match expected_generation {
        None => None,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if value >= 0 => Some(value),
            _ => {
                return Err(json_error(
                    StatusCode::BAD_REQUEST,
                    "expected_generation must be a non-negative integer",
                ));
            }
        },
    };
    Ok(Some(ReceiptIdentity {
        request_id,
        expected_revision,
        expected_generation,
    }))
}

fn scrub_deleted_files(root: &std::path::Path, ids: &[String]) {
    for id in ids {
        if id.trim().is_empty() || id.contains(['/', '\\']) || id.contains("..") {
            continue;
        }
        super::super::sessions::scrub_session_files(root, id);
    }
}

fn deleted_ids_from_value(result: &Value) -> Vec<String> {
    result
        .get("deleted_ids")
        .and_then(Value::as_array)
        .map(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn profile_name_for_root(root: &std::path::Path) -> String {
    if root
        .parent()
        .and_then(|parent| parent.file_name())
        .and_then(|name| name.to_str())
        == Some("profiles")
    {
        root.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("default")
            .to_owned()
    } else {
        "default".to_owned()
    }
}

async fn notify_sessions_deleted(
    state: &GatewayState,
    primary: &str,
    deleted_ids: &[String],
    reason: &str,
) {
    let profile = profile_name_for_root(&state.profile_root);
    state
        .ws_chat
        .notify_session_deleted(primary, deleted_ids, reason, &profile)
        .await;
}

// ---------------------------------------------------------------- listing / detail

pub(crate) async fn sessions_index_depth(state: GatewayState, uri: Uri) -> Response {
    let query = uri.query();
    let archived = query_value(query, "archived").unwrap_or_else(|| "exclude".to_owned());
    if !matches!(archived.as_str(), "exclude" | "only" | "include") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "archived must be one of: exclude, only, include",
        );
    }
    let order = query_value(query, "order").unwrap_or_else(|| "created".to_owned());
    if !matches!(order.as_str(), "created" | "recent") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "order must be one of: created, recent",
        );
    }
    let limit = match parse_nonnegative_i64(query_value(query, "limit").as_deref(), 20, 100) {
        Ok(value) => value as usize,
        Err(()) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "limit must be a non-negative integer",
            );
        }
    };
    let offset = match parse_nonnegative_i64(query_value(query, "offset").as_deref(), 0, 1_000_000)
    {
        Ok(value) => value as usize,
        Err(()) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                "offset must be a non-negative integer",
            );
        }
    };
    let min_messages =
        match parse_nonnegative_i64(query_value(query, "min_messages").as_deref(), 0, 1_000_000) {
            Ok(value) => value,
            Err(()) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "min_messages must be a non-negative integer",
                );
            }
        };
    let pinned = match query_value(query, "pinned") {
        None => None,
        Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => Some(true),
            "0" | "false" | "no" | "off" => Some(false),
            _ => return json_error(StatusCode::BAD_REQUEST, "pinned must be a boolean"),
        },
    };
    let full = parse_bool_text(query_value(query, "full").as_deref());
    let source = query_value(query, "source").filter(|value| !value.trim().is_empty());
    let title = query_value(query, "title").filter(|value| !value.trim().is_empty());
    let include_hidden = parse_bool_text(query_value(query, "include_hidden").as_deref());
    let query = DashboardListQuery {
        limit,
        offset,
        order_recent: order == "recent",
        archived,
        source,
        sources: csv(query_value(query, "sources")),
        exclude_sources: csv(query_value(query, "exclude_sources")),
        cwd_prefix: query_value(query, "cwd_prefix").filter(|value| !value.trim().is_empty()),
        title,
        pinned,
        include_children: parse_bool_text(query_value(query, "include_children").as_deref()),
        include_subagents: parse_bool_text(query_value(query, "include_subagents").as_deref()),
        include_hidden,
        min_messages,
        full,
    };
    let root = state.profile_root.clone();
    let profile = profile_name(&state);
    let profile_for_query = profile.clone();
    let page =
        match blocking(move || dashboard_list_sessions(&root, &query, &profile_for_query)).await {
            Ok(page) => page,
            Err(response) => return response,
        };
    let now = super::unix_now();
    let rows: Vec<Value> = page
        .sessions
        .iter()
        .map(|session| session.to_json(&profile, now, full))
        .collect();
    let data = rows.clone();
    Json(json!({
        "object": "list",
        "sessions": rows,
        "data": data,
        "total": page.total,
        "limit": limit,
        "offset": offset,
        "has_more": page.has_more,
        "storage": Value::Object(page.storage),
    }))
    .into_response()
}

pub(crate) async fn compat_sessions_search(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let client = match check_access(&state, &Method::GET, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    let query = uri.query();
    let q = query_value(query, "q").unwrap_or_default();
    if q.trim().is_empty() {
        return complete(client, Json(json!({"results": []})).into_response(), &uri);
    }
    let limit = match parse_nonnegative_i64(query_value(query, "limit").as_deref(), 20, 100) {
        Ok(value) => value as usize,
        Err(()) => {
            return complete(
                client,
                json_error(
                    StatusCode::BAD_REQUEST,
                    "limit must be a non-negative integer",
                ),
                &uri,
            );
        }
    };
    let search = DashboardSearchQuery {
        q,
        limit,
        source: query_value(query, "source").filter(|value| !value.trim().is_empty()),
        sources: csv(query_value(query, "sources")),
        exclude_sources: csv(query_value(query, "exclude_sources")),
    };
    let root = state.profile_root.clone();
    let profile = profile_name(&state);
    let response = match blocking(move || dashboard_search_sessions(&root, &profile, &search)).await
    {
        Ok(results) => Json(json!({"results": results})).into_response(),
        Err(response) => response,
    };
    complete(client, response, &uri)
}

pub(crate) async fn compat_mutation_snapshot(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let client = match check_access(&state, &Method::GET, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    let response = if session_id.is_empty() || session_id.chars().count() > 256 {
        session_error(DashboardSessionError::InvalidParams(
            "Invalid session ID".to_owned(),
        ))
    } else {
        let root = state.profile_root.clone();
        let id = session_id.clone();
        match blocking(move || dashboard_mutation_snapshot(&root, &id)).await {
            Ok(snapshot) => Json(snapshot.to_json()).into_response(),
            Err(response) => response,
        }
    };
    complete(client, response, &uri)
}

pub(crate) async fn compat_session_detail(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let client = match check_access(&state, &Method::GET, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    let resolved = match resolve_profile(&state.profile_root, &session_id) {
        Ok(id) => id,
        Err(response) => {
            // Fresh stores have no database; keep the existing 404 shape for unknown ids.
            let response = if response.status() == StatusCode::INTERNAL_SERVER_ERROR {
                json_error(StatusCode::NOT_FOUND, "Session not found")
            } else {
                response
            };
            return complete(client, response, &uri);
        }
    };
    let root = state.profile_root.clone();
    let profile = profile_name(&state);
    let response =
        match blocking(move || dashboard_session_detail(&root, &resolved, &profile)).await {
            Ok(Some(mut row)) => {
                if let Some(object) = row.as_object_mut() {
                    object.insert("object".to_owned(), json!("hermes.session"));
                    let session = Value::Object(object.clone());
                    object.insert("session".to_owned(), session);
                }
                Json(row).into_response()
            }
            Ok(None) => json_error(StatusCode::NOT_FOUND, "Session not found"),
            Err(response) => response,
        };
    complete(client, response, &uri)
}

pub(crate) async fn compat_latest_descendant(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let client = match check_access(&state, &Method::GET, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    let resolved = match resolve_profile(&state.profile_root, &session_id) {
        Ok(id) => id,
        Err(response) => return complete(client, response, &uri),
    };
    let root = state.profile_root.clone();
    let id_for_call = resolved.clone();
    let response = match blocking(move || dashboard_latest_descendant(&root, &id_for_call)).await {
        Ok(Some((latest, path))) => {
            let requested = path.first().cloned().unwrap_or_else(|| resolved.clone());
            Json(json!({
                "requested_session_id": requested,
                "session_id": latest,
                "path": path,
                "changed": !path.is_empty() && latest != path[0],
            }))
            .into_response()
        }
        Ok(None) => json_error(StatusCode::NOT_FOUND, "Session not found"),
        Err(response) => response,
    };
    complete(client, response, &uri)
}

// ---------------------------------------------------------------- messages / timeline / around

pub(crate) async fn compat_session_messages(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let client = match check_access(&state, &Method::GET, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    if let Err(response) = validate_session_id(&session_id) {
        return complete(client, json_error(StatusCode::BAD_REQUEST, response), &uri);
    }
    let query = uri.query();
    let order = query_value(query, "order").map(|value| value.trim().to_owned());
    if let Some(order) = order.as_deref()
        && !order.is_empty()
        && !matches!(order, "oldest" | "latest")
    {
        return complete(
            client,
            json_error(
                StatusCode::BAD_REQUEST,
                "order must be one of: oldest, latest",
            ),
            &uri,
        );
    }
    let order = order.filter(|order| !order.is_empty());
    let raw_limit = query_value(query, "limit");
    let raw_offset = query_value(query, "offset").unwrap_or_else(|| "0".to_owned());
    let offset = match raw_offset.trim().parse::<i64>() {
        Ok(value) if value >= 0 => value as usize,
        _ => {
            return complete(
                client,
                json_error(
                    StatusCode::BAD_REQUEST,
                    "limit and offset must be non-negative integers",
                ),
                &uri,
            );
        }
    };
    let requested_limit = match raw_limit {
        None => None,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if value >= 0 => Some(value as usize),
            _ => {
                return complete(
                    client,
                    json_error(
                        StatusCode::BAD_REQUEST,
                        "limit and offset must be non-negative integers",
                    ),
                    &uri,
                );
            }
        },
    };
    let include_compacted = query_value(query, "include_compacted")
        .map(|value| parse_bool_text(Some(&value)))
        .unwrap_or(false);
    let inline_images = query_value(query, "inline_images")
        .map(|value| parse_bool_text(Some(&value)))
        .unwrap_or(true);
    let resolved = match resolve_profile(&state.profile_root, &session_id) {
        Ok(id) => id,
        Err(response) => return complete(client, response, &uri),
    };
    let default_page = requested_limit.is_none();
    let latest_page = order.as_deref() == Some("latest") || (order.is_none() && default_page);
    let limit = if default_page {
        500
    } else {
        requested_limit.unwrap_or(500).min(500)
    };
    let root = state.profile_root.clone();
    let profile = profile_name(&state);
    let order_for_query = order.clone();
    let resolved_for_call = resolved.clone();
    let response = match blocking(move || {
        dashboard_session_messages(
            &root,
            &resolved_for_call,
            &profile,
            limit,
            offset,
            order_for_query.as_deref(),
            include_compacted,
            latest_page,
            inline_images,
        )
    })
    .await
    {
        Ok(Some(page)) => {
            let data = page.messages.clone();
            let returned = page.messages.len();
            Json(json!({
                "object": "list",
                "session_id": page.session_id,
                "profile": profile_name(&state),
                "messages": page.messages,
                "data": data,
                "pagination": {
                    "limit": page.limit,
                    "offset": page.offset,
                    "order": order.unwrap_or_else(|| if latest_page { "latest".to_owned() } else { "oldest".to_owned() }),
                    "returned": returned,
                },
            }))
            .into_response()
        }
        Ok(None) => json_error(StatusCode::NOT_FOUND, "Session not found"),
        Err(response) => response,
    };
    complete(client, response, &uri)
}

pub(crate) async fn compat_session_timeline(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let client = match check_access(&state, &Method::GET, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    if let Err(response) = validate_session_id(&session_id) {
        return complete(client, json_error(StatusCode::BAD_REQUEST, response), &uri);
    }
    let query = uri.query();
    let limit = match query_value(query, "limit") {
        None => 500usize,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if (1..=500).contains(&value) => value as usize,
            _ => {
                return complete(
                    client,
                    json_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "limit must be between 1 and 500",
                    ),
                    &uri,
                );
            }
        },
    };
    let after_row_id = match query_value(query, "after_row_id") {
        None => 0i64,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if value >= 0 => value,
            _ => {
                return complete(
                    client,
                    json_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "after_row_id must be a non-negative integer",
                    ),
                    &uri,
                );
            }
        },
    };
    let root = state.profile_root.clone();
    let profile = profile_name(&state);
    let response = match blocking(move || {
        dashboard_session_timeline(&root, &session_id, &profile, limit, after_row_id)
    })
    .await
    {
        Ok(page) => Json(page.to_json()).into_response(),
        Err(response) => response,
    };
    complete(client, response, &uri)
}

pub(crate) async fn compat_session_messages_around(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let client = match check_access(&state, &Method::GET, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    if let Err(response) = validate_session_id(&session_id) {
        return complete(client, json_error(StatusCode::BAD_REQUEST, response), &uri);
    }
    let query = uri.query();
    let row_id = match query_value(query, "row_id") {
        None => {
            return complete(
                client,
                json_error(StatusCode::UNPROCESSABLE_ENTITY, "row_id is required"),
                &uri,
            );
        }
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if value >= 1 => value,
            _ => {
                return complete(
                    client,
                    json_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "row_id must be a positive integer",
                    ),
                    &uri,
                );
            }
        },
    };
    let limit = match query_value(query, "limit") {
        None => 120usize,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(value) if (1..=120).contains(&value) => value as usize,
            _ => {
                return complete(
                    client,
                    json_error(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "limit must be between 1 and 120",
                    ),
                    &uri,
                );
            }
        },
    };
    let root = state.profile_root.clone();
    let profile = profile_name(&state);
    let response = match tokio::task::spawn_blocking(move || {
        dashboard_session_messages_around(&root, &session_id, &profile, row_id, limit)
    })
    .await
    {
        Ok(Ok(page)) => Json(page.to_json()).into_response(),
        Ok(Err(DashboardSessionError::NotFound)) => {
            json_error(StatusCode::NOT_FOUND, "Prompt not found")
        }
        Ok(Err(error)) => session_error(error),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Internal server error"),
    };
    complete(client, response, &uri)
}

// ---------------------------------------------------------------- receipted patch/delete

pub(crate) async fn compat_session_patch(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let client = match check_access(&state, &Method::PATCH, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    if let Err(message) = validate_session_id(&session_id) {
        return complete(client, json_error(StatusCode::BAD_REQUEST, message), &uri);
    }
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return complete(client, response, &uri),
    };
    let allowed = [
        "title",
        "end_reason",
        "pinned",
        "archived",
        "hidden",
        "unread",
        "request_id",
        "expected_revision",
        "expected_generation",
        "profile",
    ];
    let mut unknown: Vec<String> = map
        .keys()
        .filter(|key| !allowed.contains(&key.as_str()))
        .cloned()
        .collect();
    unknown.sort();
    if !unknown.is_empty() {
        return complete(
            client,
            json_error(
                StatusCode::BAD_REQUEST,
                format!("Unsupported session fields: {}", unknown.join(", ")),
            ),
            &uri,
        );
    }
    for flag in ["pinned", "archived", "hidden", "unread"] {
        if let Some(value) = map.get(flag)
            && !value.is_boolean()
        {
            return complete(
                client,
                json_error(
                    StatusCode::BAD_REQUEST,
                    format!("'{flag}' must be a boolean"),
                ),
                &uri,
            );
        }
    }
    let receipt = match parse_receipt_body(&map) {
        Ok(receipt) => receipt,
        Err(response) => return complete(client, response, &uri),
    };
    let resolved = match resolve_profile(&state.profile_root, &session_id) {
        Ok(id) => id,
        Err(response) => return complete(client, response, &uri),
    };
    let title = map.get("title").map(|value| {
        if value.is_null() {
            None
        } else {
            Some(python_str(value))
        }
    });
    let end_reason = map
        .get("end_reason")
        .filter(|value| !value.is_null())
        .map(python_str)
        .filter(|reason| !reason.trim().is_empty());
    let patch = DashboardPatch {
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
    let response =
        match blocking(move || dashboard_patch_session(&root, &resolved, &patch, receipt.as_ref()))
            .await
        {
            Ok(result) => Json(result).into_response(),
            Err(response) => response,
        };
    complete(client, response, &uri)
}

pub(crate) async fn compat_session_delete(
    State(state): State<GatewayState>,
    Path(session_id): Path<String>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let client = match check_access(&state, &Method::DELETE, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    if let Err(message) = validate_session_id(&session_id) {
        return complete(client, json_error(StatusCode::BAD_REQUEST, message), &uri);
    }
    let receipt = match parse_receipt_query(&uri) {
        Ok(receipt) => receipt,
        Err(response) => return complete(client, response, &uri),
    };
    let resolved = if receipt.is_some() {
        // Receipt replay must resolve before session existence/target lookups.
        session_id.clone()
    } else {
        match resolve_profile(&state.profile_root, &session_id) {
            Ok(id) => id,
            Err(_) => session_id.clone(),
        }
    };
    let root = state.profile_root.clone();
    let profile_root = state.profile_root.clone();
    let delete_profile = state.profile_root.clone();
    let delete_id = resolved.clone();
    let hook_primary = resolved.clone();
    let response = match blocking(move || {
        let selected = [delete_id.clone()];
        setup_beat::delete_chats_guarded(
            &delete_profile,
            &selected,
            || dashboard_delete_session(&root, &resolved, receipt.as_ref()),
            deleted_ids_from_value,
        )
    })
    .await
    {
        Ok(result) => {
            let deleted = deleted_ids_from_value(&result);
            scrub_deleted_files(&profile_root, &deleted);
            notify_sessions_deleted(&state, &hook_primary, &deleted, "delete").await;
            Json(result).into_response()
        }
        Err(response) => response,
    };
    complete(client, response, &uri)
}

// ---------------------------------------------------------------- bulk / empty / prune / import

pub(crate) async fn compat_bulk_delete(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let client = match check_access(&state, &Method::POST, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return complete(client, response, &uri),
    };
    let Some(ids) = map.get("ids").and_then(Value::as_array) else {
        return complete(
            client,
            json_error(StatusCode::BAD_REQUEST, "ids must be a list"),
            &uri,
        );
    };
    if ids.len() > 500 {
        return complete(
            client,
            json_error(
                StatusCode::BAD_REQUEST,
                "ids must contain at most 500 entries",
            ),
            &uri,
        );
    }
    let ids: Vec<String> = ids
        .iter()
        .filter_map(|value| value.as_str().map(str::to_owned))
        .collect();
    if !ids.iter().all(|id| !id.trim().is_empty()) {
        return complete(
            client,
            json_error(
                StatusCode::BAD_REQUEST,
                "ids must contain non-empty strings",
            ),
            &uri,
        );
    }
    let root = state.profile_root.clone();
    let profile_root = state.profile_root.clone();
    let delete_profile = state.profile_root.clone();
    let hook_primary = ids.first().cloned().unwrap_or_default();
    let response = match blocking(move || {
        let selected = ids.clone();
        setup_beat::delete_chats_guarded(
            &delete_profile,
            &ids,
            || dashboard_bulk_delete(&root, &selected),
            |outcome| outcome.deleted_ids.clone(),
        )
    })
    .await
    {
        Ok(outcome) => {
            scrub_deleted_files(&profile_root, &outcome.deleted_ids);
            notify_sessions_deleted(&state, &hook_primary, &outcome.deleted_ids, "delete").await;
            Json(json!({
                "ok": true,
                "deleted": outcome.deleted,
                "skipped_active": outcome.skipped_active,
            }))
            .into_response()
        }
        Err(response) => response,
    };
    complete(client, response, &uri)
}

pub(crate) async fn compat_empty_count(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let client = match check_access(&state, &Method::GET, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    let root = state.profile_root.clone();
    let response = match blocking(move || count_empty_sessions(&root)).await {
        Ok(count) => Json(json!({"count": count})).into_response(),
        Err(response) => response,
    };
    complete(client, response, &uri)
}

pub(crate) async fn compat_empty_delete(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    uri: Uri,
) -> Response {
    let client = match check_access(&state, &Method::DELETE, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    let root = state.profile_root.clone();
    let profile_root = state.profile_root.clone();
    let delete_profile = state.profile_root.clone();
    let response = match blocking(move || {
        let ids = delete_empty_sessions(&root)?;
        setup_beat::end_deleted_sessions(&delete_profile, &ids);
        Ok::<_, DashboardSessionError>(ids)
    })
    .await
    {
        Ok(ids) => {
            scrub_deleted_files(&profile_root, &ids);
            notify_sessions_deleted(
                &state,
                ids.first().map(String::as_str).unwrap_or(""),
                &ids,
                "delete",
            )
            .await;
            Json(json!({"ok": true, "deleted": ids.len()})).into_response()
        }
        Err(response) => response,
    };
    complete(client, response, &uri)
}

pub(crate) async fn compat_import(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let client = match check_access(&state, &Method::POST, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return complete(client, response, &uri),
    };
    let Some(sessions) = map.get("sessions").and_then(Value::as_array) else {
        return complete(
            client,
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"detail": {"errors": [{"index": 0, "error": "sessions must be a list"}]}})),
            )
                .into_response(),
            &uri,
        );
    };
    let validation = match validate_dashboard_import(sessions) {
        Ok(()) => Ok(()),
        Err(errors) => Err((
            StatusCode::BAD_REQUEST,
            Json(json!({"detail": {"errors": errors}})),
        )
            .into_response()),
    };
    if let Err(response) = validation {
        return complete(client, response, &uri);
    }
    let receipt = match parse_receipt_body(&map) {
        Ok(Some(receipt)) => receipt,
        Ok(None) => {
            return complete(
                client,
                json_error(StatusCode::CONFLICT, "mutation_identity_required"),
                &uri,
            );
        }
        Err(response) => return complete(client, response, &uri),
    };
    let anchor = sessions
        .first()
        .and_then(|session| session.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let root = state.profile_root.clone();
    let sessions = sessions.clone();
    let response = match blocking(move || {
        dashboard_import_sessions(&root, &anchor, &sessions, Some(&receipt))
            .map(|outcome| outcome.result)
    })
    .await
    {
        Ok(result) => Json(result).into_response(),
        Err(response) => response,
    };
    complete(client, response, &uri)
}

fn parse_optional_string(map: &Map<String, Value>, key: &str) -> Result<Option<String>, Response> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{key} must be a string"),
        )),
    }
}

fn parse_optional_i64(map: &Map<String, Value>, key: &str) -> Result<Option<i64>, Response> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number.as_i64().map(Some).ok_or_else(|| {
            json_error(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("{key} must be an integer"),
            )
        }),
        Some(_) => Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{key} must be an integer"),
        )),
    }
}

fn parse_optional_f64(map: &Map<String, Value>, key: &str) -> Result<Option<f64>, Response> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .map(Some)
            .ok_or_else(|| {
                json_error(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    format!("{key} must be a finite number"),
                )
            }),
        Some(_) => Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{key} must be a number"),
        )),
    }
}

fn parse_optional_bool(map: &Map<String, Value>, key: &str) -> Result<Option<bool>, Response> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(json_error(
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("{key} must be a boolean"),
        )),
    }
}

pub(crate) async fn compat_prune(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let client = match check_access(&state, &Method::POST, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    let map = match parse_json_object(&body) {
        Ok(map) => map,
        Err(response) => return complete(client, response, &uri),
    };
    let older_than_days_present = map.contains_key("older_than_days")
        && !map.get("older_than_days").is_some_and(Value::is_null);
    let raw_older_than_days = match parse_optional_f64(&map, "older_than_days") {
        Ok(value) => value,
        Err(response) => return complete(client, response, &uri),
    };
    let started_before = match parse_optional_f64(&map, "started_before") {
        Ok(value) => value,
        Err(response) => return complete(client, response, &uri),
    };
    let started_after = match parse_optional_f64(&map, "started_after") {
        Ok(value) => value,
        Err(response) => return complete(client, response, &uri),
    };
    let has_window = started_before.is_some() || started_after.is_some();
    if let Some(days) = raw_older_than_days
        && days < 1.0
        && !has_window
    {
        return complete(
            client,
            json_error(StatusCode::BAD_REQUEST, "older_than_days must be >= 1"),
            &uri,
        );
    }
    let string_fields = [
        "source",
        "title_like",
        "end_reason",
        "cwd_prefix",
        "model_like",
        "provider",
        "user_id",
        "chat_id",
        "chat_type",
        "branch_like",
    ];
    let number_fields = [
        "min_messages",
        "max_messages",
        "min_tokens",
        "max_tokens",
        "min_cost",
        "max_cost",
        "min_tool_calls",
        "max_tool_calls",
    ];
    let attr_filters_set = string_fields
        .iter()
        .any(|key| map.get(*key).is_some_and(|value| !value.is_null()))
        || number_fields
            .iter()
            .any(|key| map.get(*key).is_some_and(|value| !value.is_null()));
    let effective_older_than = if has_window || (attr_filters_set && !older_than_days_present) {
        None
    } else {
        Some(raw_older_than_days.unwrap_or(90.0))
    };
    let include_archived = match parse_optional_bool(&map, "include_archived") {
        Ok(value) => value.unwrap_or(false),
        Err(response) => return complete(client, response, &uri),
    };
    let dry_run = match parse_optional_bool(&map, "dry_run") {
        Ok(value) => value.unwrap_or(false),
        Err(response) => return complete(client, response, &uri),
    };
    let mut criteria = DashboardPruneQuery {
        older_than_days: effective_older_than,
        started_before,
        started_after,
        include_archived,
        dry_run,
        ..Default::default()
    };
    let take_string = |key: &str, slot: &mut Option<String>| -> Result<(), Response> {
        *slot = parse_optional_string(&map, key)?;
        Ok(())
    };
    let result: Result<(), Response> = (|| {
        take_string("source", &mut criteria.source)?;
        take_string("title_like", &mut criteria.title_like)?;
        take_string("end_reason", &mut criteria.end_reason)?;
        take_string("cwd_prefix", &mut criteria.cwd_prefix)?;
        take_string("model_like", &mut criteria.model_like)?;
        take_string("provider", &mut criteria.provider)?;
        take_string("user_id", &mut criteria.user_id)?;
        take_string("chat_id", &mut criteria.chat_id)?;
        take_string("chat_type", &mut criteria.chat_type)?;
        take_string("branch_like", &mut criteria.branch_like)?;
        criteria.min_messages = parse_optional_i64(&map, "min_messages")?;
        criteria.max_messages = parse_optional_i64(&map, "max_messages")?;
        criteria.min_tokens = parse_optional_i64(&map, "min_tokens")?;
        criteria.max_tokens = parse_optional_i64(&map, "max_tokens")?;
        criteria.min_tool_calls = parse_optional_i64(&map, "min_tool_calls")?;
        criteria.max_tool_calls = parse_optional_i64(&map, "max_tool_calls")?;
        criteria.min_cost = parse_optional_f64(&map, "min_cost")?;
        criteria.max_cost = parse_optional_f64(&map, "max_cost")?;
        Ok(())
    })();
    if let Err(response) = result {
        return complete(client, response, &uri);
    }
    let root = state.profile_root.clone();
    let profile_root = state.profile_root.clone();
    let response = match blocking(move || dashboard_prune_sessions(&root, &criteria)).await {
        Ok(outcome) => {
            if !outcome.deleted_ids.is_empty() {
                scrub_deleted_files(&profile_root, &outcome.deleted_ids);
            }
            Json(outcome.response).into_response()
        }
        Err(response) => response,
    };
    complete(client, response, &uri)
}

pub(crate) async fn compat_owner_backfill(
    State(state): State<GatewayState>,
    headers: HeaderMap,
    uri: Uri,
    body: Bytes,
) -> Response {
    let client = match check_access(&state, &Method::POST, &uri, &headers) {
        Ok(client) => client,
        Err(response) => return response,
    };
    if !body.is_empty() && parse_json_object(&body).is_err() {
        return complete(
            client,
            json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
            &uri,
        );
    }
    let stamp = profile_name(&state);
    let root = state.profile_root.clone();
    let stamp_for_call = stamp.clone();
    let response = match blocking(move || dashboard_owner_backfill(&root, &stamp_for_call)).await {
        Ok(stamped) => {
            Json(json!({"ok": true, "stamped": stamped, "profile": stamp})).into_response()
        }
        Err(response) => response,
    };
    complete(client, response, &uri)
}
