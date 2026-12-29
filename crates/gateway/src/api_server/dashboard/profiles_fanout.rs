//! Read-only profile session fan-out routes (`GET /api/profiles/sessions`,
//! `GET /api/profiles/projects/tree`).
//!
//! Bounded port of the fan-out half of upstream `hermes_cli/web_routers/profiles.py`: opens each
//! local profile's session store read-only, projects rows with the shared dashboard listing
//! projection, tags them with their owning profile, merges/sorts/paginates the window and
//! returns per-profile totals plus per-profile errors instead of failing the whole response when
//! one store is unreadable. The project tree is a bounded preview grouping (workspace/cwd →
//! project with `previewSessions`, no disk repo discovery or declared projects.db metadata).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hermes_sqlite::{DashboardListQuery, dashboard_list_sessions};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::redact::redact_bounded_line;
use super::{json_error, scope};

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 500;
const DEFAULT_OFFSET_CAP: usize = 1_000_000;
const MAX_PROJECT_PREVIEWS: usize = 20;
const MAX_TREE_SESSIONS: usize = 2_000;
const MAX_SCOPED_IDS: usize = 5_000;

fn parse_bool_param(raw: Option<&String>) -> bool {
    raw.map(String::as_str).map(str::trim).is_some_and(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn parse_bounded(
    query: &HashMap<String, String>,
    key: &str,
    default: usize,
    max: usize,
    minimum: usize,
) -> Result<usize, Response> {
    let Some(raw) = query.get(key) else {
        return Ok(default);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(default);
    }
    let value: i64 = trimmed.parse().map_err(|_| {
        json_error(
            StatusCode::BAD_REQUEST,
            format!("{key} must be an integer between {minimum} and {max}"),
        )
    })?;
    if value < minimum as i64 || value > max as i64 {
        return Err(json_error(
            StatusCode::BAD_REQUEST,
            format!("{key} must be between {minimum} and {max}"),
        ));
    }
    Ok(value as usize)
}

fn csv_param(query: &HashMap<String, String>, key: &str) -> Vec<String> {
    query
        .get(key)
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn resolve_targets(
    state: &GatewayState,
    query: &HashMap<String, String>,
) -> Result<Vec<(String, PathBuf)>, Response> {
    let requested = query
        .get("profile")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    match requested.as_deref() {
        None | Some("all") => Ok(scope::profile_homes(state)),
        Some(raw) => {
            let resolved = scope::resolve_requested(state, Some(raw), true)
                .map_err(|error| json_error(error.status(), error.detail()))?;
            Ok(vec![(
                resolved.name,
                resolved.root.canonicalize().unwrap_or(resolved.root),
            )])
        }
    }
}

/// `GET /api/profiles/sessions`.
pub(super) async fn profiles_sessions(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let limit = match parse_bounded(&query, "limit", DEFAULT_LIMIT, MAX_LIMIT, 0) {
        Ok(limit) => limit,
        Err(response) => return response,
    };
    let offset = match parse_bounded(&query, "offset", 0, DEFAULT_OFFSET_CAP, 0) {
        Ok(offset) => offset,
        Err(response) => return response,
    };
    let min_messages = match parse_bounded(&query, "min_messages", 0, 1_000_000, 0) {
        Ok(value) => value as i64,
        Err(response) => return response,
    };
    let archived = query
        .get("archived")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "exclude".to_owned());
    if !matches!(archived.as_str(), "exclude" | "only" | "include") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "archived must be one of: exclude, only, include",
        );
    }
    let order = query
        .get("order")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "recent".to_owned());
    if !matches!(order.as_str(), "created" | "recent") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "order must be one of: created, recent",
        );
    }
    let full = parse_bool_param(query.get("full"));
    let source = query
        .get("source")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let sources = csv_param(&query, "sources");
    let exclude_sources = csv_param(&query, "exclude_sources");
    let targets = match resolve_targets(&state, &query) {
        Ok(targets) => targets,
        Err(response) => return response,
    };
    let per_profile = limit
        .saturating_add(offset)
        .min(MAX_LIMIT + DEFAULT_OFFSET_CAP);
    let list_query = DashboardListQuery {
        limit: per_profile,
        offset: 0,
        order_recent: order == "recent",
        archived: archived.clone(),
        source,
        sources,
        exclude_sources,
        cwd_prefix: None,
        title: None,
        pinned: None,
        include_children: false,
        include_subagents: false,
        include_hidden: false,
        min_messages,
        full,
    };
    let result = tokio::task::spawn_blocking(move || {
        let now = super::unix_now();
        let mut merged: Vec<Value> = Vec::new();
        let mut totals: BTreeMap<String, usize> = BTreeMap::new();
        let mut errors: Vec<Value> = Vec::new();
        let mut storage = Map::new();
        for (name, root) in &targets {
            match dashboard_list_sessions(root, &list_query, name) {
                Ok(page) => {
                    totals.insert(name.clone(), page.total);
                    for session in &page.sessions {
                        merged.push(session.to_json(name, now, full));
                    }
                }
                Err(error) => {
                    let message = redact_bounded_line(&error.to_string(), 300);
                    errors.push(json!({"profile": name, "error": message}));
                    storage.insert(name.clone(), json!("corrupt"));
                }
            }
        }
        let sort_key = if order == "recent" {
            "last_active"
        } else {
            "started_at"
        };
        merged.sort_by(|left, right| {
            let left_value = left
                .get(sort_key)
                .and_then(Value::as_f64)
                .unwrap_or_default();
            let right_value = right
                .get(sort_key)
                .and_then(Value::as_f64)
                .unwrap_or_default();
            right_value.total_cmp(&left_value)
        });
        let mut window: Vec<Value> = if archived == "only" {
            let archived_rows: Vec<Value> = merged
                .iter()
                .filter(|row| row.get("archived").and_then(Value::as_bool) == Some(true))
                .cloned()
                .collect();
            let mut window: Vec<Value> =
                archived_rows.into_iter().skip(offset).take(limit).collect();
            let seen: HashSet<String> = window
                .iter()
                .filter_map(|row| row.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect();
            for row in merged.iter() {
                if row.get("pinned").and_then(Value::as_bool) == Some(true)
                    && row.get("archived").and_then(Value::as_bool) != Some(true)
                {
                    let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
                    if !seen.contains(id) {
                        window.push(row.clone());
                        if window.len() >= limit.saturating_add(64) {
                            break;
                        }
                    }
                }
            }
            window
        } else {
            let mut window: Vec<Value> = merged.iter().skip(offset).take(limit).cloned().collect();
            let seen: HashSet<String> = window
                .iter()
                .filter_map(|row| row.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect();
            for row in merged.iter().skip(offset.saturating_add(limit)) {
                if row.get("pinned").and_then(Value::as_bool) == Some(true) {
                    let id = row.get("id").and_then(Value::as_str).unwrap_or_default();
                    if !seen.contains(id) {
                        window.push(row.clone());
                    }
                }
            }
            window
        };
        if window.len() > limit.saturating_add(64) {
            window.truncate(limit.saturating_add(64));
        }
        let total: usize = totals.values().sum();
        json!({
            "sessions": window,
            "total": total,
            "profile_totals": totals,
            "limit": limit,
            "offset": offset,
            "errors": errors,
            "storage": Value::Object(storage),
        })
    })
    .await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list profile sessions",
        ),
    }
}

fn path_merge_key(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    let normalized = trimmed.replace('\\', "/");
    if cfg!(windows) {
        normalized.to_ascii_lowercase()
    } else {
        normalized
    }
}

fn project_name(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("Home")
        .to_owned()
}

/// `GET /api/profiles/projects/tree`.
pub(super) async fn profiles_projects_tree(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let preview_limit = match parse_bounded(&query, "preview_limit", 3, MAX_PROJECT_PREVIEWS, 0) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let session_limit = match parse_bounded(&query, "session_limit", MAX_TREE_SESSIONS, 5_000, 1) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let targets = match resolve_targets(&state, &query) {
        Ok(targets) => targets,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || {
        let now = super::unix_now();
        let list_query = DashboardListQuery {
            limit: session_limit,
            offset: 0,
            order_recent: true,
            archived: "exclude".to_owned(),
            source: None,
            sources: Vec::new(),
            exclude_sources: vec!["cron".to_owned()],
            cwd_prefix: None,
            title: None,
            pinned: None,
            include_children: false,
            include_subagents: false,
            include_hidden: false,
            min_messages: 0,
            full: false,
        };
        struct ProjectBucket {
            path: Option<String>,
            merge_key: String,
            previews: Vec<Value>,
            session_count: usize,
            last_active: f64,
            total_tokens: u64,
            total_cost: f64,
        }
        let mut buckets: BTreeMap<String, ProjectBucket> = BTreeMap::new();
        let mut errors: Vec<Value> = Vec::new();
        let mut scoped_ids: Vec<String> = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();
        for (name, root) in &targets {
            match dashboard_list_sessions(root, &list_query, name) {
                Ok(page) => {
                    for session in &page.sessions {
                        let row = session.to_json(name, now, false);
                        let workspace = row
                            .get("workspace")
                            .and_then(Value::as_str)
                            .filter(|value| !value.trim().is_empty())
                            .or_else(|| {
                                row.get("cwd")
                                    .and_then(Value::as_str)
                                    .filter(|value| !value.trim().is_empty())
                            })
                            .map(str::to_owned);
                        let key = workspace
                            .as_deref()
                            .map(path_merge_key)
                            .unwrap_or_else(|| "__no_project__".to_owned());
                        let bucket = buckets.entry(key.clone()).or_insert_with(|| ProjectBucket {
                            path: workspace.clone(),
                            merge_key: key.clone(),
                            previews: Vec::new(),
                            session_count: 0,
                            last_active: 0.0,
                            total_tokens: 0,
                            total_cost: 0.0,
                        });
                        bucket.session_count += 1;
                        bucket.last_active = bucket.last_active.max(
                            row.get("last_active")
                                .and_then(Value::as_f64)
                                .unwrap_or(0.0),
                        );
                        let tokens = row.get("input_tokens").and_then(Value::as_u64).unwrap_or(0)
                            + row
                                .get("output_tokens")
                                .and_then(Value::as_u64)
                                .unwrap_or(0);
                        bucket.total_tokens = bucket.total_tokens.saturating_add(tokens);
                        bucket.total_cost += row
                            .get("estimated_cost_usd")
                            .and_then(Value::as_f64)
                            .unwrap_or(0.0);
                        let id = row
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned();
                        if scoped_ids.len() < MAX_SCOPED_IDS && seen_ids.insert(id) {
                            scoped_ids.push(
                                row.get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or_default()
                                    .to_owned(),
                            );
                        }
                        bucket.previews.push(row);
                    }
                }
                Err(error) => {
                    errors.push(json!({
                        "profile": name,
                        "error": redact_bounded_line(&error.to_string(), 300),
                    }));
                }
            }
        }
        let mut projects: Vec<Value> = buckets
            .into_values()
            .map(|mut bucket| {
                bucket.previews.sort_by(|left, right| {
                    let left_value = left
                        .get("last_active")
                        .and_then(Value::as_f64)
                        .unwrap_or_default();
                    let right_value = right
                        .get("last_active")
                        .and_then(Value::as_f64)
                        .unwrap_or_default();
                    right_value.total_cmp(&left_value)
                });
                bucket.previews.truncate(preview_limit);
                let path_value = bucket
                    .path
                    .clone()
                    .map(Value::String)
                    .unwrap_or(Value::Null);
                let name = bucket
                    .path
                    .as_deref()
                    .map(project_name)
                    .unwrap_or_else(|| "Home".to_owned());
                json!({
                    "id": format!("auto:{}", bucket.merge_key),
                    "path": path_value,
                    "name": name,
                    "isAuto": true,
                    "repos": [],
                    "previewSessions": bucket.previews,
                    "sessionCount": bucket.session_count,
                    "totalTokens": bucket.total_tokens,
                    "totalCostUsd": bucket.total_cost,
                    "lastActive": bucket.last_active,
                    "mergeKey": bucket.merge_key,
                })
            })
            .collect();
        projects.sort_by(|left, right| {
            let left_value = left
                .get("lastActive")
                .and_then(Value::as_f64)
                .unwrap_or_default();
            let right_value = right
                .get("lastActive")
                .and_then(Value::as_f64)
                .unwrap_or_default();
            right_value.total_cmp(&left_value)
        });
        json!({
            "projects": projects,
            "active_id": null,
            "scoped_session_ids": scoped_ids,
            "errors": errors,
        })
    })
    .await;
    match result {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to build profile project tree",
        ),
    }
}

/// Dashboard router fragment for profile session fan-out and project previews.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::get;
    axum::Router::new()
        .route("/api/profiles/sessions", get(profiles_sessions))
        .route("/api/profiles/projects/tree", get(profiles_projects_tree))
}
