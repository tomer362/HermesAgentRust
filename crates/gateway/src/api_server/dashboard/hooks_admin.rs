//! Dashboard shell-hook administration routes (`GET`/`POST`/`DELETE /api/ops/hooks`).
//!
//! Bounded port of the hooks half of `hermes_cli/web_routers/ops.py` over the shared
//! `hermes_tools::plugins::shell_hooks` parser, allowlist reader and executable probe:
//! lists configured `hooks:` entries with consent (`shell-hooks-allowlist.json`) and
//! executable status plus `valid_events`; creates a hook entry in `config.yaml` through the
//! comment-preserving editor and optionally records its consent entry; deletes a matching hook
//! and revokes every allowlist entry for that command. Spawning/running hooks is not part of
//! these routes.

use std::collections::HashMap;
use std::path::Path;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{json_error, read_config, scope, state_write_lock};
use hermes_config::document;
use hermes_tools::plugins::shell_hooks::{
    VALID_HOOKS, allowlist_path, find_approval, load_allowlist, parse_shell_hooks,
    script_is_executable, script_mtime,
};

fn valid_events() -> Vec<&'static str> {
    let mut events = VALID_HOOKS.to_vec();
    events.sort();
    events
}

fn config_value(raw: &str) -> Result<Value, String> {
    if raw.trim().is_empty() {
        Ok(json!({}))
    } else {
        document::parse_document(raw).map_err(|error| format!("{error:#}"))
    }
}

fn hooks_payload(root: &std::path::Path) -> Result<Value, String> {
    let raw = read_config(root).map_err(|error| format!("{error:#}"))?;
    let config = config_value(&raw)?;
    let hooks = parse_shell_hooks(&config, |_| {});
    let approvals = load_allowlist(root);
    let rows: Vec<Value> = hooks
        .iter()
        .map(|spec| {
            let entry = find_approval(&approvals, &spec.event, &spec.command);
            json!({
                "event": spec.event,
                "matcher": spec.matcher,
                "command": spec.command,
                "timeout": spec.timeout,
                "allowed": entry.is_some(),
                "approved_at": entry.and_then(|entry| entry.get("approved_at")).cloned().unwrap_or(Value::Null),
                "executable": script_is_executable(&spec.command),
            })
        })
        .collect();
    Ok(json!({"hooks": rows, "valid_events": valid_events()}))
}

fn write_allowlist(root: &Path, approvals: &[Value]) -> Result<(), String> {
    hermes_tools::profile_store::write_private_json(
        &allowlist_path(root),
        &json!({"approvals": approvals}),
    )
    .map_err(|error| format!("{error:#}"))
}

fn utc_now_iso() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
}

fn parse_object(body: &[u8]) -> Result<Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Ok(object),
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

/// `GET /api/ops/hooks?profile=`.
pub(super) async fn list_hooks(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || hooks_payload(&root)).await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list shell hooks",
        ),
    }
}

/// `POST /api/ops/hooks?profile=`.
pub(super) async fn create_hook(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let payload = match parse_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let event = payload
        .get("event")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let command = payload
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if event.is_empty() || command.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "event and command are required");
    }
    if !VALID_HOOKS.contains(&event.as_str()) {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "Unknown event '{event}'. Valid: {}",
                valid_events().join(", ")
            ),
        );
    }
    let matcher = match payload.get("matcher") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "matcher must be a string"),
    };
    let timeout = match payload.get("timeout") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => match number.as_i64() {
            Some(value) => Some(value),
            None => return json_error(StatusCode::BAD_REQUEST, "timeout must be an integer"),
        },
        Some(Value::String(text)) => match text.trim().parse::<i64>() {
            Ok(value) => Some(value),
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "timeout must be an integer"),
        },
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "timeout must be an integer"),
    };
    let approve = match payload.get("approve") {
        None => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "approve must be a boolean"),
    };
    let root = scope.root;
    let event_for_write = event.clone();
    let command_for_write = command.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let _guard = state_write_lock();
        let raw = read_config(&root).map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read config: {error:#}"),
            )
        })?;
        let config = config_value(&raw).map_err(|error| (StatusCode::BAD_REQUEST, error))?;
        let mut entries = document::get_path(&config, &format!("hooks.{event_for_write}"))
            .ok()
            .flatten()
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut entry = Map::new();
        entry.insert(
            "command".to_owned(),
            Value::String(command_for_write.clone()),
        );
        if let Some(matcher) = matcher {
            entry.insert("matcher".to_owned(), Value::String(matcher));
        }
        if let Some(timeout) = timeout {
            entry.insert("timeout".to_owned(), json!(timeout));
        }
        entries.push(Value::Object(entry));
        let updated = document::set_text(
            &raw,
            &format!("hooks.{event_for_write}"),
            &Value::Array(entries),
            false,
        )
        .map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                format!("Failed to update hooks: {error:#}"),
            )
        })?;
        hermes_tools::profile_store::write_config(&root, &updated).map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to save config: {error:#}"),
            )
        })?;
        let approved = if approve {
            let mut approvals = load_allowlist(&root);
            approvals.retain(|item| {
                !(item.get("event").and_then(Value::as_str) == Some(event_for_write.as_str())
                    && item.get("command").and_then(Value::as_str)
                        == Some(command_for_write.as_str()))
            });
            approvals.push(json!({
                "event": event_for_write.clone(),
                "command": command_for_write.clone(),
                "approved_at": utc_now_iso(),
                "script_mtime_at_approval": script_mtime(&command_for_write),
            }));
            write_allowlist(&root, &approvals).is_ok()
        } else {
            false
        };
        Ok(json!({
            "ok": true,
            "event": event_for_write,
            "command": command_for_write,
            "approved": approved,
        }))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create shell hook",
        ),
    }
}

/// `DELETE /api/ops/hooks?profile=` with JSON body `{event, command}`.
pub(super) async fn delete_hook(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let scope = match scope::resolve_query(&state, &query, true) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let payload = match parse_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let event = payload
        .get("event")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    let command = payload
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if event.is_empty() || command.is_empty() {
        return json_error(StatusCode::BAD_REQUEST, "event and command are required");
    }
    let root = scope.root;
    let event_for_write = event.clone();
    let command_for_write = command.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let _guard = state_write_lock();
        let raw = read_config(&root).map_err(|error| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Failed to read config: {error:#}"),
            )
        })?;
        let config = config_value(&raw).map_err(|error| (StatusCode::BAD_REQUEST, error))?;
        let key = format!("hooks.{event_for_write}");
        let entries = document::get_path(&config, &key)
            .ok()
            .flatten()
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let filtered: Vec<Value> = entries
            .iter()
            .filter(|entry| {
                !(entry
                    .get("command")
                    .and_then(Value::as_str)
                    .is_some_and(|existing| existing == command_for_write))
            })
            .cloned()
            .collect();
        let removed = filtered.len() < entries.len();
        if removed {
            let mut updated = if filtered.is_empty() {
                document::unset_text(&raw, &key)
                    .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?
                    .unwrap_or_else(|| raw.clone())
            } else {
                document::set_text(&raw, &key, &Value::Array(filtered), false)
                    .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?
            };
            if let Ok(parsed) = document::parse_document(&updated)
                && document::get_path(&parsed, "hooks")
                    .ok()
                    .flatten()
                    .and_then(Value::as_object)
                    .is_some_and(Map::is_empty)
            {
                updated = document::unset_text(&updated, "hooks")
                    .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?
                    .unwrap_or(updated);
            }
            hermes_tools::profile_store::write_config(&root, &updated).map_err(|error| {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Failed to save config: {error:#}"),
                )
            })?;
        }
        // Revoke consent for the command across every event, even if the config entry was gone.
        let approvals = load_allowlist(&root);
        let revoked: Vec<Value> = approvals
            .iter()
            .filter(|entry| {
                entry.get("command").and_then(Value::as_str) != Some(command_for_write.as_str())
            })
            .cloned()
            .collect();
        if revoked.len() != approvals.len() {
            let _ = write_allowlist(&root, &revoked);
        }
        if !removed {
            return Err((StatusCode::NOT_FOUND, "No matching hook found".to_owned()));
        }
        Ok(json!({"ok": true}))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to delete shell hook",
        ),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::extract::DefaultBodyLimit;
    use axum::routing::get;
    axum::Router::new().route(
        "/api/ops/hooks",
        get(list_hooks)
            .post(create_hook)
            .layer(DefaultBodyLimit::max(256 * 1024))
            .delete(delete_hook),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_parses_and_reports_executable_allowlist_status() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let script = root.join("hook.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let command = script.display().to_string().replace('\\', "/");
        std::fs::write(
            root.join("config.yaml"),
            format!("hooks:\n  pre_tool_call:\n    - command: {}\n      matcher: terminal\n      timeout: 5\n", command.replace('\\', "\\\\")),
        )
        .unwrap();
        write_allowlist(
            root,
            &[json!({"event": "pre_tool_call", "command": command, "approved_at": "2026-01-01T00:00:00Z"})],
        )
        .unwrap();
        let payload = hooks_payload(root).unwrap();
        let hooks = payload["hooks"].as_array().unwrap();
        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0]["event"], json!("pre_tool_call"));
        assert_eq!(hooks[0]["matcher"], json!("terminal"));
        assert_eq!(hooks[0]["timeout"], json!(5));
        assert_eq!(hooks[0]["allowed"], json!(true));
        assert_eq!(hooks[0]["executable"], json!(true));
        assert!(
            payload["valid_events"]
                .as_array()
                .unwrap()
                .iter()
                .any(|event| event == "pre_tool_call")
        );
    }
}
