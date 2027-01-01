//! Dashboard cron management routes (`/api/cron/jobs*`, delivery targets, blueprints).
//!
//! Bounded port of `hermes_cli/web_routers/cron.py` and `hermes_cli/web_server_cron.py` over the
//! existing profile cron store (`cronjob_manage::api_cron_*`): job CRUD, pause/resume, manual
//! queue trigger, bounded run-history reads (`cron_run_history`), delivery-target discovery from
//! the profile's gateway config/secrets, and the built-in automation blueprint catalog. Job
//! routes resolve an optional `?profile=` sibling profile (item routes also locate the owning
//! profile when the hint does not hold the job); `GET /api/cron/jobs` lists across all profiles
//! when `profile=all` (the upstream default), deduping ids with the `default` profile winning.
//! Remote scheduler-provider reconcile, live in-flight run cancellation, plugin blueprints and
//! forwarded Gateway fire execution remain explicit gaps recorded in `DASHBOARD_PARITY.md`.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::cron_blueprints::{self, BlueprintError};
use super::{json_error, scope};
use crate::settings::GatewaySettings;
use hermes_config::credentials::ProfileEnv;
use hermes_config::document;
use hermes_tools::cronjob_manage::{
    api_cron_create, api_cron_get, api_cron_list, api_cron_pause, api_cron_remove, api_cron_resume,
    api_cron_trigger, api_cron_update, scan_cron_prompt,
};

const MAX_NAME_CHARS: usize = 200;
const MAX_SCHEDULE_CHARS: usize = 500;
const DEFAULT_RUN_LIMIT: i64 = 20;
const MAX_RUN_LIMIT: i64 = 100;
const DASHBOARD_UPDATABLE_FIELDS: [&str; 27] = [
    "name",
    "prompt",
    "schedule",
    "deliver",
    "failure_deliver",
    "skills",
    "skill",
    "repeat",
    "enabled",
    "model",
    "provider",
    "base_url",
    "reasoning_effort",
    "pinned",
    "script",
    "monitor_script",
    "monitor_url",
    "interpreter",
    "context_from",
    "enabled_toolsets",
    "attach_to_session",
    "workdir",
    "no_agent",
    "timezone",
    "grace_minutes",
    "catch_up",
    "wrap_response",
];

const DELIVERY_PLATFORMS: [(&str, &str, &str); 25] = [
    ("matrix", "MATRIX_HOME_CHANNEL", "MATRIX_HOME_SERVER"),
    ("telegram", "TELEGRAM_HOME_CHANNEL", "TELEGRAM_BOT_TOKEN"),
    ("discord", "DISCORD_HOME_CHANNEL", "DISCORD_BOT_TOKEN"),
    ("slack", "SLACK_HOME_CHANNEL", "SLACK_BOT_TOKEN"),
    ("signal", "SIGNAL_HOME_CHANNEL", "SIGNAL_HTTP_URL"),
    ("mattermost", "MATTERMOST_HOME_CHANNEL", "MATTERMOST_TOKEN"),
    ("sms", "SMS_HOME_CHANNEL", "TWILIO_ACCOUNT_SID"),
    ("email", "EMAIL_HOME_CHANNEL", "EMAIL_ADDRESS"),
    ("dingtalk", "DINGTALK_HOME_CHANNEL", "DINGTALK_CLIENT_ID"),
    ("feishu", "FEISHU_HOME_CHANNEL", "FEISHU_APP_ID"),
    ("wecom", "WECOM_HOME_CHANNEL", "WECOM_CORP_ID"),
    ("weixin", "WEIXIN_HOME_CHANNEL", "WEIXIN_TOKEN"),
    (
        "bluebubbles",
        "BLUEBUBBLES_HOME_CHANNEL",
        "BLUEBUBBLES_SERVER_URL",
    ),
    ("qqbot", "QQBOT_HOME_CHANNEL", "QQBOT_APP_ID"),
    ("whatsapp", "WHATSAPP_HOME_CHANNEL", "WHATSAPP_TOKEN"),
    (
        "whatsapp_cloud",
        "WHATSAPP_CLOUD_HOME_CHANNEL",
        "WHATSAPP_CLOUD_ACCESS_TOKEN",
    ),
    ("teams", "TEAMS_HOME_CHANNEL", "TEAMS_APP_ID"),
    ("line", "LINE_HOME_CHANNEL", "LINE_CHANNEL_ACCESS_TOKEN"),
    ("simplex", "SIMPLEX_HOME_CHANNEL", "SIMPLEX_WS_URL"),
    (
        "bluebubbles",
        "BLUEBUBBLES_HOME_CHANNEL",
        "BLUEBUBBLES_SERVER_URL",
    ),
    ("buzz", "BUZZ_HOME_CHANNEL", "BUZZ_RELAY_URL"),
    ("photon", "PHOTON_HOME_CHANNEL", "PHOTON_PROJECT_ID"),
    ("raft", "RAFT_HOME_CHANNEL", "RAFT_PROFILE"),
    ("a2a", "A2A_HOME_CHANNEL", "A2A_PORT"),
    (
        "msgraph_webhook",
        "MSGRAPH_WEBHOOK_HOME_CHANNEL",
        "MSGRAPH_WEBHOOK_CLIENT_STATE",
    ),
];

fn redacted_message(message: &str) -> String {
    hermes_tools::redact::redact_sensitive_text(message, true)
}

fn error_response(status: StatusCode, message: impl AsRef<str>) -> Response {
    json_error(status, redacted_message(message.as_ref()))
}

fn parse_json_object(body: &[u8]) -> Result<Map<String, Value>, Response> {
    match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(object)) => Ok(object),
        Ok(_) => Err(error_response(
            StatusCode::BAD_REQUEST,
            "Request body must be a JSON object",
        )),
        Err(_) => Err(error_response(
            StatusCode::BAD_REQUEST,
            "Invalid JSON in request body",
        )),
    }
}

fn profile_candidates(state: &GatewayState) -> Vec<(String, PathBuf)> {
    scope::profile_homes(state)
}

fn candidates_with_hint(
    state: &GatewayState,
    requested: Option<&str>,
) -> Result<Vec<(String, PathBuf)>, Response> {
    let raw = requested.unwrap_or("").trim();
    let is_all = raw.is_empty() || raw.eq_ignore_ascii_case("all");
    let mut candidates = Vec::new();
    if !is_all && !raw.eq_ignore_ascii_case("current") {
        let hint = scope::resolve_requested_gated(state, Some(raw), true)
            .map_err(|error| json_error(error.status(), error.detail()))?;
        let hint_root = hint.root.canonicalize().unwrap_or(hint.root);
        candidates.push((hint.name, hint_root));
    }
    for (name, home) in profile_candidates(state) {
        let home = home.canonicalize().unwrap_or(home);
        if !candidates
            .iter()
            .any(|(existing_name, existing_root)| existing_name == &name || existing_root == &home)
        {
            candidates.push((name, home));
        }
    }
    Ok(candidates)
}

fn annotate_job(mut job: Value, profile: &str, root: &Path) -> Value {
    if let Some(object) = job.as_object_mut() {
        object.insert("profile".to_owned(), json!(profile));
        object.insert("profile_name".to_owned(), json!(profile));
        object.insert("hermes_home".to_owned(), json!(root.display().to_string()));
        object.insert("is_default_profile".to_owned(), json!(profile == "default"));
    }
    job
}

fn find_job_in_root(root: &Path, reference: &str) -> Result<Option<Value>, String> {
    let reference = reference.trim();
    if reference.is_empty() {
        return Ok(None);
    }
    if let Some(job) = api_cron_get(root, reference)? {
        return Ok(Some(job));
    }
    let lower = reference.to_lowercase();
    let jobs = api_cron_list(root, true)?;
    let matches: Vec<Value> = jobs
        .into_iter()
        .filter(|job| {
            job.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.to_lowercase() == lower)
        })
        .collect();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.into_iter().next()),
        _ => {
            let ids = matches
                .iter()
                .filter_map(|job| job.get("id").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ");
            Err(format!(
                "Job name '{reference}' is ambiguous — matches {} jobs: {ids}. Use the job ID instead.",
                matches.len()
            ))
        }
    }
}

fn resolve_job(
    candidates: &[(String, PathBuf)],
    reference: &str,
) -> Result<Option<(String, PathBuf, Value)>, String> {
    let mut last_error = None;
    for (profile, root) in candidates {
        match find_job_in_root(root, reference) {
            Ok(Some(job)) => {
                return Ok(Some((
                    profile.clone(),
                    root.clone(),
                    annotate_job(job, profile, root),
                )));
            }
            Ok(None) => {}
            Err(error) => last_error = Some(error),
        }
    }
    if let Some(error) = last_error
        && candidates.len() <= 1
    {
        return Err(error);
    }
    Ok(None)
}

fn scoped_root(
    state: &GatewayState,
    query: &HashMap<String, String>,
) -> Result<scope::ProfileScope, Response> {
    scope::resolve_query_gated(state, query, true)
}

fn script_path(root: &Path, value: &Value, field: &str) -> Result<Option<String>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(raw) => {
            let text = raw.trim();
            if text.is_empty() {
                return Ok(None);
            }
            let path = Path::new(text);
            if path.is_absolute()
                || text.starts_with('~')
                || text.starts_with('\\')
                || (text.len() >= 2 && text.as_bytes()[1] == b':')
            {
                return Err(format!(
                    "{field} must be relative to the profile's scripts/ directory"
                ));
            }
            let mut parts = Vec::new();
            for component in path.components() {
                match component {
                    Component::Normal(part) => {
                        parts.push(part.to_string_lossy().into_owned());
                    }
                    Component::CurDir => {}
                    Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                        return Err(format!(
                            "{field} must be relative to the profile's scripts/ directory"
                        ));
                    }
                }
            }
            if parts.is_empty() {
                return Ok(None);
            }
            let scripts_root = root.join("scripts");
            let script = scripts_root.join(parts.join(std::path::MAIN_SEPARATOR_STR));
            let Ok(metadata) = fs::symlink_metadata(&script) else {
                return Err(format!("script does not exist: {}", script.display()));
            };
            if !metadata.file_type().is_file() {
                return Err(format!("script is not a file: {}", script.display()));
            }
            let canonical_root =
                fs::canonicalize(&scripts_root).unwrap_or_else(|_| scripts_root.clone());
            let canonical_script = fs::canonicalize(&script)
                .map_err(|_| format!("script does not exist: {}", script.display()))?;
            if !canonical_script.starts_with(&canonical_root) {
                return Err(format!(
                    "{field} must be inside {}",
                    canonical_root.display()
                ));
            }
            Ok(Some(parts.join("/")))
        }
        _ => Err(format!("{field} must be a string")),
    }
}

fn normalize_list_field(
    value: &Value,
    keep_empty: bool,
    field: &str,
) -> Result<Option<Vec<String>>, String> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => {
            let items: Vec<String> = text
                .split([',', '\n'])
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect();
            if items.is_empty() && !keep_empty {
                Ok(None)
            } else {
                Ok(Some(items))
            }
        }
        Value::Array(items) => {
            let mut normalized = Vec::new();
            for item in items {
                let Value::String(text) = item else {
                    return Err(format!(
                        "{field} must be a list of strings (or a delimited string)"
                    ));
                };
                let text = text.trim();
                if !text.is_empty() && !normalized.iter().any(|existing| existing == text) {
                    normalized.push(text.to_owned());
                }
            }
            if normalized.is_empty() && !keep_empty {
                Ok(None)
            } else {
                Ok(Some(normalized))
            }
        }
        _ => Err(format!(
            "{field} must be a list of strings (or a delimited string)"
        )),
    }
}

fn validate_context_refs(
    root: &Path,
    references: &[String],
    existing_id: Option<&str>,
) -> Result<Vec<String>, String> {
    let mut resolved = Vec::new();
    for reference in references {
        if reference.eq_ignore_ascii_case("self") {
            resolved.push("self".to_owned());
            continue;
        }
        if let Some(id) = existing_id
            && reference == id
        {
            resolved.push(reference.clone());
            continue;
        }
        match find_job_in_root(root, reference)? {
            Some(job) => {
                let value = job
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or(reference)
                    .to_owned();
                resolved.push(value);
            }
            None => {
                return Err(format!(
                    "context_from job '{reference}' not found in profile"
                ));
            }
        }
    }
    Ok(resolved)
}

fn validate_effective_job(job: &Value) -> Result<(), String> {
    let object = job.as_object();
    let text = |key: &str| {
        object
            .and_then(|map| map.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let prompt = text("prompt");
    let script = text("script");
    let skills: Vec<String> = object
        .and_then(|map| map.get("skills"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let single_skill = text("skill");
    let has_skills = !skills.is_empty() || single_skill.is_some();
    let no_agent = object
        .and_then(|map| map.get("no_agent"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if no_agent {
        if script.is_none() {
            return Err("no_agent=True requires a script".to_owned());
        }
        return Ok(());
    }
    if prompt.is_none() && !has_skills && script.is_none() {
        return Err("agent cron jobs require a prompt, skill, or script".to_owned());
    }
    Ok(())
}

fn validate_repeat_value(value: &Value, field: &str) -> Result<(), String> {
    match value {
        Value::Null => Ok(()),
        Value::Bool(_) => Err(format!(
            "{field} must be a positive integer, 'once', or 'forever'"
        )),
        Value::Number(number) => match number.as_i64() {
            Some(int) if int >= 1 => Ok(()),
            _ => Err(format!("{field} must be a positive integer")),
        },
        Value::String(text) => {
            let lower = text.trim().to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                "forever" | "infinite" | "inf" | "none" | "once" | "one" | "1x" | ""
            ) {
                return Ok(());
            }
            match lower.parse::<i64>() {
                Ok(number) if number >= 1 => Ok(()),
                _ => Err(format!(
                    "Invalid repeat value '{text}': use an integer, 'forever', or 'once'."
                )),
            }
        }
        Value::Object(map) => {
            let Some(times) = map.get("times") else {
                return Ok(());
            };
            validate_repeat_value(times, field)
        }
        _ => Err(format!(
            "{field} must be a positive integer, 'once', or 'forever'"
        )),
    }
}

fn optional_text(value: &Value, field: &str) -> Result<Value, String> {
    match value {
        Value::Null => Ok(Value::Null),
        Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Ok(Value::Null)
            } else {
                Ok(Value::String(trimmed.to_owned()))
            }
        }
        _ => Err(format!("{field} must be a string or null")),
    }
}

fn validate_prompt_value(prompt: &str) -> Result<(), String> {
    if prompt.chars().count() > 5000 {
        return Err("Prompt must be \u{2264} 5000 characters".to_owned());
    }
    if let Some(error) = scan_cron_prompt(prompt) {
        return Err(error);
    }
    Ok(())
}

fn create_arguments(root: &Path, body: &Map<String, Value>) -> Result<Value, String> {
    let mut args = Map::new();
    args.insert("action".to_owned(), json!("create"));
    let name = match body.get("name") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(_) => return Err("name must be a string".to_owned()),
    };
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(format!("Name must be \u{2264} {MAX_NAME_CHARS} characters"));
    }
    args.insert("name".to_owned(), json!(name));
    let schedule = match body.get("schedule") {
        Some(Value::String(text)) => text.trim().to_owned(),
        _ => return Err("schedule is required".to_owned()),
    };
    if schedule.is_empty() {
        return Err("schedule is required".to_owned());
    }
    if schedule.chars().count() > MAX_SCHEDULE_CHARS {
        return Err("schedule is too long".to_owned());
    }
    args.insert("schedule".to_owned(), json!(schedule));
    let prompt = match body.get("prompt") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err("prompt must be a string".to_owned()),
    };
    validate_prompt_value(&prompt)?;
    args.insert("prompt".to_owned(), json!(prompt));
    let deliver = match body.get("deliver") {
        None | Some(Value::Null) => "local".to_owned(),
        Some(Value::String(text)) => {
            let text = text.trim();
            if text.is_empty() {
                "local".to_owned()
            } else {
                text.to_owned()
            }
        }
        Some(_) => return Err("deliver must be a string".to_owned()),
    };
    args.insert("deliver".to_owned(), json!(deliver));
    if let Some(failure) = body.get("failure_deliver") {
        match failure {
            Value::Null => {}
            Value::String(text) => {
                let trimmed = text.trim();
                args.insert(
                    "failure_deliver".to_owned(),
                    if trimmed.is_empty() {
                        Value::Null
                    } else {
                        json!(trimmed)
                    },
                );
            }
            _ => return Err("failure_deliver must be a string or null".to_owned()),
        }
    }
    let paused = match body.get("paused") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("paused must be a boolean".to_owned()),
    };
    let paused_reason = match body.get("paused_reason") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => return Err("paused_reason must be a string".to_owned()),
    };
    if paused_reason.is_some() && !paused {
        return Err("paused_reason requires paused=True".to_owned());
    }
    if paused {
        args.insert("paused".to_owned(), json!(true));
        if let Some(reason) = paused_reason {
            args.insert("paused_reason".to_owned(), json!(reason));
        }
    }
    let no_agent = match body.get("no_agent") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("no_agent must be a boolean".to_owned()),
    };
    if let Some(value) = body.get("script") {
        let normalized = script_path(root, value, "script")?;
        if let Some(script) = &normalized {
            args.insert("script".to_owned(), json!(script));
        }
    }
    args.insert("no_agent".to_owned(), json!(no_agent));
    for key in [
        "timezone",
        "model",
        "provider",
        "base_url",
        "workdir",
        "grace_minutes",
        "interpreter",
        "monitor_url",
    ] {
        if let Some(value) = body.get(key).filter(|value| !value.is_null()) {
            let value = match value {
                Value::String(text) => {
                    let mut text = text.trim().to_owned();
                    if key == "base_url" {
                        text = text.trim_end_matches('/').to_owned();
                    }
                    json!(text)
                }
                other => other.clone(),
            };
            args.insert(key.to_owned(), value);
        }
    }
    if let Some(value) = body.get("monitor_script") {
        let normalized = script_path(root, value, "monitor_script")?;
        if let Some(script) = normalized {
            args.insert("monitor_script".to_owned(), json!(script));
        }
    }
    for key in ["catch_up", "wrap_response"] {
        if let Some(value) = body.get(key).filter(|value| !value.is_null()) {
            if !value.is_boolean() {
                return Err(format!("{key} must be a boolean"));
            }
            args.insert(key.to_owned(), value.clone());
        }
    }
    if let Some(value) = body.get("repeat").filter(|value| !value.is_null()) {
        validate_repeat_value(value, "repeat")?;
        args.insert("repeat".to_owned(), value.clone());
    }
    let skills = match body.get("skills") {
        None | Some(Value::Null) => None,
        Some(value) => normalize_list_field(value, false, "skills")?
            .map(|list| Value::Array(list.into_iter().map(Value::String).collect())),
    };
    if let Some(skills) = skills {
        args.insert("skills".to_owned(), skills);
    }
    if let Some(value) = body.get("context_from").filter(|value| !value.is_null()) {
        let list = normalize_list_field(value, false, "context_from")?;
        if let Some(refs) = list {
            let resolved = validate_context_refs(root, &refs, None)?;
            args.insert(
                "context_from".to_owned(),
                Value::Array(resolved.into_iter().map(Value::String).collect()),
            );
        }
    }
    if let Some(value) = body
        .get("enabled_toolsets")
        .filter(|value| !value.is_null())
    {
        let list = normalize_list_field(value, true, "enabled_toolsets")?.unwrap_or_default();
        args.insert(
            "enabled_toolsets".to_owned(),
            Value::Array(list.into_iter().map(Value::String).collect()),
        );
    }
    if let Some(value) = body
        .get("attach_to_session")
        .filter(|value| !value.is_null())
    {
        if !value.is_boolean() {
            return Err("attach_to_session must be a boolean".to_owned());
        }
        args.insert("attach_to_session".to_owned(), value.clone());
    }
    if let Some(value) = body
        .get("reasoning_effort")
        .filter(|value| !value.is_null())
    {
        if !value.is_string() {
            return Err("reasoning_effort must be a string".to_owned());
        }
        args.insert("reasoning_effort".to_owned(), value.clone());
    }
    let effective = Value::Object(args.clone());
    validate_effective_job(&effective)?;
    Ok(effective)
}

fn update_payload(
    root: &Path,
    existing: &Value,
    raw_updates: &Map<String, Value>,
) -> Result<Map<String, Value>, Response> {
    let mut unknown: Vec<&str> = raw_updates
        .keys()
        .map(String::as_str)
        .filter(|key| !DASHBOARD_UPDATABLE_FIELDS.contains(key))
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            format!(
                "Cron job field(s) cannot be updated: {}",
                unknown.join(", ")
            ),
        ));
    }
    let mut updates = Map::new();
    for (key, value) in raw_updates {
        match key.as_str() {
            "name" => {
                let Value::String(text) = value else {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        "name must be a string",
                    ));
                };
                let text = text.trim();
                if text.is_empty() || text.chars().count() > MAX_NAME_CHARS {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        format!("Name must be \u{2264} {MAX_NAME_CHARS} characters"),
                    ));
                }
                updates.insert(key.clone(), json!(text));
            }
            "schedule" => {
                let Value::String(text) = value else {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        "schedule must be a string",
                    ));
                };
                let text = text.trim();
                if text.is_empty() || text.chars().count() > MAX_SCHEDULE_CHARS {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        "schedule must be a non-empty string",
                    ));
                }
                updates.insert(key.clone(), json!(text));
            }
            "prompt" => {
                let Value::String(text) = value else {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        "prompt must be a string",
                    ));
                };
                if let Err(error) = validate_prompt_value(text) {
                    return Err(error_response(StatusCode::BAD_REQUEST, error));
                }
                updates.insert(key.clone(), json!(text));
            }
            "deliver" | "failure_deliver" => match value {
                Value::Null if key == "failure_deliver" => {
                    updates.insert(key.clone(), Value::Null);
                }
                Value::Null => {
                    updates.insert(key.clone(), json!("local"));
                }
                Value::String(text) => {
                    let trimmed = text.trim();
                    let normalized = if trimmed.is_empty() {
                        if key == "failure_deliver" {
                            Value::Null
                        } else {
                            json!("local")
                        }
                    } else {
                        json!(trimmed)
                    };
                    updates.insert(key.clone(), normalized);
                }
                _ => {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        format!("{key} must be a string"),
                    ));
                }
            },
            "model" | "provider" | "workdir" => {
                let normalized = optional_text(value, key)
                    .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?;
                updates.insert(key.clone(), normalized);
            }
            "base_url" => {
                let normalized = match value {
                    Value::Null => Value::Null,
                    Value::String(text) => {
                        let trimmed = text.trim().trim_end_matches('/');
                        if trimmed.is_empty() {
                            Value::Null
                        } else {
                            json!(trimmed)
                        }
                    }
                    _ => {
                        return Err(error_response(
                            StatusCode::BAD_REQUEST,
                            "base_url must be a string or null",
                        ));
                    }
                };
                updates.insert(key.clone(), normalized);
            }
            "script" | "monitor_script" => {
                let normalized = script_path(root, value, key)
                    .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?;
                updates.insert(key.clone(), normalized.map_or(Value::Null, Value::String));
            }
            "context_from" => {
                if value.is_null() {
                    updates.insert(key.clone(), Value::Null);
                } else {
                    let list = normalize_list_field(value, false, "context_from")
                        .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?;
                    let existing_id = existing.get("id").and_then(Value::as_str);
                    let normalized = match list {
                        Some(refs) => {
                            let refs = validate_context_refs(root, &refs, existing_id)
                                .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?;
                            Value::Array(refs.into_iter().map(Value::String).collect())
                        }
                        None => Value::Null,
                    };
                    updates.insert(key.clone(), normalized);
                }
            }
            "enabled_toolsets" => {
                if value.is_null() {
                    updates.insert(key.clone(), Value::Null);
                } else {
                    let list = normalize_list_field(value, true, "enabled_toolsets")
                        .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?;
                    updates.insert(
                        key.clone(),
                        Value::Array(
                            list.unwrap_or_default()
                                .into_iter()
                                .map(Value::String)
                                .collect(),
                        ),
                    );
                }
            }
            "skills" | "skill" => match value {
                Value::Null => {
                    updates.insert(key.clone(), Value::Null);
                }
                Value::String(text) => {
                    updates.insert(key.clone(), json!(text));
                }
                Value::Array(items) => {
                    let mut normalized = Vec::new();
                    for item in items {
                        let Value::String(text) = item else {
                            return Err(error_response(
                                StatusCode::BAD_REQUEST,
                                format!("{key} must be a list of strings"),
                            ));
                        };
                        let text = text.trim();
                        if !text.is_empty() {
                            normalized.push(json!(text));
                        }
                    }
                    updates.insert(key.clone(), Value::Array(normalized));
                }
                _ => {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        format!("{key} must be a list of strings"),
                    ));
                }
            },
            "enabled" => {
                let Some(flag) = value.as_bool() else {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        "enabled must be a boolean",
                    ));
                };
                updates.insert(key.clone(), json!(flag));
            }
            "pinned" => {
                let Some(flag) = value.as_bool() else {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        "pinned must be a boolean",
                    ));
                };
                updates.insert(key.clone(), json!(flag));
            }
            "no_agent" | "attach_to_session" | "catch_up" | "wrap_response" => {
                if !value.is_null() && !value.is_boolean() {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        format!("{key} must be a boolean"),
                    ));
                }
                updates.insert(key.clone(), value.clone());
            }
            "repeat" => {
                validate_repeat_value(value, "repeat")
                    .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?;
                updates.insert(key.clone(), value.clone());
            }
            "timezone" | "reasoning_effort" | "interpreter" | "monitor_url" => {
                if !value.is_null() && !value.is_string() {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        format!("{key} must be a string or null"),
                    ));
                }
                updates.insert(key.clone(), value.clone());
            }
            "grace_minutes" => {
                if !(value.is_null() || value.is_i64() || value.is_string()) {
                    return Err(error_response(
                        StatusCode::BAD_REQUEST,
                        "grace_minutes must be an integer or string",
                    ));
                }
                updates.insert(key.clone(), value.clone());
            }
            _ => {
                updates.insert(key.clone(), value.clone());
            }
        }
    }
    // A saved zero-tool allowlist must not be widened by a UI that sends null for the empty
    // picker; keep the stored restriction unless the payload sends a non-empty list.
    if updates.get("enabled_toolsets") == Some(&Value::Null)
        && existing
            .get("enabled_toolsets")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty)
    {
        updates.remove("enabled_toolsets");
    }
    if updates.keys().any(|key| {
        matches!(
            key.as_str(),
            "prompt" | "skills" | "skill" | "script" | "no_agent"
        )
    }) {
        let mut effective = existing.as_object().cloned().unwrap_or_default();
        for (key, value) in &updates {
            effective.insert(key.clone(), value.clone());
        }
        validate_effective_job(&Value::Object(effective))
            .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?;
    }
    Ok(updates)
}

fn row_sort_timestamp(row: &Value) -> f64 {
    row.get("started_at")
        .and_then(Value::as_f64)
        .or_else(|| row.get("claimed_at").and_then(Value::as_f64))
        .unwrap_or(0.0)
}

fn collapse_preview(raw: &str, max_chars: usize) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let mut truncated: String = collapsed
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    truncated = truncated.trim_end().to_owned();
    truncated.push('\u{2026}');
    truncated
}

fn output_doc_rows(root: &Path, canonical_id: &str, limit: i64) -> Vec<Value> {
    if canonical_id.contains(['/', '\\']) || canonical_id.contains("..") || canonical_id.is_empty()
    {
        return Vec::new();
    }
    let dir = root.join("cron").join("output").join(canonical_id);
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().and_then(|ext| ext.to_str()) == Some("md")
                && fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
        })
        .collect();
    files.sort_by(|left, right| right.file_name().cmp(&left.file_name()));
    files.truncate(limit.max(0) as usize);
    files
        .into_iter()
        .filter_map(|path| {
            let stem = path.file_stem()?.to_str()?.to_owned();
            let started_at = chrono::NaiveDateTime::parse_from_str(&stem, "%Y-%m-%d_%H-%M-%S")
                .ok()
                .and_then(|naive| {
                    naive
                        .and_local_timezone(chrono::Local)
                        .single()
                        .map(|local| local.timestamp() as f64)
                })
                .or_else(|| {
                    fs::metadata(&path)
                        .ok()
                        .and_then(|meta| meta.modified().ok())
                        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|duration| duration.as_secs_f64())
                })
                .unwrap_or(0.0);
            let raw = fs::read_to_string(&path)
                .ok()
                .map(|text| text.trim_start_matches('\u{feff}').to_owned())
                .unwrap_or_default();
            let preview = collapse_preview(&raw, 180);
            let preview_value = (!preview.is_empty()).then(|| preview.clone());
            Some(json!({
                "id": format!("cron_output:{canonical_id}:{stem}"),
                "job_id": canonical_id,
                "title": if preview.is_empty() { "Script-only run".to_owned() } else { preview },
                "preview": preview_value,
                "source": "cron_output",
                "started_at": started_at,
                "last_active": started_at,
                "ended_at": started_at,
                "input_tokens": 0,
                "output_tokens": 0,
                "message_count": 0,
                "tool_call_count": 0,
                "model": null,
                "cwd": null,
                "archived": false,
                "is_active": false,
                "scheduler_owned": false,
            }))
        })
        .collect()
}

fn session_run_rows(root: &Path, canonical_id: &str, limit: i64) -> Vec<Value> {
    let query = hermes_sqlite::DashboardListQuery {
        limit: limit.clamp(1, 500) as usize,
        offset: 0,
        order_recent: true,
        archived: "include".to_owned(),
        source: Some("cron".to_owned()),
        sources: Vec::new(),
        exclude_sources: Vec::new(),
        cwd_prefix: None,
        title: None,
        pinned: None,
        include_children: true,
        include_subagents: true,
        include_hidden: true,
        min_messages: 0,
        full: true,
    };
    let Ok(page) = hermes_sqlite::dashboard_list_sessions(root, &query, "default") else {
        return Vec::new();
    };
    let prefix = format!("cron_{canonical_id}_");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64());
    page.sessions
        .into_iter()
        .filter(|session| {
            session.id == canonical_id
                || session.id.starts_with(&prefix)
                || session.id.strip_prefix("cron_").is_some_and(|rest| {
                    rest == canonical_id || rest.starts_with(&format!("{canonical_id}_"))
                })
        })
        .map(|session| {
            let ended_at = session.ended_at;
            let is_active = ended_at.is_none() && (now - session.last_active) < 300.0;
            json!({
                "id": session.id,
                "job_id": canonical_id,
                "title": session.title,
                "preview": session.preview,
                "source": "cron",
                "started_at": session.started_at,
                "last_active": session.last_active,
                "ended_at": ended_at,
                "input_tokens": session.input_tokens,
                "output_tokens": session.output_tokens,
                "message_count": session.message_count,
                "tool_call_count": session.tool_call_count,
                "model": session.model,
                "cwd": session.cwd,
                "archived": session.archived,
                "is_active": is_active,
                "scheduler_owned": false,
                "cron_job_id": canonical_id,
            })
        })
        .collect()
}

fn doc_matches_session(doc_ts: f64, sessions: &[Value]) -> bool {
    sessions.iter().any(|session| {
        let start = session
            .get("started_at")
            .and_then(Value::as_f64)
            .or_else(|| session.get("last_active").and_then(Value::as_f64))
            .unwrap_or(0.0);
        let end = session
            .get("ended_at")
            .and_then(Value::as_f64)
            .or_else(|| session.get("last_active").and_then(Value::as_f64))
            .unwrap_or(start);
        start - 300.0 <= doc_ts && doc_ts <= end + 300.0
    })
}

fn matching_session_index(at_ts: f64, sessions: &[Value]) -> Option<usize> {
    sessions
        .iter()
        .enumerate()
        .filter(|(_, session)| {
            let start = session
                .get("started_at")
                .and_then(Value::as_f64)
                .or_else(|| session.get("last_active").and_then(Value::as_f64))
                .unwrap_or(0.0);
            let end = session
                .get("ended_at")
                .and_then(Value::as_f64)
                .or_else(|| session.get("last_active").and_then(Value::as_f64))
                .unwrap_or(start);
            start - 300.0 <= at_ts && at_ts <= end + 300.0
        })
        .min_by(|(_, left), (_, right)| {
            let left_start = left
                .get("started_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let right_start = right
                .get("started_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            (left_start - at_ts)
                .abs()
                .total_cmp(&(right_start - at_ts).abs())
        })
        .map(|(index, _)| index)
}

fn execution_status_title(status: &str, error: Option<&str>, fallback: &str) -> String {
    let label = status.replace('_', " ").trim().to_ascii_uppercase();
    if label.is_empty() || label == "UNKNOWN" {
        return fallback.to_owned();
    }
    let reason = error.map(str::trim).filter(|reason| !reason.is_empty());
    if matches!(label.as_str(), "FAILED" | "CANCELLED" | "MISSED")
        && let Some(reason) = reason
    {
        return format!("{label} · {reason}");
    }
    format!("{label} · {fallback}")
}

fn is_terminal_cron_status(status: &str) -> bool {
    matches!(
        status,
        "succeeded" | "completed" | "failed" | "cancelled" | "missed" | "unknown"
    )
}

fn occurrence_epoch(occurrence: &str) -> Option<f64> {
    chrono::DateTime::parse_from_rfc3339(occurrence.trim())
        .ok()
        .map(|stamp| stamp.timestamp() as f64)
}

#[derive(Clone, Debug)]
struct CronAttemptGroup {
    job_id: String,
    occurrence: String,
    status: String,
    claimed_at: Option<i64>,
    reason: Option<String>,
}

impl CronAttemptGroup {
    fn start_epoch(&self) -> f64 {
        if self.status == "claimed" {
            return self
                .claimed_at
                .map(|value| value as f64)
                .or_else(|| occurrence_epoch(&self.occurrence))
                .unwrap_or(0.0);
        }
        let occurrence = occurrence_epoch(&self.occurrence).unwrap_or(0.0);
        if occurrence > 0.0 {
            occurrence
        } else {
            self.claimed_at.map(|value| value as f64).unwrap_or(0.0)
        }
    }
}

fn merge_run_records(records: Vec<hermes_sqlite::CronRunRecord>) -> Vec<CronAttemptGroup> {
    let mut groups: Vec<CronAttemptGroup> = Vec::new();
    let mut positions: HashMap<(String, String), usize> = HashMap::new();
    for record in records {
        let key = (record.job_id.clone(), record.occurrence.clone());
        if let Some(index) = positions.get(&key).copied() {
            let group = &mut groups[index];
            if group.claimed_at.is_none() && record.claimed_at.is_some() {
                group.claimed_at = record.claimed_at;
            }
            if record.reason.is_some() {
                group.reason = record.reason.clone();
            }
            if record.status != "claimed" && group.status == "claimed" {
                group.status = record.status;
            } else if record.status == "cancelled" {
                group.status = "cancelled".to_owned();
            }
        } else {
            positions.insert(key, groups.len());
            groups.push(CronAttemptGroup {
                job_id: record.job_id,
                occurrence: record.occurrence,
                status: record.status,
                claimed_at: record.claimed_at,
                reason: record.reason,
            });
        }
    }
    groups
}

fn metadata_run_row(
    canonical_id: &str,
    attempt_id: String,
    started_at: f64,
    title: String,
    preview: Option<String>,
) -> Value {
    json!({
        "id": attempt_id,
        "job_id": canonical_id,
        "title": title,
        "preview": preview,
        "source": "cron_ledger",
        "started_at": started_at,
        "last_active": started_at,
        "ended_at": started_at,
        "input_tokens": 0,
        "output_tokens": 0,
        "message_count": 0,
        "tool_call_count": 0,
        "model": null,
        "cwd": null,
        "archived": false,
        "is_active": false,
        "scheduler_owned": false,
    })
}

fn run_history_rows(root: &Path, canonical_id: &str, limit: i64) -> Result<Vec<Value>, String> {
    let records = hermes_sqlite::cron_run_history(root, Some(canonical_id), limit as u32)
        .map_err(|error| error.to_string())?;
    let mut sessions = session_run_rows(root, canonical_id, limit);
    let mut merged: Vec<Value> = sessions.clone();
    let attempts = merge_run_records(records);
    let mut represented_by_session: std::collections::HashSet<usize> =
        std::collections::HashSet::new();
    let mut represented: std::collections::HashSet<usize> = std::collections::HashSet::new();

    // Fold terminal ledger attempts into matching session rows first; a cancelled attempt
    // labels its session title with the recorded stop reason.
    for (index, attempt) in attempts.iter().enumerate() {
        if !is_terminal_cron_status(&attempt.status) {
            continue;
        }
        if let Some(session_index) = matching_session_index(attempt.start_epoch(), &sessions) {
            represented_by_session.insert(index);
            represented.insert(index);
            if attempt.status == "cancelled"
                && let Some(session) = sessions.get_mut(session_index)
            {
                let original = session
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let title = execution_status_title(
                    "cancelled",
                    attempt.reason.as_deref(),
                    original.as_str(),
                );
                if let Some(object) = session.as_object_mut() {
                    object.insert("title".to_owned(), json!(title));
                }
            }
        }
    }
    // Rebuild the leading session rows with any rewritten titles.
    let session_count = sessions.len();
    merged[..session_count].clone_from_slice(&sessions[..session_count]);

    let mut paired_attempts: std::collections::HashSet<usize> = std::collections::HashSet::new();
    for doc in output_doc_rows(root, canonical_id, limit) {
        let doc_ts = doc.get("started_at").and_then(Value::as_f64).unwrap_or(0.0);
        if doc_matches_session(doc_ts, &sessions) {
            continue;
        }
        let candidate = attempts
            .iter()
            .enumerate()
            .filter(|(index, attempt)| {
                is_terminal_cron_status(&attempt.status)
                    && !paired_attempts.contains(index)
                    && !represented.contains(index)
                    && {
                        let start = attempt.start_epoch();
                        start - 0.5 <= doc_ts && doc_ts <= start + 300.0
                    }
            })
            .min_by(|(_, left), (_, right)| {
                (left.start_epoch() - doc_ts)
                    .abs()
                    .total_cmp(&(right.start_epoch() - doc_ts).abs())
            })
            .map(|(index, _)| index);
        if let Some(index) = candidate {
            paired_attempts.insert(index);
            represented.insert(index);
            let attempt = &attempts[index];
            if represented_by_session.contains(&index) {
                continue;
            }
            let doc_title = doc
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("Script-only run")
                .to_owned();
            let mut row = doc;
            if let Some(object) = row.as_object_mut() {
                object.insert(
                    "title".to_owned(),
                    json!(execution_status_title(
                        &attempt.status,
                        attempt.reason.as_deref(),
                        &doc_title
                    )),
                );
            }
            merged.push(row);
        } else {
            merged.push(doc);
        }
    }

    for (index, attempt) in attempts.iter().enumerate() {
        let started_at = attempt.start_epoch();
        if is_terminal_cron_status(&attempt.status) {
            if represented.contains(&index) {
                continue;
            }
            let preview = attempt
                .reason
                .clone()
                .filter(|reason| !reason.trim().is_empty());
            merged.push(metadata_run_row(
                canonical_id,
                format!("cron_output:{canonical_id}:exec:{index}"),
                started_at,
                execution_status_title(
                    &attempt.status,
                    attempt.reason.as_deref(),
                    "Script-only run",
                ),
                preview,
            ));
            continue;
        }
        // A live claim stays claim-shaped; once a session represents it, the session wins.
        if represented.contains(&index) {
            continue;
        }
        merged.push(json!({
            "id": format!("cron_run:{}:{}", attempt.job_id, attempt.occurrence),
            "job_id": attempt.job_id,
            "occurrence": attempt.occurrence,
            "status": attempt.status,
            "claimed_at": attempt.claimed_at,
            "started_at": started_at,
            "reason": attempt.reason,
            "source": "cron",
            "scheduler_owned": attempt.status == "claimed",
        }));
    }
    merged.sort_by(|left, right| row_sort_timestamp(right).total_cmp(&row_sort_timestamp(left)));
    merged.truncate(limit.max(0) as usize);
    Ok(merged)
}

fn has_live_claim(root: &Path, job_id: &str) -> bool {
    hermes_sqlite::cron_claim_exists(root, job_id).unwrap_or(false)
}

/// `GET /api/cron/jobs?profile=all`.
pub(super) async fn list_jobs(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let requested = query
        .get("profile")
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let aggregate = requested
        .as_deref()
        .is_none_or(|profile| profile.eq_ignore_ascii_case("all"));
    let candidates = if aggregate {
        match candidates_with_hint(&state, None) {
            Ok(candidates) => candidates,
            Err(response) => return response,
        }
    } else {
        let scope = match scope::resolve_requested_gated(&state, requested.as_deref(), true) {
            Ok(scope) => scope,
            Err(error) => return json_error(error.status(), error.detail()),
        };
        vec![(scope.name, scope.root.canonicalize().unwrap_or(scope.root))]
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Vec<Value>, String> {
        let mut rows: Vec<Value> = Vec::new();
        let mut by_id: HashMap<String, usize> = HashMap::new();
        let mut unkeyed: Vec<Value> = Vec::new();
        let mut last_error: Option<String> = None;
        for (profile, root) in &candidates {
            let jobs = match api_cron_list(root, true) {
                Ok(jobs) => jobs,
                Err(error) => {
                    last_error = Some(error);
                    continue;
                }
            };
            for job in jobs {
                let annotated = annotate_job(job, profile, root);
                let key = annotated
                    .get("id")
                    .or_else(|| annotated.get("job_id"))
                    .and_then(Value::as_str)
                    .filter(|key| !key.is_empty() && *key != "unknown")
                    .map(str::to_owned);
                let Some(key) = key else {
                    unkeyed.push(annotated);
                    continue;
                };
                let is_default = annotated
                    .get("is_default_profile")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let Some(index) = by_id.get(&key).copied() {
                    let existing_default = rows[index]
                        .get("is_default_profile")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    if is_default && !existing_default {
                        rows[index] = annotated;
                    }
                } else {
                    by_id.insert(key, rows.len());
                    rows.push(annotated);
                }
            }
        }
        if rows.is_empty()
            && unkeyed.is_empty()
            && let Some(error) = last_error
        {
            return Err(error);
        }
        rows.extend(unkeyed);
        Ok(rows)
    })
    .await;
    match result {
        Ok(Ok(rows)) => Json(Value::Array(rows)).into_response(),
        Ok(Err(message)) => error_response(StatusCode::INTERNAL_SERVER_ERROR, message),
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list cron jobs",
        ),
    }
}

/// `GET /api/cron/jobs/{job_id}`.
pub(super) async fn get_job(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let candidates = match candidates_with_hint(&state, query.get("profile").map(String::as_str)) {
        Ok(candidates) => candidates,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || resolve_job(&candidates, &job_id)).await;
    match result {
        Ok(Ok(Some((_, _, job)))) => Json(job).into_response(),
        Ok(Ok(None)) => error_response(StatusCode::NOT_FOUND, "Job not found"),
        Ok(Err(message)) => error_response(StatusCode::BAD_REQUEST, message),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "Failed to read cron job"),
    }
}

/// `POST /api/cron/jobs`.
pub(super) async fn create_job(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let scope = match scoped_root(&state, &query) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let body = match parse_json_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let root = scope.root.canonicalize().unwrap_or(scope.root);
    let profile = scope.name;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let arguments =
            create_arguments(&root, &body).map_err(|error| (StatusCode::BAD_REQUEST, error))?;
        let job = api_cron_create(&root, &arguments, None)
            .map_err(|error| (StatusCode::BAD_REQUEST, error))?;
        Ok(annotate_job(job, &profile, &root))
    })
    .await;
    match result {
        Ok(Ok(job)) => Json(job).into_response(),
        Ok(Err((status, message))) => error_response(status, message),
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to create cron job",
        ),
    }
}

/// `PUT /api/cron/jobs/{job_id}`.
pub(super) async fn update_job(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let candidates = match candidates_with_hint(&state, query.get("profile").map(String::as_str)) {
        Ok(candidates) => candidates,
        Err(response) => return response,
    };
    let body = match parse_json_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(Value::Object(raw_updates)) = body.get("updates") else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "Request body must include an 'updates' object",
        );
    };
    let raw_updates = raw_updates.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Option<Value>, Response> {
        let Some((profile, root, job)) = resolve_job(&candidates, &job_id)
            .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?
        else {
            return Ok(None);
        };
        let updates = update_payload(&root, &job, &raw_updates)?;
        if updates.is_empty() {
            return Ok(Some(job));
        }
        let canonical_id = job
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(&job_id)
            .to_owned();
        let updated = api_cron_update(&root, &canonical_id, &updates)
            .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?;
        Ok(updated.map(|job| annotate_job(job, &profile, &root)))
    })
    .await;
    match result {
        Ok(Ok(Some(job))) => Json(job).into_response(),
        Ok(Ok(None)) => error_response(StatusCode::NOT_FOUND, "Job not found"),
        Ok(Err(response)) => response,
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to update cron job",
        ),
    }
}

async fn job_action(
    state: GatewayState,
    job_id: String,
    requested_profile: Option<String>,
    action: &'static str,
) -> Response {
    let candidates = match candidates_with_hint(&state, requested_profile.as_deref()) {
        Ok(candidates) => candidates,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Option<Value>, Response> {
        let Some((profile, root, job)) = resolve_job(&candidates, &job_id)
            .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?
        else {
            return Ok(None);
        };
        let canonical_id = job
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(&job_id)
            .to_owned();
        let updated = match action {
            "pause" => api_cron_pause(&root, &canonical_id, None).map_err(|error| {
                let lower = error.to_lowercase();
                let status =
                    if lower.contains("no scheduled runs left") || lower.contains("finished") {
                        StatusCode::CONFLICT
                    } else {
                        StatusCode::BAD_REQUEST
                    };
                error_response(status, error)
            })?,
            "resume" => api_cron_resume(&root, &canonical_id)
                .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?,
            "delete" => {
                let removed = api_cron_remove(&root, &canonical_id)
                    .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?;
                return Ok(removed.then(|| json!({"ok": true, "job_id": canonical_id})));
            }
            _ => None,
        };
        Ok(updated.map(|job| annotate_job(job, &profile, &root)))
    })
    .await;
    match result {
        Ok(Ok(Some(job))) => Json(job).into_response(),
        Ok(Ok(None)) => error_response(StatusCode::NOT_FOUND, "Job not found"),
        Ok(Err(response)) => response,
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "Cron action failed"),
    }
}

/// `POST /api/cron/jobs/{job_id}/pause`.
pub(super) async fn pause_job(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    job_action(state, job_id, query.get("profile").cloned(), "pause").await
}

/// `POST /api/cron/jobs/{job_id}/resume`.
pub(super) async fn resume_job(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    job_action(state, job_id, query.get("profile").cloned(), "resume").await
}

/// `POST /api/cron/jobs/{job_id}/trigger` — queue a manual run. Paused/disabled jobs are
/// resumed before queueing (upstream trigger force flag) and a job with a durable in-flight
/// claim answers 409 instead of double-queueing.
pub(super) async fn trigger_job(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let candidates = match candidates_with_hint(&state, query.get("profile").map(String::as_str)) {
        Ok(candidates) => candidates,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let Some((profile, root, job)) = resolve_job(&candidates, &job_id)
            .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?
        else {
            return Err(error_response(StatusCode::NOT_FOUND, "Job not found"));
        };
        let canonical_id = job
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(&job_id)
            .to_owned();
        if has_live_claim(&root, &canonical_id) {
            return Err(error_response(
                StatusCode::CONFLICT,
                "Job is already running or was claimed by another scheduler",
            ));
        }
        let state_name = job.get("state").and_then(Value::as_str).unwrap_or("");
        if state_name == "completed" {
            return Err(error_response(
                StatusCode::CONFLICT,
                "Job is finished and has no scheduled runs left",
            ));
        }
        let enabled = job.get("enabled").and_then(Value::as_bool).unwrap_or(true);
        if (!enabled || state_name == "paused")
            && let Err(error) = api_cron_resume(&root, &canonical_id)
        {
            let lower = error.to_lowercase();
            let status = if lower.contains("finished") || lower.contains("no scheduled runs") {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            return Err(error_response(status, error));
        }
        api_cron_trigger(&root, &canonical_id, None)
            .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?;
        match api_cron_get(&root, &canonical_id)
            .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?
        {
            Some(updated) => Ok(annotate_job(updated, &profile, &root)),
            None => {
                // A one-shot may remove itself after exhausting repeat=1; keep the response
                // shape without inventing an outcome the store no longer holds.
                let mut fallback = job;
                if let Some(object) = fallback.as_object_mut() {
                    object.insert("enabled".to_owned(), json!(false));
                    object.insert("state".to_owned(), json!("completed"));
                }
                Ok(annotate_job(fallback, &profile, &root))
            }
        }
    })
    .await;
    match result {
        Ok(Ok(job)) => Json(job).into_response(),
        Ok(Err(response)) => response,
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to trigger cron job",
        ),
    }
}

/// `DELETE /api/cron/jobs/{job_id}`.
pub(super) async fn delete_job(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    job_action(state, job_id, query.get("profile").cloned(), "delete").await
}

/// `POST /api/cron/jobs/{job_id}/cancel` — release the job's durable in-flight claim with a
/// `cancelled on request (Stop)` reason so the running scheduler/session stops at its next
/// cancel check (`cancel_cron_run`). A job with nothing claimed reports `cancelled: false`.
pub(super) async fn cancel_job(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let candidates = match candidates_with_hint(&state, query.get("profile").map(String::as_str)) {
        Ok(candidates) => candidates,
        Err(response) => return response,
    };
    let requested = job_id.clone();
    let result = tokio::task::spawn_blocking(
        move || -> Result<Option<(String, Option<String>)>, String> {
            match resolve_job(&candidates, &requested)? {
                Some((_, root, job)) => {
                    let canonical = job
                        .get("id")
                        .and_then(Value::as_str)
                        .unwrap_or(&requested)
                        .to_owned();
                    let token = hermes_sqlite::cancel_cron_run(
                        &root,
                        &canonical,
                        Some("cancelled on request (Stop)"),
                    )
                    .map_err(|error| error.to_string())?;
                    Ok(Some((canonical, token)))
                }
                None => Ok(None),
            }
        },
    )
    .await;
    match result {
        Ok(Ok(Some((canonical, Some(token))))) => Json(json!({
            "success": true,
            "cancelled": true,
            "execution_id": format!("cron-{token}"),
            "status": "running",
            "pid": null,
            "detail": "Cancel requested; the run stops at its next cancel check.",
            "job_id": canonical,
        }))
        .into_response(),
        Ok(Ok(Some((canonical, None)))) => Json(json!({
            "success": true,
            "cancelled": false,
            "execution_id": null,
            "detail": "No run of this job is in flight — nothing to cancel.",
            "job_id": canonical,
        }))
        .into_response(),
        Ok(Ok(None)) => error_response(StatusCode::NOT_FOUND, "Job not found"),
        Ok(Err(message)) => error_response(StatusCode::BAD_REQUEST, message),
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to cancel cron job",
        ),
    }
}

/// `GET /api/cron/jobs/{job_id}/runs`.
pub(super) async fn job_runs(
    State(state): State<GatewayState>,
    AxumPath(job_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let limit = query
        .get("limit")
        .and_then(|value| value.trim().parse::<i64>().ok())
        .map(|value| value.clamp(1, MAX_RUN_LIMIT))
        .unwrap_or(DEFAULT_RUN_LIMIT);
    let candidates = match candidates_with_hint(&state, query.get("profile").map(String::as_str)) {
        Ok(candidates) => candidates,
        Err(response) => return response,
    };
    let fallback_root = match scoped_root(&state, &query) {
        Ok(scope) => scope.root,
        Err(response) => return response,
    };
    let requested = job_id.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(Vec<Value>, i64), String> {
        let (root, canonical) = match resolve_job(&candidates, &requested)? {
            Some((_, root, job)) => {
                let canonical = job
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or(&requested)
                    .to_owned();
                (root, canonical)
            }
            None => (fallback_root, requested),
        };
        let rows = run_history_rows(&root, &canonical, limit)?;
        Ok((rows, limit))
    })
    .await;
    match result {
        Ok(Ok((runs, limit))) => Json(json!({"runs": runs, "limit": limit})).into_response(),
        Ok(Err(message)) => error_response(StatusCode::INTERNAL_SERVER_ERROR, message),
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read cron run history",
        ),
    }
}

fn title_case(platform: &str) -> String {
    platform
        .split('_')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => {
                    let mut out = first.to_ascii_uppercase().to_string();
                    out.push_str(chars.as_str());
                    out
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn delivery_targets_for(root: &Path, candidates: &[(String, PathBuf)]) -> Vec<Value> {
    let raw = hermes_config::profile_config::read_config(root).unwrap_or_default();
    let config = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
    let profile_env = ProfileEnv::load(root);
    let env = |name: &str| profile_env.resolve(name, |variable| std::env::var(variable).ok());
    let settings = GatewaySettings::from_config(&config, &env);
    let mut targets = vec![json!({
        "id": "local",
        "name": "Local (save only)",
        "home_target_set": true,
        "home_env_var": null,
    })];
    for (platform, home_env, credential_env) in DELIVERY_PLATFORMS {
        let config_enabled = settings
            .platform(platform)
            .is_some_and(|platform_config| platform_config.enabled);
        let env_connected = env(credential_env).is_some_and(|value| !value.trim().is_empty());
        if !config_enabled && !env_connected {
            continue;
        }
        let env_home = env(home_env).filter(|value| !value.trim().is_empty());
        let legacy_env = if platform == "qqbot" {
            env("QQ_HOME_CHANNEL").filter(|value| !value.trim().is_empty())
        } else {
            None
        };
        let home_target_set =
            env_home.is_some() || legacy_env.is_some() || settings.home_channel(platform).is_some();
        targets.push(json!({
            "id": platform,
            "name": title_case(platform),
            "home_target_set": home_target_set,
            "home_env_var": home_env,
        }));
    }
    for (profile, _) in candidates {
        targets.push(json!({
            "id": format!("bot_chat:{profile}"),
            "name": format!("Bot Chat ({profile})"),
            "home_target_set": true,
            "home_env_var": null,
        }));
    }
    targets
}

/// `GET /api/cron/delivery-targets`.
pub(super) async fn delivery_targets(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scoped_root(&state, &query) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let candidates = profile_candidates(&state);
    let root = scope.root;
    let result =
        tokio::task::spawn_blocking(move || delivery_targets_for(&root, &candidates)).await;
    match result {
        Ok(targets) => Json(json!({"targets": targets})).into_response(),
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to collect cron delivery targets",
        ),
    }
}

/// `GET /api/cron/blueprints`.
pub(super) async fn list_blueprints(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scope = match scoped_root(&state, &query) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let candidates = profile_candidates(&state);
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || {
        let targets = delivery_targets_for(&root, &candidates);
        let platform_ids: Vec<String> = targets
            .iter()
            .filter_map(|target| target.get("id").and_then(Value::as_str))
            .filter(|id| *id != "local")
            .map(str::to_owned)
            .collect();
        let mut options = vec!["origin".to_owned(), "local".to_owned()];
        options.extend(platform_ids);
        cron_blueprints::catalog_json(Some(&options))
    })
    .await;
    match result {
        Ok(blueprints) => Json(json!({"blueprints": blueprints})).into_response(),
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list cron blueprints",
        ),
    }
}

/// `POST /api/cron/blueprints/instantiate`.
pub(super) async fn instantiate_blueprint(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let scope = match scoped_root(&state, &query) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let body = match parse_json_object(&body) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(blueprint_key) = body
        .get("blueprint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|key| !key.is_empty())
    else {
        return error_response(StatusCode::BAD_REQUEST, "blueprint is required");
    };
    let values = match body.get("values") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(values)) => values.clone(),
        Some(_) => {
            return error_response(StatusCode::BAD_REQUEST, "values must be a JSON object");
        }
    };
    let blueprint_key = blueprint_key.to_owned();
    let root = scope.root.canonicalize().unwrap_or(scope.root);
    let profile = scope.name;
    let result = tokio::task::spawn_blocking(move || -> Result<Value, Response> {
        let spec = match cron_blueprints::instantiate_spec(&blueprint_key, &values) {
            Ok(spec) => spec,
            Err(BlueprintError::Unknown(key)) => {
                return Err(error_response(
                    StatusCode::NOT_FOUND,
                    format!("Unknown blueprint: {key}"),
                ));
            }
            Err(BlueprintError::Fill(detail)) => {
                return Err(error_response(StatusCode::UNPROCESSABLE_ENTITY, detail));
            }
        };
        let arguments = create_arguments(&root, spec.as_object().unwrap_or(&Map::new()))
            .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?;
        let job = api_cron_create(&root, &arguments, None)
            .map_err(|error| error_response(StatusCode::BAD_REQUEST, error))?;
        Ok(annotate_job(job, &profile, &root))
    })
    .await;
    match result {
        Ok(Ok(job)) => Json(job).into_response(),
        Ok(Err(response)) => response,
        Err(_) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to instantiate cron blueprint",
        ),
    }
}

/// Dashboard router fragment for cron management UI routes.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, post};
    axum::Router::new()
        .route("/api/cron/jobs", get(list_jobs).post(create_job))
        .route(
            "/api/cron/jobs/{job_id}",
            get(get_job).put(update_job).delete(delete_job),
        )
        .route("/api/cron/jobs/{job_id}/runs", get(job_runs))
        .route("/api/cron/jobs/{job_id}/pause", post(pause_job))
        .route("/api/cron/jobs/{job_id}/resume", post(resume_job))
        .route("/api/cron/jobs/{job_id}/trigger", post(trigger_job))
        .route("/api/cron/jobs/{job_id}/cancel", post(cancel_job))
        .route("/api/cron/delivery-targets", get(delivery_targets))
        .route("/api/cron/blueprints", get(list_blueprints))
        .route(
            "/api/cron/blueprints/instantiate",
            post(instantiate_blueprint),
        )
}
