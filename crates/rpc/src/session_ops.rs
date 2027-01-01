//! Canonical session extras, terminal sizing, stored transcript reads, prune/detach and the
//! owner-driven automation bridge (`session.automation`).
//!
//! Implemented as free async helpers over [`crate::RpcServer`] so the central dispatcher keeps only
//! one-line arms. All refused canonical requests use the upstream `4001` refusal envelope
//! (`{reason, field?, detail?}`).

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hermes_contracts::{Message, SessionId};
use hermes_runtime::goal::{GoalContract, GoalManager, UnavailableGoalJudge};
use hermes_runtime::heartbeat::HeartbeatManager;
use hermes_runtime::loops::{LoopManager, LoopTickDecision};
use hermes_tools::registry;
use serde_json::{Map, Value, json};

use crate::host;
use crate::protocol::{RpcError, refusal, refusal_detail};

const PAGE_BYTES: usize = 2 * 1024 * 1024;
const TRANSCRIPT_MAX_ROWS: usize = 500;
const DIFF_MAX_BYTES: usize = 4 * 1024 * 1024;

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn require_refusal(params: &Map<String, Value>, field: &str) -> Result<(), RpcError> {
    if params.get(field).is_none_or(Value::is_null) {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some(field),
            None,
        ));
    }
    Ok(())
}

fn check_profile(server: &crate::RpcServer, params: &Map<String, Value>) -> Result<(), RpcError> {
    let profile = param_string(params, "profile");
    if !profile.is_empty() && !host::profile_matches(server.profile_root(), &profile) {
        return Err(refusal("profile_mismatch"));
    }
    Ok(())
}

fn profile_name(root: &Path) -> String {
    if root
        .parent()
        .and_then(Path::file_name)
        .and_then(|name| name.to_str())
        == Some("profiles")
        && let Some(name) = root.file_name().and_then(|name| name.to_str())
    {
        return name.to_owned();
    }
    "default".to_owned()
}

fn git_branch(cwd: &str) -> String {
    if cwd.trim().is_empty() {
        return String::new();
    }
    std::process::Command::new("git")
        .args(["-C", cwd, "rev-parse", "--abbrev-ref", "HEAD"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .unwrap_or_default()
}

fn tool_inventory(raw: &str, platform: &str) -> (Vec<String>, Value, usize) {
    let mut enabled = crate::server::enabled_toolset_names(raw, platform);
    enabled.sort();
    enabled.dedup();
    let drops = hermes_tools::toolset_scope::session_platform_tool_drops(Some(platform));
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut seen: Vec<String> = Vec::new();
    for name in &enabled {
        for tool in hermes_tools::toolset_scope::tool_names_for_toolset(name) {
            if drops.contains(&tool) {
                continue;
            }
            if seen.iter().any(|existing| existing == tool) {
                continue;
            }
            if registry::lookup(tool).is_none() {
                continue;
            }
            seen.push(tool.to_owned());
            let toolset = registry::toolset_of(tool).unwrap_or("other").to_owned();
            grouped.entry(toolset).or_default().push(tool.to_owned());
        }
    }
    for names in grouped.values_mut() {
        names.sort();
        names.dedup();
    }
    let total = seen.len();
    let tools = grouped
        .into_iter()
        .map(|(key, value)| (key, json!(value)))
        .collect::<Map<String, Value>>();
    (enabled, Value::Object(tools), total)
}

fn skill_inventory(root: &Path) -> Value {
    let mut grouped: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let Ok(rows) = hermes_tools::skills_list::catalog_for_dashboard(root) {
        for row in rows {
            if row.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let Some(name) = row.get("name").and_then(Value::as_str) else {
                continue;
            };
            let category = row
                .get("category")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|category| !category.is_empty())
                .unwrap_or("general");
            grouped
                .entry(category.to_owned())
                .or_default()
                .push(name.to_owned());
        }
    }
    Value::Object(
        grouped
            .into_iter()
            .map(|(key, mut names)| {
                names.sort();
                (key, json!(names))
            })
            .collect(),
    )
}

fn mcp_inventory(root: &Path) -> Value {
    let status = hermes_tools::mcp::manage::status_for_profile(root);
    let rows = status
        .get("servers")
        .and_then(Value::as_array)
        .map(|servers| {
            servers
                .iter()
                .map(|server| {
                    json!({
                        "name": server.get("name").cloned().unwrap_or(Value::Null),
                        "status": server.get("status").cloned().unwrap_or(Value::Null),
                        "tool_count": server.get("tools").cloned().unwrap_or_else(|| json!(0)),
                        "error": Value::Null,
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Value::Array(rows)
}

/// Canonical `session.info` projection for one live (or stored) session.
async fn canonical_info(server: &crate::RpcServer, session_id: &str) -> Result<Value, RpcError> {
    if session_id.is_empty() {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("session_id"),
            None,
        ));
    }
    let (session_key, live) = server
        .resolve_target(session_id)
        .await
        .map_err(|_| refusal_detail("not_found", "not_found", None, None))?;
    let root = server.profile_root().to_path_buf();
    let metadata = match session_key.parse::<SessionId>() {
        Ok(id) => hermes_sqlite::session_export_metadata(root.clone(), id)
            .await
            .ok()
            .flatten(),
        Err(_) => None,
    };
    let state = live.as_ref().map(|session| lock(&session.state).clone());
    let route = server.inner_runner_route();
    let raw = hermes_config::profile_config::read_config(&root).unwrap_or_default();
    let merged = hermes_config::document::merged_config(&raw).unwrap_or(Value::Null);
    let source = state
        .as_ref()
        .map(|state| state.source.clone())
        .filter(|source| !source.trim().is_empty())
        .or_else(|| {
            metadata
                .as_ref()
                .and_then(|metadata| metadata.source.clone())
        })
        .unwrap_or_else(|| "tui".to_owned());
    let model = state
        .as_ref()
        .and_then(|state| state.model.clone())
        .filter(|model| !model.trim().is_empty())
        .or_else(|| {
            metadata
                .as_ref()
                .and_then(|metadata| metadata.model.clone())
        })
        .or_else(|| {
            hermes_config::document::get_path(&merged, "model.default")
                .ok()
                .flatten()
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or(route.model);
    let provider = state
        .as_ref()
        .and_then(|state| state.provider.clone())
        .filter(|provider| !provider.trim().is_empty())
        .or_else(|| {
            metadata
                .as_ref()
                .and_then(|metadata| metadata.provider.clone())
        })
        .or_else(|| {
            hermes_config::document::get_path(&merged, "model.provider")
                .ok()
                .flatten()
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .unwrap_or(route.provider);
    let (enabled, tools, tool_count) = tool_inventory(&raw, &source);
    let cwd = state
        .as_ref()
        .map(|state| state.cwd.clone())
        .filter(|cwd| !cwd.trim().is_empty())
        .or_else(|| metadata.as_ref().and_then(|metadata| metadata.cwd.clone()))
        .unwrap_or_else(crate::server::default_cwd);
    let title = state
        .as_ref()
        .and_then(|state| state.title.clone())
        .or_else(|| {
            metadata
                .as_ref()
                .and_then(|metadata| metadata.title.clone())
        })
        .filter(|title| !title.is_empty());
    let started_at = state
        .as_ref()
        .map(|state| state.created_at)
        .or_else(|| metadata.as_ref().and_then(|metadata| metadata.started_at));
    let last_active_at = state
        .as_ref()
        .map(|state| state.last_active)
        .or_else(|| metadata.as_ref().and_then(|metadata| metadata.last_active))
        .or(started_at);
    let reasoning_effort = state
        .as_ref()
        .map(|state| state.reasoning_effort.clone())
        .unwrap_or_default();
    let canonical_root = std::fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    Ok(json!({
        "source": source,
        "provider": provider,
        "model": model,
        "lazy": true,
        "profile_id": canonical_root.to_string_lossy(),
        "desktop_protocol": "hermes-gateway-v1",
        "profile_name": profile_name(&root),
        "cwd": cwd,
        "title": title,
        "archived": metadata.as_ref().is_some_and(|metadata| metadata.archived),
        "started_at": started_at,
        "last_active_at": last_active_at,
        "reasoning_effort": reasoning_effort,
        "reasoning_effort_wire": reasoning_effort,
        "service_tier": "",
        "fast": false,
        "yolo": false,
        "tools": tools,
        "skills": skill_inventory(&root),
        "mcp_servers": mcp_inventory(&root),
        "version": env!("CARGO_PKG_VERSION"),
        "release_date": "",
        "update_behind": null,
        "update_command": "",
        "branch": git_branch(&cwd),
        "project": null,
        "system_prompt": metadata.as_ref().and_then(|metadata| metadata.system_prompt.clone()),
        "enabled_toolsets": enabled,
        "tool_count": tool_count,
    }))
}

pub(crate) async fn info(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    require_refusal(params, "session_id")?;
    canonical_info(server, &param_string(params, "session_id")).await
}

fn encode_cursor(binding: (&str, Option<&str>, &str), offset: usize) -> String {
    let payload = json!(["t4rs", binding.0, binding.1, binding.2, offset]);
    URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes())
}

fn decode_cursor(cursor: &str, binding: (&str, Option<&str>, &str)) -> Result<usize, RpcError> {
    let invalid = || refusal_detail("invalid_params", "invalid_params", Some("cursor"), None);
    if cursor.len() > 1024 {
        return Err(invalid());
    }
    let bytes = URL_SAFE_NO_PAD.decode(cursor).map_err(|_| invalid())?;
    let payload: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    let Some(items) = payload.as_array() else {
        return Err(invalid());
    };
    if items.len() != 5 || items[0].as_str() != Some("t4rs") {
        return Err(invalid());
    }
    if items[1].as_str() != Some(binding.0)
        || items[2].as_str() != binding.1
        || items[3].as_str() != Some(binding.2)
    {
        return Err(invalid());
    }
    items[4]
        .as_u64()
        .and_then(|offset| usize::try_from(offset).ok())
        .ok_or_else(invalid)
}

fn content_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .or_else(|| item.get("text").and_then(Value::as_str).map(str::to_owned))
            })
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

fn build_transcript_rows(raw_rows: &[Value], inline_images: bool) -> Vec<Value> {
    let mut call_args: HashMap<String, (String, Value)> = HashMap::new();
    for row in raw_rows {
        if let Some(calls) = row.get("tool_calls").and_then(Value::as_array) {
            for call in calls {
                let id = call.get("id").and_then(Value::as_str).unwrap_or("");
                let name = call
                    .pointer("/function/name")
                    .and_then(Value::as_str)
                    .unwrap_or("tool");
                let args = call
                    .pointer("/function/arguments")
                    .and_then(Value::as_str)
                    .and_then(|raw| serde_json::from_str::<Value>(raw).ok())
                    .unwrap_or_else(|| json!({}));
                if !id.is_empty() {
                    call_args.insert(id.to_owned(), (name.to_owned(), args));
                }
            }
        }
    }
    let mut rows = Vec::new();
    for raw in raw_rows {
        let projected = hermes_sqlite::project_message_for_display(raw, inline_images);
        let role = projected.get("role").and_then(Value::as_str).unwrap_or("");
        if !matches!(role, "user" | "assistant" | "tool" | "system") {
            continue;
        }
        if projected.get("display_kind").and_then(Value::as_str) == Some("hidden") {
            continue;
        }
        let row_id = projected
            .get("id")
            .and_then(Value::as_i64)
            .or_else(|| projected.get("row_id").and_then(Value::as_i64));
        let timestamp = projected.get("timestamp").and_then(Value::as_f64);
        let mut row = Map::new();
        row.insert("row_kind".to_owned(), json!("message"));
        row.insert("role".to_owned(), json!(role));
        if let Some(row_id) = row_id {
            row.insert("row_id".to_owned(), json!(row_id));
        }
        if let Some(timestamp) = timestamp {
            row.insert("timestamp".to_owned(), json!(timestamp));
        }
        if role == "tool" {
            let tool_call_id = projected
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let (name, args) = call_args
                .get(&tool_call_id)
                .cloned()
                .or_else(|| {
                    projected
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .map(|name| (name.to_owned(), json!({})))
                })
                .unwrap_or_else(|| ("tool".to_owned(), json!({})));
            row.insert("name".to_owned(), json!(name));
            let context = args
                .get("path")
                .or_else(|| args.get("command"))
                .or_else(|| args.get("pattern"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .chars()
                .take(80)
                .collect::<String>();
            if !context.is_empty() {
                row.insert("context".to_owned(), json!(context));
            }
            if matches!(
                name.as_str(),
                "write_file" | "patch" | "skill_manage" | "clarify"
            ) {
                row.insert(
                    "content".to_owned(),
                    raw.get("content").cloned().unwrap_or(Value::Null),
                );
            }
            if !tool_call_id.is_empty() {
                row.insert("tool_call_id".to_owned(), json!(tool_call_id));
            }
            if !args.is_null() && args.as_object().is_some_and(|object| !object.is_empty()) {
                row.insert("args".to_owned(), args);
            }
            if let Some(display_metadata) = projected
                .get("display_metadata")
                .filter(|value| !value.is_null())
            {
                row.insert("display_metadata".to_owned(), display_metadata.clone());
            }
        } else {
            let text = projected
                .get("display_content")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| match raw.get("content") {
                    Some(Value::String(text)) => text.clone(),
                    _ => content_text(projected.get("content").unwrap_or(&Value::Null)),
                });
            let reasoning = projected
                .get("reasoning")
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty())
                .map(str::to_owned);
            if text.trim().is_empty() && reasoning.is_none() {
                continue;
            }
            row.insert("text".to_owned(), json!(text));
            if let Some(reasoning) = reasoning {
                row.insert("reasoning".to_owned(), json!(reasoning));
            }
            if let Some(display_kind) = projected
                .get("display_kind")
                .filter(|value| !value.is_null())
            {
                row.insert("display_kind".to_owned(), display_kind.clone());
            }
            if let Some(display_metadata) = projected
                .get("display_metadata")
                .filter(|value| !value.is_null())
            {
                row.insert("display_metadata".to_owned(), display_metadata.clone());
            }
        }
        rows.push(Value::Object(row));
    }
    rows
}

fn bound_row(mut row: Value, budget: usize) -> Value {
    let Some(object) = row.as_object_mut() else {
        return row;
    };
    let text = object
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let bounded_keys = [
        "row_kind",
        "role",
        "timestamp",
        "row_id",
        "display_kind",
        "name",
        "tool_call_id",
        "compacted_messages",
    ];
    let mut kept = Map::new();
    for key in bounded_keys {
        if let Some(value) = object.get(key).filter(|value| !value.is_null()) {
            kept.insert(key.to_owned(), value.clone());
        }
    }
    kept.insert("truncated".to_owned(), json!(true));
    let mut chars = text.chars().count();
    loop {
        let snippet: String = text.chars().take(chars).collect();
        let mut trial = kept.clone();
        trial.insert("text".to_owned(), json!(snippet));
        let value = Value::Object(trial);
        if serde_json::to_string(&value)
            .map(|text| text.len())
            .unwrap_or(0)
            <= budget
            || chars == 0
        {
            return value;
        }
        chars /= 2;
    }
}

fn shape_page(mut rows: Vec<Value>, latest: bool) -> Vec<Value> {
    loop {
        let size = serde_json::to_string(&rows)
            .map(|text| text.len())
            .unwrap_or(0);
        if size <= PAGE_BYTES {
            return rows;
        }
        if rows.len() == 1 {
            let budget = PAGE_BYTES.saturating_sub(128);
            return vec![bound_row(rows.remove(0), budget)];
        }
        if latest {
            rows.remove(0);
        } else {
            rows.pop();
        }
    }
}

async fn load_raw_messages(
    server: &crate::RpcServer,
    session_key: &str,
    live: Option<&Arc<crate::server::LiveSession>>,
) -> Result<Option<Vec<Value>>, RpcError> {
    let root = server.profile_root().to_path_buf();
    let key = session_key.to_owned();
    let stored = tokio::task::spawn_blocking(move || {
        hermes_sqlite::session_messages_api(&root, &key, 100_000, 0, Some("oldest"), false, false)
    })
    .await
    .map_err(|error| refusal_detail("storage_unavailable", error.to_string(), None, None))?;
    match stored {
        Ok(page) if !page.messages.is_empty() => Ok(Some(page.messages)),
        Ok(_) => {
            if let Some(session) = live {
                let messages = lock(&session.state).messages.clone();
                if !messages.is_empty() {
                    let mut rows = Vec::with_capacity(messages.len());
                    for (index, message) in messages.iter().enumerate() {
                        let value = serde_json::to_value(message).unwrap_or(Value::Null);
                        let role = match message {
                            Message::User { .. } => "user",
                            Message::Assistant { .. } | Message::AssistantToolCalls { .. } => {
                                "assistant"
                            }
                            Message::Tool { .. } => "tool",
                        };
                        let content = match message {
                            Message::User { content } | Message::Assistant { content, .. } => {
                                json!(content)
                            }
                            Message::AssistantToolCalls { content, .. } => {
                                content.clone().map_or(Value::Null, Value::String)
                            }
                            Message::Tool { content, .. } => json!(content),
                        };
                        let _ = value;
                        let mut row = Map::new();
                        row.insert("id".to_owned(), json!(index as i64 + 1));
                        row.insert("session_id".to_owned(), json!(session_key));
                        row.insert("role".to_owned(), json!(role));
                        row.insert("content".to_owned(), content);
                        rows.push(Value::Object(row));
                    }
                    Ok(Some(rows))
                } else {
                    Ok(Some(Vec::new()))
                }
            } else {
                Ok(None)
            }
        }
        Err(_) => {
            if let Some(session) = live {
                let messages = lock(&session.state).messages.clone();
                if !messages.is_empty() {
                    let mut rows = Vec::with_capacity(messages.len());
                    for (index, message) in messages.iter().enumerate() {
                        let (role, content) = match message {
                            Message::User { content } => ("user", json!(content)),
                            Message::Assistant { content, .. } => ("assistant", json!(content)),
                            Message::AssistantToolCalls { content, .. } => (
                                "assistant",
                                content.clone().map_or(Value::Null, Value::String),
                            ),
                            Message::Tool { content, .. } => ("tool", json!(content)),
                        };
                        rows.push(json!({
                            "id": index as i64 + 1,
                            "session_id": session_key,
                            "role": role,
                            "content": content,
                        }));
                    }
                    Ok(Some(rows))
                } else {
                    Ok(None)
                }
            } else {
                Ok(None)
            }
        }
    }
}

pub(crate) async fn transcript(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    require_refusal(params, "session_id")?;
    check_profile(server, params)?;
    let requested = param_string(params, "session_id");
    let limit = match params.get("limit") {
        None | Some(Value::Null) => 100usize,
        Some(Value::Number(number)) => match number.as_i64() {
            Some(value) if (1..=TRANSCRIPT_MAX_ROWS as i64).contains(&value) => value as usize,
            _ => {
                return Err(refusal_detail(
                    "invalid_params",
                    "invalid_params",
                    Some("limit"),
                    None,
                ));
            }
        },
        Some(_) => {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some("limit"),
                None,
            ));
        }
    };
    let order = match params.get("order") {
        None | Some(Value::Null) => "oldest".to_owned(),
        Some(Value::String(text)) if matches!(text.as_str(), "oldest" | "latest") => text.clone(),
        Some(_) => {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some("order"),
                None,
            ));
        }
    };
    let inline_images = match params.get("inline_images") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some("inline_images"),
                None,
            ));
        }
    };
    let subagent_id = match params.get("subagent_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if !text.trim().is_empty() => Some(text.trim().to_owned()),
        Some(_) => {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some("subagent_id"),
                None,
            ));
        }
    };
    let cursor = match params.get("cursor") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(_) => {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some("cursor"),
                None,
            ));
        }
    };
    let binding = (requested.as_str(), subagent_id.as_deref(), order.as_str());
    let offset = match cursor.as_deref() {
        Some(cursor) => Some(decode_cursor(cursor, binding)?),
        None => None,
    };
    let mut response_extra = Map::new();
    let (session_key, live) = match subagent_id.as_deref() {
        None => server
            .resolve_target(&requested)
            .await
            .map_err(|_| refusal_detail("not_found", "not_found", None, None))?,
        Some(child_id) => {
            let parent = server
                .resolve_target(&requested)
                .await
                .map_err(|_| refusal_detail("not_found", "not_found", None, None))?;
            let parent_key = parent.0.clone();
            let mut found: Option<(String, bool)> = None;
            if let Some(registry) = server.subagent_registry() {
                for entry in registry.list_active_snapshot() {
                    if entry.get("subagent_id").and_then(Value::as_str) == Some(child_id)
                        && entry
                            .get("owner_agent_session_id")
                            .and_then(Value::as_str)
                            .is_none_or(|owner| owner == parent_key)
                    {
                        if let Some(child) = entry
                            .get("child_session_id")
                            .and_then(Value::as_str)
                            .filter(|child| !child.is_empty())
                        {
                            found = Some((child.to_owned(), true));
                        }
                        break;
                    }
                }
            }
            if found.is_none()
                && let Ok(records) = hermes_sqlite::list_subagent_statuses(server.profile_root())
            {
                for record in records {
                    if record.subagent_id == child_id
                        && record.parent_session_id.as_deref() == Some(parent_key.as_str())
                    {
                        if let Some(child) =
                            record.child_session_id.filter(|child| !child.is_empty())
                        {
                            found = Some((child, record.completed_at.is_none()));
                        }
                        break;
                    }
                }
            }
            match found {
                Some((child_session, running)) => {
                    response_extra.insert("subagent_id".to_owned(), json!(child_id));
                    response_extra.insert("available".to_owned(), json!(true));
                    response_extra.insert("running".to_owned(), json!(running));
                    response_extra.insert("child_session_id".to_owned(), json!(child_session));
                    (child_session, None)
                }
                None => {
                    let mut payload = Map::new();
                    payload.insert("session_id".to_owned(), json!(requested));
                    payload.insert("rows".to_owned(), json!([]));
                    payload.insert("next_cursor".to_owned(), Value::Null);
                    payload.insert("reset".to_owned(), json!(false));
                    payload.insert("subagent_id".to_owned(), json!(child_id));
                    payload.insert("available".to_owned(), json!(false));
                    payload.insert("running".to_owned(), json!(false));
                    payload.insert("child_session_id".to_owned(), Value::Null);
                    return Ok(Value::Object(payload));
                }
            }
        }
    };
    let raw = load_raw_messages(server, &session_key, live.as_ref()).await?;
    let raw_rows = match raw {
        Some(rows) => rows,
        None if live.is_some() => Vec::new(),
        None => return Err(refusal_detail("not_found", "not_found", None, None)),
    };
    let all_rows = build_transcript_rows(&raw_rows, inline_images);
    let total = all_rows.len();
    let latest = order == "latest";
    let (mut page, next_cursor) = if latest {
        let end = offset.unwrap_or(total).min(total);
        let start = end.saturating_sub(limit);
        let page = all_rows[start..end].to_vec();
        let next = (start > 0).then(|| encode_cursor(binding, start));
        (page, next)
    } else {
        let start = offset.unwrap_or(0).min(total);
        let end = (start + limit).min(total);
        let page = all_rows[start..end].to_vec();
        let next = encode_cursor(binding, end);
        (page, Some(next))
    };
    page = shape_page(page, latest);
    let mut payload = Map::new();
    payload.insert("session_id".to_owned(), json!(requested));
    payload.insert("rows".to_owned(), Value::Array(page));
    payload.insert(
        "next_cursor".to_owned(),
        next_cursor.map_or(Value::Null, Value::String),
    );
    payload.insert("reset".to_owned(), json!(false));
    for (key, value) in response_extra {
        payload.insert(key, value);
    }
    Ok(Value::Object(payload))
}

/// Resolve the session's persisted `tools[]` pin to wire definitions (legacy name-only pins
/// resolve through the registry, matching the next spawned agent).
pub(crate) async fn pinned_tool_definitions(root: &Path, session_id: &str) -> Vec<Value> {
    let Ok(id) = session_id.parse::<SessionId>() else {
        return Vec::new();
    };
    let Ok(Some(pin)) = hermes_sqlite::stored_session_tool_pin(root.to_path_buf(), id).await else {
        return Vec::new();
    };
    match &pin {
        serde_json::Value::Object(object) => object
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        serde_json::Value::Array(items) => {
            let names: Vec<&str> = items.iter().filter_map(Value::as_str).collect();
            let raw = hermes_config::profile_config::read_config(root).unwrap_or_default();
            let toolsets = hermes_tools::cli_default_toolsets(&raw).unwrap_or_default();
            let tools = hermes_tools::Tools::new(false, &toolsets, None, root);
            tools
                .definitions()
                .unwrap_or_default()
                .into_iter()
                .filter(|definition| {
                    definition
                        .get("function")
                        .and_then(|function| function.get("name"))
                        .and_then(Value::as_str)
                        .or_else(|| definition.get("name").and_then(Value::as_str))
                        .is_some_and(|name| names.contains(&name))
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Stored prompt-cache window projected for agentless `session.context_breakdown`/stats.
#[cfg(test)]
pub(crate) fn stored_prompt_cache_payload(
    metadata: Option<&hermes_sqlite::SessionExportMetadata>,
    session_id: &str,
    provider: &str,
    base_url: &str,
    model: &str,
) -> Value {
    stored_prompt_cache_payload_with(
        metadata,
        session_id,
        provider,
        base_url,
        model,
        hermes_config::model::CacheTtl::FiveMinutes,
        None,
        None,
    )
}

/// Agentless projection with profile cache-tier policy, route store and clock injectable so the
/// `learned`/`tier_pending`/`warming_off` flags match a live agent's `/context` payload.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stored_prompt_cache_payload_with(
    metadata: Option<&hermes_sqlite::SessionExportMetadata>,
    session_id: &str,
    provider: &str,
    base_url: &str,
    model: &str,
    cache_ttl: hermes_config::model::CacheTtl,
    route_store: Option<&Path>,
    now: Option<f64>,
) -> Value {
    let Some(metadata) = metadata else {
        return Value::Null;
    };
    let saved_provider = metadata
        .provider
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(provider);
    let saved_url = metadata
        .billing_base_url
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(base_url);
    let saved_model = metadata
        .model
        .as_deref()
        .filter(|value| !value.is_empty())
        .unwrap_or(model);
    let route = hermes_providers::prompt_cache_lifecycle::clock::route_key(
        saved_provider,
        saved_url,
        saved_model,
    );
    let adaptive_auto = cache_ttl == hermes_config::model::CacheTtl::Auto
        && !hermes_providers::prompt_cache::is_machine_paced_source(
            metadata.source.as_deref().or(Some("cli")),
        );
    let warming_off =
        hermes_providers::prompt_cache_lifecycle::warmer::warming_disabled_for_session(
            session_id,
            saved_provider,
            saved_url,
            saved_model,
        );
    hermes_providers::prompt_cache_lifecycle::clock::stored_cache_window_payload_with(
        metadata.prompt_cache_clock.as_deref(),
        session_id,
        Some(metadata.prompt_cache_generation),
        Some(&route),
        hermes_providers::prompt_cache_lifecycle::clock::StoredWindowOptions {
            learned: None,
            adaptive_auto,
            warming_off,
            now,
            route_store,
        },
    )
    .unwrap_or(Value::Null)
}

pub(crate) fn session_context_file_sources(
    root: &Path,
    cwd: &str,
    context_length: u64,
) -> Vec<Value> {
    let cwd = Path::new(cwd);
    let cwd = (!cwd.as_os_str().is_empty()).then_some(cwd);
    hermes_runtime::reliability::context::list_context_file_sources(
        cwd,
        Some(root),
        Some(context_length),
        true,
        false,
    )
    .into_iter()
    .map(|source| source.to_json())
    .collect()
}

pub(crate) async fn context_breakdown(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    require_refusal(params, "session_id")?;
    let session_id = param_string(params, "session_id");
    let Some(session) = server.live_session(&session_id) else {
        return Err(refusal_detail("not_found", "not_found", None, None));
    };
    let state = lock(&session.state).clone();
    let root = server.profile_root().to_path_buf();
    let metadata = match session.id.parse::<SessionId>() {
        Ok(id) => hermes_sqlite::session_export_metadata(root.clone(), id)
            .await
            .ok()
            .flatten(),
        Err(_) => None,
    };
    let raw = hermes_config::profile_config::read_config(&root).unwrap_or_default();
    let model_config = hermes_config::model::ModelConfig::parse(&raw).unwrap_or_default();
    let route = server.inner_runner_route();
    let model = state
        .model
        .clone()
        .filter(|model| !model.trim().is_empty())
        .or_else(|| {
            metadata
                .as_ref()
                .and_then(|metadata| metadata.model.clone())
        })
        .or(model_config.model.clone())
        .unwrap_or(route.model);
    let provider = state
        .provider
        .clone()
        .filter(|provider| !provider.trim().is_empty())
        .unwrap_or_else(|| route.provider.clone());
    let base_url = metadata
        .as_ref()
        .and_then(|metadata| metadata.billing_base_url.clone())
        .or_else(|| model_config.base_url.clone())
        .unwrap_or_default();
    let mut messages = state.messages.clone();
    if messages.is_empty()
        && let Some(stored) = server.stored_transcript_public(&session.id).await
    {
        messages = stored;
    }
    let system_prompt = metadata
        .as_ref()
        .and_then(|metadata| metadata.system_prompt.clone())
        .unwrap_or_default();
    let context_length = model_config.context_length.unwrap_or(256_000);
    let definitions = pinned_tool_definitions(&root, &session.id).await;
    let inputs = hermes_runtime::reliability::context::ContextInputs {
        model: Some(&model),
        system_prompt: &system_prompt,
        tools: &definitions,
        messages: &messages,
        context_length,
        max_tokens: model_config.max_tokens,
        ..hermes_runtime::reliability::context::ContextInputs::default()
    };
    let breakdown = hermes_runtime::reliability::context::compute_context_breakdown(&inputs);
    let mut value = breakdown.to_json();
    let cwd = if state.cwd.trim().is_empty() {
        metadata
            .as_ref()
            .and_then(|metadata| metadata.cwd.clone())
            .unwrap_or_default()
    } else {
        state.cwd.clone()
    };
    value["context_files"] = json!(session_context_file_sources(&root, &cwd, context_length));
    let route_store = root.join("cache").join("prompt_cache_routes.json");
    value["prompt_cache"] = stored_prompt_cache_payload_with(
        metadata.as_ref(),
        &session.id,
        &provider,
        &base_url,
        &model,
        model_config.cache_ttl,
        Some(route_store.as_path()),
        None,
    );
    Ok(value)
}

pub(crate) async fn account_usage(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    require_refusal(params, "session_id")?;
    let session_id = param_string(params, "session_id");
    let Some(session) = server.live_session(&session_id) else {
        return Err(refusal_detail("not_found", "not_found", None, None));
    };
    let state = lock(&session.state).clone();
    let route = server.inner_runner_route();
    let provider = state
        .provider
        .clone()
        .filter(|provider| !provider.trim().is_empty())
        .unwrap_or(route.provider);
    let lowered = provider.to_ascii_lowercase();
    let nous_route = lowered.contains("nous");
    Ok(json!({
        "lines": [],
        "nous_lines": [],
        "nous_route": nous_route,
    }))
}

const PRUNE_FILTERS: &[&str] = &[
    "older_than_days",
    "source",
    "started_before",
    "started_after",
    "last_active_before",
    "last_active_after",
    "title_like",
    "end_reason",
    "cwd_prefix",
    "min_messages",
    "max_messages",
    "model_like",
    "provider",
    "user_id",
    "chat_id",
    "chat_type",
    "branch_like",
    "min_tokens",
    "max_tokens",
    "min_cost",
    "max_cost",
    "min_tool_calls",
    "max_tool_calls",
    "archived",
    "include_pinned",
];

fn filter_string(filters: &Map<String, Value>, key: &str) -> Option<String> {
    filters.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn filter_f64(filters: &Map<String, Value>, key: &str) -> Result<Option<f64>, RpcError> {
    match filters.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_f64()
            .filter(|value| value.is_finite())
            .map(Some)
            .ok_or_else(|| refusal("invalid_params")),
        Some(_) => Err(refusal("invalid_params")),
    }
}

fn filter_i64(filters: &Map<String, Value>, key: &str) -> Result<Option<i64>, RpcError> {
    match filters.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number
            .as_i64()
            .map(Some)
            .ok_or_else(|| refusal("invalid_params")),
        Some(_) => Err(refusal("invalid_params")),
    }
}

fn filter_bool(filters: &Map<String, Value>, key: &str) -> Result<Option<bool>, RpcError> {
    match filters.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(flag)) => Ok(Some(*flag)),
        Some(_) => Err(refusal("invalid_params")),
    }
}

pub(crate) async fn prune(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let has_filters = params.get("filters").is_some_and(|value| !value.is_null());
    let never_active_days = params
        .get("never_active_days")
        .filter(|value| !value.is_null());
    if has_filters == never_active_days.is_some() {
        return Err(refusal("invalid_params"));
    }
    let root = server.profile_root().to_path_buf();
    if let Some(days_value) = never_active_days {
        let days = days_value
            .as_f64()
            .filter(|value| value.is_finite() && *value >= 0.0)
            .ok_or_else(|| refusal("invalid_params"))?;
        let live_ids: Vec<String> = server.live_sessions_snapshot();
        let cutoff = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0.0, |elapsed| elapsed.as_secs_f64())
            - days * 86_400.0;
        let result = tokio::task::spawn_blocking(move || -> Result<(usize, usize), String> {
            let entries = hermes_sqlite::list_sessions(
                &root,
                &hermes_sqlite::SessionFilters {
                    limit: 10_000,
                    show_all: true,
                    include_archived: true,
                    include_hidden: true,
                    ..hermes_sqlite::SessionFilters::default()
                },
            )
            .map_err(|error| error.to_string())?;
            let mut deleted = 0usize;
            let mut skipped = 0usize;
            for entry in entries {
                if entry.message_count != 0 {
                    continue;
                }
                if entry
                    .title
                    .as_deref()
                    .is_some_and(|title| !title.trim().is_empty())
                {
                    continue;
                }
                if entry.last_active >= cutoff {
                    continue;
                }
                if live_ids.iter().any(|id| id == &entry.session_id) {
                    skipped += 1;
                    continue;
                }
                hermes_sqlite::delete_session_records(&root, &entry.session_id)
                    .map_err(|error| error.to_string())?;
                deleted += 1;
            }
            Ok((deleted, skipped))
        })
        .await
        .map_err(|error| RpcError::new(5007, error.to_string()))?
        .map_err(|error| RpcError::new(5007, error))?;
        return Ok(json!({
            "deleted": result.0,
            "routing_deleted": 0,
            "skipped": result.1,
        }));
    }
    let filters = params
        .get("filters")
        .and_then(Value::as_object)
        .ok_or_else(|| refusal("invalid_params"))?;
    for (key, value) in filters {
        if !PRUNE_FILTERS.contains(&key.as_str()) {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some(key),
                Some("unsupported prune filter"),
            ));
        }
        if !matches!(
            value,
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)
        ) {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some(key),
                None,
            ));
        }
    }
    let query = hermes_sqlite::DashboardPruneQuery {
        older_than_days: filter_f64(filters, "older_than_days")?,
        source: filter_string(filters, "source"),
        started_before: filter_f64(filters, "started_before")?,
        started_after: filter_f64(filters, "started_after")?,
        last_active_before: filter_f64(filters, "last_active_before")?,
        last_active_after: filter_f64(filters, "last_active_after")?,
        title_like: filter_string(filters, "title_like"),
        end_reason: filter_string(filters, "end_reason"),
        cwd_prefix: filter_string(filters, "cwd_prefix"),
        min_messages: filter_i64(filters, "min_messages")?,
        max_messages: filter_i64(filters, "max_messages")?,
        model_like: filter_string(filters, "model_like"),
        provider: filter_string(filters, "provider"),
        user_id: filter_string(filters, "user_id"),
        chat_id: filter_string(filters, "chat_id"),
        chat_type: filter_string(filters, "chat_type"),
        branch_like: filter_string(filters, "branch_like"),
        min_tokens: filter_i64(filters, "min_tokens")?,
        max_tokens: filter_i64(filters, "max_tokens")?,
        min_cost: filter_f64(filters, "min_cost")?,
        max_cost: filter_f64(filters, "max_cost")?,
        min_tool_calls: filter_i64(filters, "min_tool_calls")?,
        max_tool_calls: filter_i64(filters, "max_tool_calls")?,
        archived: filter_bool(filters, "archived")?,
        include_pinned: filter_bool(filters, "include_pinned")?.unwrap_or(false),
        lineage_tips_only: false,
        include_archived: true,
        dry_run: false,
    };
    let outcome = tokio::task::spawn_blocking(move || {
        hermes_sqlite::dashboard_prune_sessions(&root, &query).map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| RpcError::new(5007, error.to_string()))?
    .map_err(|error| RpcError::new(5007, error))?;
    let deleted = outcome
        .response
        .get("removed")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    Ok(json!({"deleted": deleted}))
}

pub(crate) async fn detach(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let session_id = param_string(params, "session_id");
    let subscription_id = param_string(params, "subscription_id");
    if session_id.is_empty() || subscription_id.is_empty() {
        return Err(refusal("invalid_params"));
    }
    if let Some(reason) = params.get("end_reason").filter(|value| !value.is_null()) {
        let Some(reason) = reason.as_str() else {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some("end_reason"),
                None,
            ));
        };
        let valid = reason.len() <= 32
            && reason.starts_with(|ch: char| ch.is_ascii_lowercase())
            && reason
                .chars()
                .all(|ch| ch.is_ascii_lowercase() || ch == '_');
        if !valid {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some("end_reason"),
                None,
            ));
        }
    }
    let Some(session) = server.live_session(&session_id) else {
        return Err(refusal_detail("not_found", "not_found", None, None));
    };
    let peer_id = subscription_id_prefix_peer(&session_id, &subscription_id);
    let mut state = lock(&session.state);
    let matches = state
        .subscriptions
        .get(&peer_id)
        .is_some_and(|current| current == &subscription_id);
    let detached = matches && state.subscribers.remove(&peer_id);
    if detached {
        state.subscriptions.remove(&peer_id);
    }
    Ok(json!({
        "session_id": session_id,
        "subscription_id": subscription_id,
        "detached": detached,
    }))
}

fn subscription_id_prefix_peer(session_id: &str, subscription_id: &str) -> u64 {
    subscription_id
        .strip_prefix(session_id)
        .and_then(|rest| rest.strip_prefix(':'))
        .and_then(|rest| rest.split(':').next())
        .and_then(|text| text.parse::<u64>().ok())
        .unwrap_or(u64::MAX)
}

pub(crate) async fn terminal_resize(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    require_refusal(params, "session_id")?;
    let session_id = param_string(params, "session_id");
    let Some(session) = server.live_session(&session_id) else {
        return Err(refusal_detail("not_found", "not_found", None, None));
    };
    let cols = match params.get("cols") {
        None | Some(Value::Null) => 80i64,
        Some(Value::Number(number)) => number.as_i64().ok_or_else(|| {
            refusal_detail("invalid_params", "invalid_params", Some("cols"), None)
        })?,
        Some(Value::String(text)) => text
            .trim()
            .parse::<i64>()
            .map_err(|_| refusal_detail("invalid_params", "invalid_params", Some("cols"), None))?,
        Some(_) => {
            return Err(refusal_detail(
                "invalid_params",
                "invalid_params",
                Some("cols"),
                None,
            ));
        }
    };
    lock(&session.state).cols = cols.max(1) as u32;
    Ok(json!({"cols": cols.max(1)}))
}

#[derive(serde::Serialize)]
struct DiffPayload {
    enabled: bool,
    success: bool,
    stat: String,
    diff: String,
    diff_lines: usize,
    empty: bool,
    error: Option<String>,
}

fn bound_diff_json(mut payload: DiffPayload) -> Value {
    let total_lines = payload.diff.lines().count();
    while serde_json::to_string(&payload)
        .map(|text| text.len())
        .unwrap_or(0)
        > DIFF_MAX_BYTES
        && !payload.diff.is_empty()
    {
        let lines: Vec<&str> = payload.diff.lines().collect();
        if lines.len() <= 1 {
            let mut chars: Vec<char> = payload.diff.chars().collect();
            chars.truncate(chars.len() / 2);
            payload.diff = chars.into_iter().collect();
        } else {
            let keep = lines.len() / 2;
            let mut out = lines[..keep].join("\n");
            out.push('\n');
            payload.diff = out;
        }
    }
    let mut value = serde_json::to_value(&payload).unwrap_or_else(|_| json!({}));
    value["diff_lines"] = json!(total_lines);
    value
}

pub(crate) async fn rollback_session_diff(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    require_refusal(params, "session_id")?;
    check_profile(server, params)?;
    let session_id = param_string(params, "session_id");
    let Some(session) = server.live_session(&session_id) else {
        return Err(refusal_detail("not_found", "not_found", None, None));
    };
    let cwd = lock(&session.state).cwd.clone();
    let Some(manager) = server.checkpoint_manager_public(&session.id) else {
        return Ok(serde_json::to_value(DiffPayload {
            enabled: false,
            success: false,
            stat: String::new(),
            diff: String::new(),
            diff_lines: 0,
            empty: false,
            error: None,
        })
        .unwrap_or_else(|_| json!({})));
    };
    let config_source =
        hermes_config::profile_config::read_config(server.profile_root()).unwrap_or_default();
    if let Some(reason) =
        hermes_tools::checkpoints::unsupported_backend_reason_from_config(&config_source)
    {
        return Ok(serde_json::to_value(DiffPayload {
            enabled: true,
            success: false,
            stat: String::new(),
            diff: String::new(),
            diff_lines: 0,
            empty: false,
            error: Some(reason),
        })
        .unwrap_or_else(|_| json!({})));
    }
    let result = tokio::task::spawn_blocking(move || manager.session_diff(&cwd))
        .await
        .map_err(|error| RpcError::new(5000, error.to_string()))?;
    let payload = DiffPayload {
        enabled: true,
        success: result.success,
        stat: result.stat,
        diff: result.diff,
        diff_lines: 0,
        empty: result.empty.unwrap_or(false),
        error: result.error,
    };
    Ok(bound_diff_json(payload))
}

pub(crate) async fn clarify_respond(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let session_id = param_string(params, "session_id");
    let prompt_id = param_string(params, "prompt_id");
    let Some(Value::Number(generation)) = params.get("execution_generation") else {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("execution_generation"),
            None,
        ));
    };
    if generation.as_i64().is_none() {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("execution_generation"),
            None,
        ));
    }
    let Some(Value::String(answer)) = params.get("answer") else {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("answer"),
            None,
        ));
    };
    if session_id.is_empty() || prompt_id.is_empty() {
        return Err(refusal("invalid_params"));
    }
    if server.live_session(&session_id).is_none() {
        return Err(refusal_detail("not_found", "not_found", None, None));
    }
    let trimmed = answer.trim();
    let resolved = server
        .inner_requests()
        .resolve_clarify(&session_id, &prompt_id, trimmed);
    if resolved {
        server.emit(
            &session_id,
            "clarify.settled",
            Some(json!({
                "prompt_id": prompt_id,
                "execution_generation": generation,
            })),
        );
    }
    Ok(json!({
        "status": if resolved { "resolved" } else { "already_resolved" },
        "prompt_id": prompt_id,
    }))
}

const GOAL_CALLS: &[&str] = &[
    "state",
    "set",
    "pause",
    "resume",
    "clear",
    "mark_done",
    "add_subgoal",
    "remove_subgoal",
    "clear_subgoals",
    "add_gate",
    "remove_gate",
    "clear_gates",
    "wait_on",
    "wait_on_session",
    "wait_for_seconds",
    "stop_waiting",
    "is_waiting",
    "evaluate_after_turn",
    "command",
];

const LOOP_CALLS: &[&str] = &[
    "state",
    "set",
    "pause",
    "resume",
    "clear",
    "fire_tick",
    "abandon_tick",
    "complete_tick",
    "goal_blocks_tick",
];

const HEARTBEAT_CALLS: &[&str] = &[
    "state",
    "set",
    "pause",
    "resume",
    "clear",
    "due_prompt",
    "abandon_fire",
];

fn error_type(message: &str) -> &'static str {
    if message.contains("index out of range") {
        "IndexError"
    } else if message.contains("no active goal") || message.contains("No active goal") {
        "RuntimeError"
    } else {
        "ValueError"
    }
}

fn arg_at(args: &[Value], index: usize) -> Option<Value> {
    args.get(index).cloned()
}

fn kwarg<'a>(kwargs: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    kwargs.get(key).filter(|value| !value.is_null())
}

fn kw_string(kwargs: &Map<String, Value>, key: &str) -> Option<String> {
    kwarg(kwargs, key)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn kw_bool(kwargs: &Map<String, Value>, key: &str, default: bool) -> bool {
    kwarg(kwargs, key)
        .and_then(Value::as_bool)
        .unwrap_or(default)
}

fn value_state<T: serde::Serialize>(state: &T) -> Value {
    let raw = serde_json::to_string(state).unwrap_or_else(|_| "{}".to_owned());
    json!({"__state__": raw})
}

fn state_json<T: serde::Serialize>(state: Option<&T>) -> Value {
    match state {
        Some(state) => json!(serde_json::to_string(state).unwrap_or_else(|_| "{}".to_owned())),
        None => Value::Null,
    }
}

fn goal_value(
    mut manager: GoalManager,
    call: &str,
    args: &[Value],
    kwargs: &Map<String, Value>,
) -> (Value, Value, Option<Value>) {
    let mut out_error: Option<Value> = None;
    let mut value = Value::Null;
    let result: Result<Value, String> = (|| match call {
        "state" => Ok(Value::Null),
        "set" => {
            let goal = arg_at(args, 0)
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default();
            let max_turns = kwarg(kwargs, "max_turns")
                .and_then(Value::as_u64)
                .map(|value| value as usize);
            let contract =
                kwarg(kwargs, "contract").map(|value| GoalContract::from_value(Some(value)));
            manager
                .set(&goal, max_turns, contract)
                .map(|state| value_state(&state))
        }
        "pause" => {
            let reason = kw_string(kwargs, "reason")
                .or_else(|| arg_at(args, 0).and_then(|value| value.as_str().map(str::to_owned)))
                .unwrap_or_else(|| "user-paused".to_owned());
            Ok(manager
                .pause(&reason)
                .map_or(Value::Null, |state| value_state(&state)))
        }
        "resume" => {
            let reset = kw_bool(kwargs, "reset_budget", true);
            Ok(manager
                .resume(reset)
                .map_or(Value::Null, |state| value_state(&state)))
        }
        "clear" => {
            let _ = manager.clear();
            Ok(Value::Null)
        }
        "mark_done" => {
            let reason = arg_at(args, 0)
                .and_then(|value| value.as_str().map(str::to_owned))
                .or_else(|| kw_string(kwargs, "reason"))
                .unwrap_or_default();
            manager.mark_done(&reason);
            Ok(Value::Null)
        }
        "add_subgoal" => {
            let text = arg_at(args, 0)
                .and_then(|value| value.as_str().map(str::to_owned))
                .or_else(|| kw_string(kwargs, "text"))
                .unwrap_or_default();
            manager.add_subgoal(&text).map(Value::String)
        }
        "remove_subgoal" => {
            let index = arg_at(args, 0)
                .or_else(|| kwarg(kwargs, "index_1based").cloned())
                .and_then(|value| value.as_u64())
                .ok_or_else(|| "index must be an integer".to_owned())?
                as usize;
            manager.remove_subgoal(index).map(Value::String)
        }
        "clear_subgoals" => manager.clear_subgoals().map(|count| json!(count)),
        "add_gate" => {
            let command = arg_at(args, 0)
                .and_then(|value| value.as_str().map(str::to_owned))
                .or_else(|| kw_string(kwargs, "command"))
                .unwrap_or_default();
            let timeout = kwarg(kwargs, "timeout_seconds").and_then(Value::as_u64);
            let retries = kwarg(kwargs, "max_retries")
                .and_then(Value::as_u64)
                .map(|value| value as u32);
            manager
                .add_gate(&command, timeout, retries)
                .map(|gate| json!({"__gate__": serde_json::to_value(&gate).unwrap_or(Value::Null)}))
        }
        "remove_gate" => {
            let index = arg_at(args, 0)
                .or_else(|| kwarg(kwargs, "index_1based").cloned())
                .and_then(|value| value.as_u64())
                .ok_or_else(|| "index must be an integer".to_owned())?
                as usize;
            manager.remove_gate(index).map(Value::String)
        }
        "clear_gates" => manager.clear_gates().map(|count| json!(count)),
        "wait_on" => {
            let pid = arg_at(args, 0)
                .or_else(|| kwarg(kwargs, "pid").cloned())
                .and_then(|value| value.as_u64())
                .and_then(|value| u32::try_from(value).ok())
                .ok_or_else(|| "pid must be a positive integer".to_owned())?;
            let reason = kw_string(kwargs, "reason").unwrap_or_default();
            manager
                .wait_on(pid, &reason)
                .map(|state| value_state(&state))
        }
        "wait_on_session" => {
            let session = arg_at(args, 0)
                .and_then(|value| value.as_str().map(str::to_owned))
                .or_else(|| kw_string(kwargs, "session_id"))
                .unwrap_or_default();
            let reason = kw_string(kwargs, "reason").unwrap_or_default();
            manager
                .wait_on_session(&session, &reason)
                .map(|state| value_state(&state))
        }
        "wait_for_seconds" => {
            let seconds = arg_at(args, 0)
                .or_else(|| kwarg(kwargs, "seconds").cloned())
                .and_then(|value| value.as_u64())
                .ok_or_else(|| "seconds must be a positive integer".to_owned())?;
            let reason = kw_string(kwargs, "reason").unwrap_or_default();
            let on_delegations = kwarg(kwargs, "on_delegations")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            manager
                .wait_for_seconds(seconds, &reason, on_delegations)
                .map(|state| value_state(&state))
        }
        "stop_waiting" => Ok(json!(manager.stop_waiting())),
        "is_waiting" => Ok(json!(manager.is_waiting())),
        "goal_blocks_loop_tick" => Ok(json!(manager.goal_blocks_loop_tick())),
        "evaluate_after_turn" | "command" => {
            Err(format!("{call} is not supported by this gateway port"))
        }
        other => Err(format!("unknown goal call: {other}")),
    })();
    match result {
        Ok(value_ok) => value = value_ok,
        Err(message) => {
            out_error = Some(json!({"type": error_type(&message), "message": message}));
        }
    }
    let state = state_json(manager.state());
    if let Some(error) = out_error {
        return (state, Value::Null, Some(error));
    }
    (state, value, None)
}

fn loop_value(
    mut manager: LoopManager,
    call: &str,
    args: &[Value],
    kwargs: &Map<String, Value>,
) -> (Value, Value, Option<Value>) {
    let result: Result<Value, String> = match call {
        "state" => Ok(Value::Null),
        "set" => {
            let prompt = arg_at(args, 0)
                .and_then(|value| value.as_str().map(str::to_owned))
                .or_else(|| kw_string(kwargs, "prompt"))
                .unwrap_or_default();
            let interval = kwarg(kwargs, "interval_seconds").and_then(|value| value.as_i64());
            let times = kwarg(kwargs, "times").and_then(Value::as_u64).unwrap_or(0) as usize;
            let until = kw_string(kwargs, "until").unwrap_or_default();
            let route = kwarg(kwargs, "route")
                .and_then(Value::as_object)
                .map(|object| {
                    object
                        .iter()
                        .filter_map(|(key, value)| {
                            value.as_str().map(|text| (key.clone(), text.to_owned()))
                        })
                        .collect::<BTreeMap<String, String>>()
                });
            let forever = kw_bool(kwargs, "forever", false);
            let later = kw_bool(kwargs, "later", false);
            manager
                .set(
                    &prompt,
                    interval,
                    times,
                    &until,
                    route.as_ref(),
                    forever,
                    later,
                )
                .map(|state| value_state(&state))
        }
        "pause" => {
            let reason = kw_string(kwargs, "reason")
                .or_else(|| arg_at(args, 0).and_then(|value| value.as_str().map(str::to_owned)))
                .unwrap_or_else(|| "user-paused".to_owned());
            Ok(manager
                .pause(&reason)
                .map_or(Value::Null, |state| value_state(&state)))
        }
        "resume" => Ok(manager
            .resume()
            .map_or(Value::Null, |state| value_state(&state))),
        "clear" => Ok(json!(manager.clear())),
        "fire_tick" => Ok(manager.fire_tick().map_or(Value::Null, Value::String)),
        "abandon_tick" => {
            let _ = manager.abandon_tick();
            Ok(Value::Null)
        }
        "complete_tick" => {
            let response = arg_at(args, 0)
                .and_then(|value| value.as_str().map(str::to_owned))
                .or_else(|| kw_string(kwargs, "last_response"))
                .unwrap_or_default();
            let decision: LoopTickDecision =
                manager.complete_tick(&response, &UnavailableGoalJudge);
            Ok(decision.to_json())
        }
        other => Err(format!("unknown loop call: {other}")),
    };
    if let Err(message) = result {
        let state = state_json(manager.state());
        return (
            state,
            Value::Null,
            Some(json!({"type": error_type(&message), "message": message})),
        );
    }
    let value = result.unwrap_or(Value::Null);
    (state_json(manager.state()), value, None)
}

fn heartbeat_value(
    mut manager: HeartbeatManager,
    call: &str,
    args: &[Value],
    kwargs: &Map<String, Value>,
) -> (Value, Value, Option<Value>) {
    let result: Result<Value, String> = (|| match call {
        "state" => Ok(Value::Null),
        "set" => {
            let prompt = arg_at(args, 0)
                .and_then(|value| value.as_str().map(str::to_owned))
                .or_else(|| kw_string(kwargs, "prompt"))
                .unwrap_or_default();
            let interval = arg_at(args, 1)
                .or_else(|| kwarg(kwargs, "interval_seconds").cloned())
                .and_then(|value| value.as_i64())
                .ok_or_else(|| "interval_seconds must be an integer".to_owned())?;
            manager
                .set(&prompt, interval)
                .map(|state| value_state(&state))
        }
        "pause" => Ok(manager
            .pause()
            .map_or(Value::Null, |state| value_state(&state))),
        "resume" => Ok(manager
            .resume()
            .map_or(Value::Null, |state| value_state(&state))),
        "clear" => Ok(json!(manager.clear())),
        "due_prompt" => {
            let now = kwarg(kwargs, "now").and_then(Value::as_f64);
            Ok(manager.due_prompt(now).map_or(Value::Null, Value::String))
        }
        "abandon_fire" => Ok(json!(manager.abandon_fire())),
        other => Err(format!("unknown heartbeat call: {other}")),
    })();
    match result {
        Ok(value) => (state_json(manager.state()), value, None),
        Err(message) => (
            state_json(manager.state()),
            Value::Null,
            Some(json!({"type": error_type(&message), "message": message})),
        ),
    }
}

pub(crate) async fn automation(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let session_id = param_string(params, "session_id");
    let kind = param_string(params, "kind");
    let call = param_string(params, "call");
    if session_id.is_empty() {
        return Err(refusal("invalid_params"));
    }
    let allowed = match kind.as_str() {
        "goal" => GOAL_CALLS,
        "loop" => LOOP_CALLS,
        "heartbeat" => HEARTBEAT_CALLS,
        _ => return Err(refusal("invalid_params")),
    };
    if !allowed.contains(&call.as_str()) {
        return Err(refusal("invalid_params"));
    }
    let args = match params.get("args") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => return Err(refusal("invalid_params")),
    };
    let kwargs = match params.get("kwargs") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(map)) => {
            if map.keys().any(|key| key.starts_with('_')) {
                return Err(refusal("invalid_params"));
            }
            map.clone()
        }
        Some(_) => return Err(refusal("invalid_params")),
    };
    if server.live_session(&session_id).is_none() {
        return Err(refusal_detail("not_found", "not_found", None, None));
    }
    let read = matches!(call.as_str(), "state" | "is_waiting" | "goal_blocks_tick");
    let before = if read {
        let goal = server.load_goal_state_public(&session_id).await;
        let loop_state = server.load_loop_state_public(&session_id).await;
        let heartbeat = server.load_heartbeat_state_public(&session_id).await;
        Some((goal, loop_state, heartbeat))
    } else {
        None
    };
    let (state, value, error) = match kind.as_str() {
        "goal" => {
            let manager = server.goal_manager_public(&session_id);
            let (state, value, error) = goal_value(manager, &call, &args, &kwargs);
            if call == "goal_blocks_loop_tick" {
                // The goal's barrier read may clear a satisfied wait barrier (persisted via manager).
            }
            (state, value, error)
        }
        "loop" => {
            if call == "goal_blocks_tick" {
                let mut goal = server.goal_manager_public(&session_id);
                let blocked = goal.goal_blocks_loop_tick();
                let manager = server.loop_manager_public(&session_id);
                (state_json(manager.state()), json!(blocked), None)
            } else {
                let manager = server.loop_manager_public(&session_id);
                loop_value(manager, &call, &args, &kwargs)
            }
        }
        "heartbeat" => {
            let manager = server.heartbeat_manager_public(&session_id);
            heartbeat_value(manager, &call, &args, &kwargs)
        }
        _ => unreachable!(),
    };
    let changed = match before {
        Some((goal, loop_state, heartbeat)) => {
            let after = (
                server.load_goal_state_public(&session_id).await,
                server.load_loop_state_public(&session_id).await,
                server.load_heartbeat_state_public(&session_id).await,
            );
            after.0 != goal || after.1 != loop_state || after.2 != heartbeat
        }
        None => true,
    };
    if changed {
        server.publish_control_update_public(&session_id).await;
    }
    let mut payload = Map::new();
    payload.insert("state".to_owned(), state);
    payload.insert("value".to_owned(), value);
    if let Some(error) = error {
        payload.insert("error".to_owned(), error);
    }
    Ok(Value::Object(payload))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_prompt_cache_projection_checks_route_and_generation() {
        let event = hermes_providers::prompt_cache_lifecycle::CacheEvent {
            route: (
                "anthropic".into(),
                "https://api.anthropic.com".into(),
                "claude-opus-4-7".into(),
            ),
            destination: (
                "anthropic".into(),
                "https://api.anthropic.com".into(),
                "claude-opus-4-7".into(),
            ),
            route_class: "anthropic_spec".into(),
            requested_ttl: Some("1h".into()),
            sent_at: 1_000.0,
            read_tokens: 0,
            write_tokens: 4_800,
            tier: Some("1h".into()),
            confidence: "declared".into(),
            reason: "anthropic_requested".into(),
            coverage: std::collections::BTreeMap::from([("1h".to_owned(), 4_600.0)]),
            guaranteed_until: Some(4_600.0),
            estimated_until: Some(4_600.0),
            session_id: "s1".into(),
            generation: Some(0),
            upstream: None,
        };
        let mut metadata = hermes_sqlite::SessionExportMetadata {
            provider: Some("anthropic".into()),
            billing_base_url: Some("https://api.anthropic.com".into()),
            model: Some("claude-opus-4-7".into()),
            prompt_cache_clock: Some(
                hermes_providers::prompt_cache_lifecycle::clock::event_to_json(&event),
            ),
            prompt_cache_generation: 0,
            ..hermes_sqlite::SessionExportMetadata::default()
        };
        let payload =
            stored_prompt_cache_payload(Some(&metadata), "s1", "anthropic", "", "claude-opus-4-7");
        assert_eq!(payload["tier"], "1h");
        assert_eq!(payload["confidence"], "declared");
        assert_eq!(payload["guaranteed_until"], 4_600.0);
        // Model switch invalidates the stored clock.
        metadata.model = Some("switched".into());
        let moved = stored_prompt_cache_payload(Some(&metadata), "s1", "anthropic", "", "switched");
        assert_eq!(moved["confidence"], "unknown");
        assert_eq!(moved["reason"], "route_changed");
        // Compaction increments the generation and invalidates the saved window.
        metadata.model = Some("claude-opus-4-7".into());
        metadata.prompt_cache_generation = 1;
        let compacted =
            stored_prompt_cache_payload(Some(&metadata), "s1", "anthropic", "", "claude-opus-4-7");
        assert_eq!(compacted["confidence"], "unknown");
        assert_eq!(compacted["reason"], "compacted");
        assert!(stored_prompt_cache_payload(None, "s1", "p", "", "m").is_null());
    }

    #[test]
    fn agentless_projection_derives_tier_pending_warming_off_and_learned_flags() {
        let event = hermes_providers::prompt_cache_lifecycle::CacheEvent {
            route: (
                "anthropic".into(),
                "https://api.anthropic.com".into(),
                "claude-opus-4-7".into(),
            ),
            destination: (
                "anthropic".into(),
                "https://api.anthropic.com".into(),
                "claude-opus-4-7".into(),
            ),
            route_class: "anthropic_spec".into(),
            requested_ttl: Some("5m".into()),
            sent_at: 1_000.0,
            read_tokens: 0,
            write_tokens: 4_800,
            tier: Some("5m".into()),
            confidence: "declared".into(),
            reason: "anthropic_requested".into(),
            coverage: std::collections::BTreeMap::from([("5m".to_owned(), 1_300.0)]),
            guaranteed_until: Some(1_300.0),
            estimated_until: Some(1_300.0),
            session_id: "agentless-flags".into(),
            generation: Some(0),
            upstream: None,
        };
        let mut metadata = hermes_sqlite::SessionExportMetadata {
            provider: Some("anthropic".into()),
            billing_base_url: Some("https://api.anthropic.com".into()),
            model: Some("claude-opus-4-7".into()),
            source: Some("cli".into()),
            prompt_cache_clock: Some(
                hermes_providers::prompt_cache_lifecycle::clock::event_to_json(&event),
            ),
            prompt_cache_generation: 0,
            ..hermes_sqlite::SessionExportMetadata::default()
        };
        let auto = stored_prompt_cache_payload_with(
            Some(&metadata),
            "agentless-flags",
            "anthropic",
            "",
            "claude-opus-4-7",
            hermes_config::model::CacheTtl::Auto,
            None,
            Some(1_100.0),
        );
        assert_eq!(auto["tier_pending"], true);
        assert_eq!(auto["warming_off"], false);
        let pinned = stored_prompt_cache_payload_with(
            Some(&metadata),
            "agentless-flags",
            "anthropic",
            "",
            "claude-opus-4-7",
            hermes_config::model::CacheTtl::FiveMinutes,
            None,
            Some(1_100.0),
        );
        assert_eq!(pinned["tier_pending"], false);
        metadata.source = Some("api_server".into());
        // Machine-paced auto sessions never enter the adaptive start tier.
        let machine = stored_prompt_cache_payload_with(
            Some(&metadata),
            "agentless-flags",
            "anthropic",
            "",
            "claude-opus-4-7",
            hermes_config::model::CacheTtl::Auto,
            Some(Path::new("/definitely/missing/store.json")),
            Some(1_100.0),
        );
        assert_eq!(machine["tier_pending"], false);
        // Learned rule display from the route store.
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("prompt_cache_routes.json");
        hermes_providers::prompt_cache_lifecycle::routes::observe_at(
            &store,
            "anthropic",
            "https://api.anthropic.com",
            "claude-opus-4-7",
            true,
            100,
            0,
            Some(5.0),
            Some(300.0),
            900.0,
            false,
            "sess-hit",
        );
        hermes_providers::prompt_cache_lifecycle::routes::observe_at(
            &store,
            "anthropic",
            "https://api.anthropic.com",
            "claude-opus-4-7",
            true,
            0,
            0,
            Some(10.0),
            Some(300.0),
            1_000.0,
            false,
            "sess-miss-a",
        );
        hermes_providers::prompt_cache_lifecycle::routes::observe_at(
            &store,
            "anthropic",
            "https://api.anthropic.com",
            "claude-opus-4-7",
            true,
            0,
            0,
            Some(12.0),
            Some(300.0),
            1_001.0,
            false,
            "sess-miss-b",
        );
        metadata.source = Some("cli".into());
        let learned = stored_prompt_cache_payload_with(
            Some(&metadata),
            "agentless-flags",
            "anthropic",
            "",
            "claude-opus-4-7",
            hermes_config::model::CacheTtl::Auto,
            Some(&store),
            Some(1_100.0),
        );
        assert_eq!(learned["learned"], "short-lived");
    }

    #[test]
    fn session_context_files_projection_reads_workspace_and_soul() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("profile");
        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("AGENTS.md"), "rules").unwrap();
        std::fs::write(root.join("SOUL.md"), "identity").unwrap();
        let files = session_context_file_sources(&root, &workspace.display().to_string(), 200_000);
        let labels: Vec<&str> = files
            .iter()
            .filter_map(|file| file["label"].as_str())
            .collect();
        assert!(labels.contains(&"AGENTS.md"), "{files:?}");
        assert!(labels.contains(&"SOUL.md"), "{files:?}");
        let empty = session_context_file_sources(&root, "", 200_000);
        assert_eq!(empty.len(), 1);
        assert_eq!(empty[0]["label"], "SOUL.md");
    }
}
