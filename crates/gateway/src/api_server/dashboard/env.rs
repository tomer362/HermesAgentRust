//! Dashboard profile environment routes.
//!
//! Bounded port of the `/api/env` endpoints in upstream `hermes_cli/web_routers/config_env.py`:
//!
//! * `GET /api/env` — redacted catalog + custom profile `.env` rows;
//! * `PUT /api/env` — validated, denylisted, atomic profile `.env` assignment;
//! * `DELETE /api/env` — remove one profile `.env` key;
//! * `POST /api/env/reveal` — rate-limited, audited read of one profile `.env` value.
//!
//! Reveals never consult the process environment and redacted previews can never be written back.
//! Env writes rotate/delete matching `config.yaml` literal credential mirrors and delete prunes
//! env-seeded `auth.json` `credential_pool` entries while preserving other credential sources.

use std::time::{Duration, Instant};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Extension, State};
use axum::http::StatusCode;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{
    ClientAddr, audit, is_redacted_credential_preview, json_error, query_value, state_write_lock,
};
use hermes_config::env_file;
use hermes_config::{document, profile_config};

const REVEAL_MAX_PER_WINDOW: usize = 5;
const REVEAL_WINDOW: Duration = Duration::from_secs(30);
const REVEAL_BUCKET_CAP: usize = 64;

/// `GET /api/env`.
pub(super) async fn get_env(State(state): State<GatewayState>) -> Json<Value> {
    let profile_env = hermes_config::credentials::ProfileEnv::load(&state.profile_root);
    let catalog = hermes_config::document::optional_env();
    let mut result = Map::new();
    if let Some(entries) = catalog.as_object() {
        for (name, info) in entries {
            let value = profile_env.resolve(name, |variable| std::env::var(variable).ok());
            let is_set = value.as_deref().is_some_and(|value| !value.is_empty());
            result.insert(
                name.clone(),
                json!({
                    "is_set": is_set,
                    "redacted_value": is_set.then_some("«redacted-secret»"),
                    "description": info.get("description").and_then(Value::as_str).unwrap_or(""),
                    "url": info.get("url").cloned().unwrap_or(Value::Null),
                    "category": info.get("category").and_then(Value::as_str).unwrap_or(""),
                    "is_password": info.get("password").and_then(Value::as_bool).unwrap_or(false),
                    "tools": info.get("tools").cloned().unwrap_or_else(|| json!([])),
                    "advanced": info.get("advanced").and_then(Value::as_bool).unwrap_or(false),
                    "channel_managed": false,
                    "provider": "",
                    "provider_label": "",
                    "provider_profiles": [],
                    "provider_primary": false,
                    "custom": false,
                }),
            );
        }
    }
    if let Ok(text) = std::fs::read_to_string(state.profile_root.join(".env"))
        && text.len() <= 1024 * 1024
    {
        for (name, value) in hermes_config::credentials::parse_env_map(&text) {
            if result.contains_key(&name) {
                continue;
            }
            let is_set = !value.is_empty();
            result.insert(
                name,
                json!({
                    "is_set": is_set,
                    "redacted_value": is_set.then_some("«redacted-secret»"),
                    "description": "",
                    "url": null,
                    "category": "custom",
                    "is_password": true,
                    "tools": [],
                    "advanced": false,
                    "channel_managed": false,
                    "provider": "",
                    "provider_label": "",
                    "provider_profiles": [],
                    "provider_primary": false,
                    "custom": true,
                }),
            );
        }
    }
    Json(Value::Object(result))
}

fn parse_env_body(body: &[u8]) -> Option<(String, Option<String>)> {
    let Ok(Value::Object(object)) = serde_json::from_slice::<Value>(body) else {
        return None;
    };
    let key = object
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())?
        .to_owned();
    let value = object
        .get("value")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some((key, value))
}

fn validate_write_key(key: &str) -> Result<String, Response> {
    let normalized = key.trim().to_ascii_uppercase();
    if normalized.is_empty() {
        return Err(json_error(StatusCode::BAD_REQUEST, "key is required"));
    }
    if let Err(error) = env_file::validate_env_key(&normalized) {
        return Err(json_error(StatusCode::BAD_REQUEST, error.to_string()));
    }
    if let Err(error) = env_file::refuse_managed_env_key(&normalized, "set") {
        return Err(json_error(StatusCode::BAD_REQUEST, error.to_string()));
    }
    Ok(normalized)
}

fn escape_config_segment(segment: &str) -> String {
    segment.replace('.', "\\.")
}

fn mirror_candidate_paths(raw: &Value) -> Vec<(String, String)> {
    let mut paths = Vec::new();
    let mut add_fields = |prefix: &str, value: Option<&Value>, fields: &[&str]| {
        let Some(object) = value.and_then(Value::as_object) else {
            return;
        };
        for field in fields {
            if let Some(current) = object.get(*field).and_then(Value::as_str)
                && !current.is_empty()
            {
                let path = if prefix.is_empty() {
                    (*field).to_owned()
                } else {
                    format!("{prefix}.{}", escape_config_segment(field))
                };
                paths.push((path, current.to_owned()));
            }
        }
    };
    let root = raw.as_object();
    add_fields(
        "model",
        root.and_then(|map| map.get("model")),
        &["api_key", "api"],
    );
    if let Some(tasks) = root
        .and_then(|map| map.get("auxiliary"))
        .and_then(Value::as_object)
    {
        for (task, slot) in tasks {
            add_fields(
                &format!("auxiliary.{}", escape_config_segment(task)),
                Some(slot),
                &["api_key", "api"],
            );
        }
    }
    match root.and_then(|map| map.get("custom_providers")) {
        Some(Value::Object(entries)) => {
            for (name, entry) in entries {
                add_fields(
                    &format!("custom_providers.{}", escape_config_segment(name)),
                    Some(entry),
                    &["api_key", "api"],
                );
            }
        }
        Some(Value::Array(entries)) => {
            for (index, entry) in entries.iter().enumerate() {
                add_fields(
                    &format!("custom_providers.{index}"),
                    Some(entry),
                    &["api_key", "api"],
                );
            }
        }
        _ => {}
    }
    if let Some(providers) = root
        .and_then(|map| map.get("providers"))
        .and_then(Value::as_object)
    {
        for (provider_id, entry) in providers {
            add_fields(
                &format!("providers.{}", escape_config_segment(provider_id)),
                Some(entry),
                &["api_key"],
            );
        }
    }
    paths
}

/// Reconcile `config.yaml` literal credential mirrors holding `old_value`: rotate them to
/// `new_value` or remove the field. Value-matched and comment-preserving; malformed configs are
/// left untouched (the `.env` write still succeeds).
fn scrub_config_mirrors(
    root: &std::path::Path,
    old_value: &str,
    new_value: Option<&str>,
) -> Result<Vec<String>, String> {
    if old_value.is_empty() {
        return Ok(Vec::new());
    }
    let Ok(raw) = profile_config::read_config(root) else {
        return Ok(Vec::new());
    };
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let Ok(parsed) = document::parse_document(&raw) else {
        return Ok(Vec::new());
    };
    let mut updated = raw.clone();
    let mut touched = Vec::new();
    for (path, value) in mirror_candidate_paths(&parsed) {
        if value != old_value {
            continue;
        }
        let next: Result<String, String> = match new_value {
            Some(replacement) => document::set_text(
                &updated,
                &path,
                &Value::String(replacement.to_owned()),
                false,
            )
            .map_err(|error| error.to_string()),
            None => document::unset_text(&updated, &path)
                .map(|next| next.unwrap_or_else(|| updated.clone()))
                .map_err(|error| error.to_string()),
        };
        match next {
            Ok(next) => {
                updated = next;
                touched.push(path);
            }
            Err(_) => continue,
        }
    }
    if !touched.is_empty() && updated != raw {
        profile_config::write_config_text(root, &updated).map_err(|error| format!("{error:#}"))?;
    }
    Ok(touched)
}

/// Remove env-seeded `credential_pool` entries (`source == "env:<KEY>"`) from `auth.json`.
fn prune_auth_pool_env(root: &std::path::Path, key: &str) -> Vec<String> {
    let path = root.join("auth.json");
    let Ok(metadata) = std::fs::symlink_metadata(&path) else {
        return Vec::new();
    };
    if !metadata.file_type().is_file() || metadata.len() > 4 * 1024 * 1024 {
        return Vec::new();
    }
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(mut store) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    let source = format!("env:{key}");
    let mut pruned = Vec::new();
    let Some(pool) = store
        .as_object_mut()
        .and_then(|object| object.get_mut("credential_pool"))
        .and_then(Value::as_object_mut)
    else {
        return Vec::new();
    };
    let providers: Vec<String> = pool.keys().cloned().collect();
    for provider in providers {
        let Some(entries) = pool.get(&provider).and_then(Value::as_array) else {
            continue;
        };
        let kept: Vec<Value> = entries
            .iter()
            .filter(|entry| {
                entry
                    .as_object()
                    .and_then(|object| object.get("source"))
                    .and_then(Value::as_str)
                    != Some(source.as_str())
            })
            .cloned()
            .collect();
        if kept.len() == entries.len() {
            continue;
        }
        pruned.push(provider.clone());
        if kept.is_empty() {
            pool.remove(&provider);
        } else {
            pool.insert(provider, Value::Array(kept));
        }
    }
    if !pruned.is_empty() {
        pruned.sort();
        let _ = hermes_tools::profile_store::write_private_json(&path, &store);
    }
    pruned
}

/// `PUT /api/env`.
pub(super) async fn put_env(State(state): State<GatewayState>, body: Bytes) -> Response {
    let Some((raw_key, Some(value))) = parse_env_body(&body) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include string 'key' and 'value' fields",
        );
    };
    let key = match validate_write_key(&raw_key) {
        Ok(key) => key,
        Err(response) => return response,
    };
    if is_redacted_credential_preview(&value) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Refusing to save a redacted credential preview; re-enter the full secret to replace it.",
        );
    }
    if value.contains('\0') {
        return json_error(StatusCode::BAD_REQUEST, "value must not contain NUL bytes");
    }
    let root = state.profile_root.clone();
    let key_for_write = key.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Vec<String>, String> {
        let _guard = state_write_lock();
        let previous = env_file::profile_env_value(&root, &key_for_write)
            .map_err(|error| format!("{error:#}"))?
            .unwrap_or_default();
        env_file::set_env_value(&root, &key_for_write, &value)
            .map_err(|error| format!("{error:#}"))?;
        if !previous.is_empty() && previous != value {
            scrub_config_mirrors(&root, &previous, Some(&value))
        } else {
            Ok(Vec::new())
        }
    })
    .await;
    match result {
        Ok(Ok(config_updates)) => Json(json!({
            "ok": true,
            "key": key,
            "config_updates": config_updates,
        }))
        .into_response(),
        Ok(Err(message)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to save environment variable: {message}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save environment variable",
        ),
    }
}

/// `DELETE /api/env` (JSON body `{key}` or `?key=`).
pub(super) async fn delete_env(
    State(state): State<GatewayState>,
    uri: Uri,
    body: Bytes,
) -> Response {
    let key = if body.is_empty() {
        query_value(uri.query(), "key")
    } else {
        match parse_env_body(&body) {
            Some((key, _)) => Some(key),
            None => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    "Request body must include a string 'key' field",
                );
            }
        }
    };
    let Some(raw_key) = key.filter(|key| !key.trim().is_empty()) else {
        return json_error(StatusCode::BAD_REQUEST, "key is required");
    };
    let key = match validate_write_key(&raw_key) {
        Ok(key) => key,
        Err(response) => return response,
    };
    let root = state.profile_root.clone();
    let key_for_remove = key.clone();
    let result = tokio::task::spawn_blocking(
        move || -> Result<(bool, Vec<String>, Vec<String>), String> {
            let _guard = state_write_lock();
            let previous = env_file::profile_env_value(&root, &key_for_remove)
                .map_err(|error| format!("{error:#}"))?
                .unwrap_or_default();
            let removed = env_file::remove_env_value(&root, &key_for_remove)
                .map_err(|error| format!("{error:#}"))?;
            if !removed {
                return Ok((false, Vec::new(), Vec::new()));
            }
            let scrubbed = scrub_config_mirrors(&root, &previous, None)?;
            let pruned = prune_auth_pool_env(&root, &key_for_remove);
            Ok((true, scrubbed, pruned))
        },
    )
    .await;
    match result {
        Ok(Ok((true, scrubbed, pruned))) => Json(json!({
            "ok": true,
            "key": key,
            "removed": true,
            "found": true,
            "config_scrubbed": scrubbed,
            "pool_pruned": pruned,
            "providers": pruned,
        }))
        .into_response(),
        Ok(Ok((false, _, _))) => {
            json_error(StatusCode::NOT_FOUND, format!("{key} not found in .env"))
        }
        Ok(Err(message)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to remove environment variable: {message}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to remove environment variable",
        ),
    }
}

fn reveal_rate_limited(state: &GatewayState) -> bool {
    let mut attempts = state
        .dashboard
        .reveal_attempts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = Instant::now();
    while attempts
        .front()
        .is_some_and(|attempt| now.duration_since(*attempt) > REVEAL_WINDOW)
    {
        attempts.pop_front();
    }
    while attempts.len() >= REVEAL_BUCKET_CAP {
        attempts.pop_front();
    }
    if attempts.len() >= REVEAL_MAX_PER_WINDOW {
        return true;
    }
    attempts.push_back(now);
    false
}

/// `POST /api/env/reveal`: returns one real value from the profile's own `.env`.
pub(super) async fn reveal_env(
    State(state): State<GatewayState>,
    Extension(client): Extension<ClientAddr>,
    body: Bytes,
) -> Response {
    let Some((key, _)) = parse_env_body(&body) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a string 'key' field",
        );
    };
    if reveal_rate_limited(&state) {
        audit::log(
            &state.profile_root,
            "env_reveal",
            &[
                ("key", json!(key)),
                ("ip", json!(client.0)),
                ("result", json!("rate_limited")),
            ],
        );
        return json_error(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many reveal requests. Try again shortly.",
        );
    }
    let root = state.profile_root.clone();
    let key_for_read = key.clone();
    let result =
        tokio::task::spawn_blocking(move || env_file::profile_env_value(&root, &key_for_read))
            .await;
    match result {
        Ok(Ok(Some(value))) => {
            audit::log(
                &state.profile_root,
                "env_reveal",
                &[
                    ("key", json!(key)),
                    ("ip", json!(client.0)),
                    ("result", json!("success")),
                ],
            );
            Json(json!({"key": key, "value": value})).into_response()
        }
        Ok(Ok(None)) => {
            audit::log(
                &state.profile_root,
                "env_reveal",
                &[
                    ("key", json!(key)),
                    ("ip", json!(client.0)),
                    ("result", json!("not_found")),
                ],
            );
            json_error(StatusCode::NOT_FOUND, format!("{key} not found in .env"))
        }
        Ok(Err(error)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read environment variable: {error:#}"),
        ),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read environment variable",
        ),
    }
}
