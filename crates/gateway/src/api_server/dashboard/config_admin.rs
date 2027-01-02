//! Authenticated dashboard config write route.
//!
//! Bounded port of upstream `PUT /api/config` (`hermes_cli/web_routers/config_env.py`): accepts a
//! schema-shaped partial config object, validates known leaf types and credential-shaped writes,
//! applies each changed leaf through the comment-preserving `document::set_text` editor and
//! atomically replaces `config.yaml` once. Omitted keys are preserved (deep-merge semantics).
//! `dry_run` validates and reports the changed keys without touching disk. `GET/PUT
//! /api/config/raw` expose and replace the full raw YAML document (mapping validation, managed-key
//! refusal, atomic write).

use std::collections::{BTreeSet, HashMap};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{
    is_env_placeholder, is_redacted_credential_preview, is_secret_config_key, json_error,
    query_bool, read_config, scope, state_write_lock,
};
use hermes_config::document;

const MAX_CONFIG_BODY_BYTES: usize = 1024 * 1024;
const MAX_KEY_LENGTH: usize = 128;
const MAX_MODEL_NAME_CHARS: usize = 512;

type ApiResult = Result<Value, (StatusCode, String)>;

fn bad_request(message: impl Into<String>) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, message.into())
}

fn internal(message: impl Into<String>) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, message.into())
}

fn is_redacted_preview(value: &Value) -> bool {
    value.as_str().is_some_and(is_redacted_credential_preview)
}

fn validate_segment(segment: &str) -> Result<(), (StatusCode, String)> {
    if segment.is_empty()
        || segment.len() > MAX_KEY_LENGTH
        || segment.chars().any(char::is_control)
        || segment.contains('\\')
    {
        return Err(bad_request(format!(
            "Invalid config key segment {segment:?}"
        )));
    }
    Ok(())
}

fn escape_segment(segment: &str) -> String {
    segment.replace('.', "\\.")
}

fn expected_type_matches(expected: &Value, value: &Value) -> bool {
    if value.is_null() {
        return true;
    }
    match expected {
        Value::Bool(_) => value.is_boolean(),
        Value::Number(_) => value.is_number(),
        Value::String(_) => value.is_string(),
        Value::Array(_) => value.is_array(),
        Value::Object(_) => value.is_object(),
        Value::Null => true,
    }
}

fn validate_leaf(path: &str, value: &Value) -> Result<(), (StatusCode, String)> {
    if hermes_config::managed::is_key_managed(path) {
        return Err(bad_request(format!(
            "Cannot update '{path}': it is managed by your administrator ({}).",
            hermes_config::managed::managed_source("config.yaml")
        )));
    }
    if is_redacted_preview(value) {
        return Err(bad_request(format!(
            "Refusing to write redacted credential preview to {path}; re-enter the full value."
        )));
    }
    if is_secret_config_key(path)
        && !is_env_placeholder(value)
        && !value.is_null()
        && value.as_str().is_none_or(|text| !text.trim().is_empty())
    {
        return Err(bad_request(format!(
            "Refusing to write a literal credential to {path}; store secrets in the profile .env (or use a ${{VAR}} reference)."
        )));
    }
    if let Some(expected) = document::defaults()
        .as_object()
        .and_then(|_| document::get_path(document::defaults(), path).ok())
        .flatten()
        && !expected_type_matches(expected, value)
    {
        return Err(bad_request(format!(
            "Invalid value type for {path}: expected {}",
            config_type_name(expected)
        )));
    }
    Ok(())
}

fn config_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "any value",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "list",
        Value::Object(_) => "mapping",
    }
}

fn collect_edits(
    prefix: &str,
    map: &Map<String, Value>,
    edits: &mut Vec<(String, Value)>,
) -> Result<(), (StatusCode, String)> {
    for (key, value) in map {
        validate_segment(key)?;
        let field = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{}", escape_segment(key))
        };
        match value {
            Value::Object(child) if !child.is_empty() => {
                collect_edits(&field, child, edits)?;
            }
            Value::Object(_) => {}
            leaf => {
                validate_leaf(&field, leaf)?;
                edits.push((field, leaf.clone()));
            }
        }
    }
    Ok(())
}

fn model_object_or_scalar(raw: &str) -> (Option<Value>, String) {
    let parsed = document::parse_document(raw).unwrap_or_else(|_| json!({}));
    let model = parsed.get("model").cloned();
    let default = match &model {
        Some(Value::String(name)) => name.clone(),
        Some(Value::Object(object)) => object
            .get("default")
            .or_else(|| object.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    };
    (model, default)
}

fn ensure_model_mapping(
    updated: &mut String,
    disk_model: &Option<Value>,
    default: &str,
) -> Result<(), (StatusCode, String)> {
    match disk_model {
        Some(Value::Object(_)) => Ok(()),
        Some(Value::String(existing)) => {
            let mut mapping = Map::new();
            mapping.insert("default".to_owned(), Value::String(existing.clone()));
            *updated = document::set_text(updated, "model", &Value::Object(mapping), true)
                .map_err(|error| {
                    bad_request(format!("Failed to update model section: {error:#}"))
                })?;
            Ok(())
        }
        Some(Value::Null) | None => {
            let mut mapping = Map::new();
            mapping.insert("default".to_owned(), Value::String(default.to_owned()));
            *updated = document::set_text(updated, "model", &Value::Object(mapping), true)
                .map_err(|error| {
                    bad_request(format!("Failed to update model section: {error:#}"))
                })?;
            Ok(())
        }
        Some(_) => Err(bad_request("model section must be a string or mapping")),
    }
}

fn apply_config_update(
    raw: &str,
    mut incoming: Map<String, Value>,
) -> Result<(String, Vec<String>), (StatusCode, String)> {
    let mut edits: Vec<(String, Value)> = Vec::new();
    let mut updated = raw.to_owned();
    let (disk_model, disk_default) = model_object_or_scalar(raw);
    let mut model_is_object = matches!(disk_model, Some(Value::Object(_)));
    let mut promoted = false;

    enum ModelInput {
        String(String),
        Mapping(Map<String, Value>),
        Null,
    }

    let incoming_model = match incoming.remove("model") {
        None => None,
        Some(Value::String(name)) => {
            let name = name.trim().to_owned();
            if name.chars().count() > MAX_MODEL_NAME_CHARS {
                return Err(bad_request("model name is too long"));
            }
            Some(ModelInput::String(name))
        }
        Some(Value::Object(object)) => Some(ModelInput::Mapping(object)),
        Some(Value::Null) => Some(ModelInput::Null),
        Some(_) => return Err(bad_request("model must be a string or mapping")),
    };

    let incoming_context = match incoming.remove("model_context_length") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => Some(
            number
                .as_i64()
                .filter(|length| *length >= 0)
                .ok_or_else(|| {
                    bad_request("model_context_length must be a non-negative integer")
                })?,
        ),
        Some(_) => {
            return Err(bad_request(
                "model_context_length must be a non-negative integer",
            ));
        }
    };

    // `model` is normalized to a string by GET /api/config; a string write updates only the
    // default model while preserving provider/base_url/context_length on disk.
    if let Some(model) = incoming_model {
        match model {
            ModelInput::Null => {}
            ModelInput::String(name) => {
                if model_is_object {
                    validate_leaf("model.default", &Value::String(name.clone()))?;
                    edits.push(("model.default".to_owned(), Value::String(name)));
                } else if incoming_context.is_some() {
                    ensure_model_mapping(&mut updated, &disk_model, &name)?;
                    model_is_object = true;
                    promoted = true;
                } else {
                    edits.push(("model".to_owned(), Value::String(name)));
                }
            }
            ModelInput::Mapping(object) => {
                if !model_is_object {
                    ensure_model_mapping(&mut updated, &disk_model, &disk_default)?;
                    model_is_object = true;
                    promoted = true;
                }
                collect_edits("model", &object, &mut edits)?;
            }
        }
    }

    if let Some(length) = incoming_context {
        if length > 0 {
            if !model_is_object {
                ensure_model_mapping(&mut updated, &disk_model, &disk_default)?;
                promoted = true;
            }
            validate_leaf("model.context_length", &Value::from(length))?;
            edits.push(("model.context_length".to_owned(), Value::from(length)));
        } else if model_is_object
            && let Some(next) =
                document::unset_text(&updated, "model.context_length").map_err(|error| {
                    bad_request(format!("Failed to update model context length: {error:#}"))
                })?
        {
            updated = next;
            promoted = true;
        }
    }

    collect_edits("", &incoming, &mut edits)?;

    let mut changed = BTreeSet::new();
    if promoted {
        changed.insert("model".to_owned());
    }
    for (path, value) in &edits {
        if document::get_path(
            &document::parse_document(&updated).unwrap_or_else(|_| json!({})),
            path,
        )
        .ok()
        .flatten()
            == Some(value)
        {
            continue;
        }
        updated = document::set_text(&updated, path, value, false)
            .map_err(|error| bad_request(format!("Failed to update {path}: {error:#}")))?;
        changed.insert(path.clone());
    }
    if updated == raw {
        changed.clear();
    }
    Ok((updated, changed.into_iter().collect()))
}

/// `PUT /api/config`.
pub(super) async fn put_config(
    State(state): State<GatewayState>,
    uri: Uri,
    body: Bytes,
) -> Response {
    if body.len() > MAX_CONFIG_BODY_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Config update body is too large",
        );
    }
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(Value::Object(incoming)) = payload.get("config").cloned() else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a 'config' object",
        );
    };
    if let Some(key) = incoming.keys().find(|key| key.starts_with('_')) {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Internal config key '{key}' cannot be updated"),
        );
    }
    let dry_run = payload
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || query_bool(uri.query(), "dry_run", false)
        || query_bool(uri.query(), "simulate", false);
    let root = state.profile_root.clone();
    let result = tokio::task::spawn_blocking(move || -> ApiResult {
        let _guard = state_write_lock();
        let raw = read_config(&root)
            .map_err(|error| internal(format!("Failed to read config: {error:#}")))?;
        let (updated, changed) = apply_config_update(&raw, incoming)?;
        if dry_run {
            return Ok(json!({"ok": true, "dry_run": true, "changed": changed}));
        }
        if changed.is_empty() {
            return Ok(json!({"ok": true, "changed": []}));
        }
        hermes_tools::profile_store::write_config(&root, &updated)
            .map_err(|error| internal(format!("Failed to save config: {error:#}")))?;
        let _ = hermes_tools::mcp::reconcile_profile_cimd_document(&root);
        Ok(json!({"ok": true, "changed": changed}))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to save config"),
    }
}

/// `GET /api/config/raw` — raw `config.yaml` text plus its resolved profile path.
pub(super) async fn get_config_raw(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, String> {
        let path = root.join(hermes_config::profile_config::CONFIG_MARKER);
        let text = read_config(&root).map_err(|error| format!("{error:#}"))?;
        Ok(json!({"yaml": text, "path": path.display().to_string()}))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(detail)) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read config: {detail}"),
        ),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read config"),
    }
}

/// `PUT /api/config/raw` — full-document YAML replacement from the raw editor.
pub(super) async fn put_config_raw(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if body.len() > MAX_CONFIG_BODY_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Config update body is too large",
        );
    }
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let Some(yaml_text) = payload.get("yaml_text").and_then(Value::as_str) else {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Request body must include a string 'yaml_text' field",
        );
    };
    if yaml_text.len() > MAX_CONFIG_BODY_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Config update body is too large",
        );
    }
    let requested_profile = payload
        .get("profile")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| query.get("profile").cloned());
    let scope = match scope::resolve_requested(&state, requested_profile.as_deref(), true) {
        Ok(scope) => scope,
        Err(error) => return json_error(error.status(), error.detail()),
    };
    let parsed = match document::parse_document(yaml_text) {
        Ok(value) if value.is_object() => value,
        Ok(_) => {
            return json_error(StatusCode::BAD_REQUEST, "YAML must be a mapping");
        }
        Err(error) => {
            return json_error(StatusCode::BAD_REQUEST, format!("Invalid YAML: {error:#}"));
        }
    };
    let _ = parsed;
    let root = scope.root;
    let text = yaml_text.to_owned();
    let result = tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, String)> {
        let _guard = state_write_lock();
        // Full-document replacement: the editor owns the whole file; managed (administrator
        // pinned) leaves are refused rather than silently stripped or overwritten.
        let (_, stripped) = hermes_config::managed::strip_managed_text(&text)
            .map_err(|error| (StatusCode::BAD_REQUEST, format!("Invalid YAML: {error:#}")))?;
        if !stripped.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "Cannot update managed config key(s): {}",
                    stripped.join(", ")
                ),
            ));
        }
        hermes_config::profile_config::write_config_text(&root, &text).map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to save config: {error:#}"),
            )
        })?;
        let _ = hermes_tools::mcp::reconcile_profile_cimd_document(&root);
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true})).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(StatusCode::INTERNAL_SERVER_ERROR, "Failed to save config"),
    }
}
