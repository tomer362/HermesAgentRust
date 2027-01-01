//! Tool enable/disable and reload RPCs (`tools.show`, `tools.configure`, `reload.env`,
//! `reload.mcp`).
//!
//! `tools.configure` persists toolset pins and `mcp_servers.<server>.tools.exclude` edits into
//! the authoritative profile's `config.yaml` under the server's profile write lock; live
//! sessions stay authoritative for profile scope. `reload.mcp` honours the prompt-cache
//! confirmation gate, computes the MCP revision and reports the active session's policy
//! generation. `reload.env` re-reads the profile's `.env` into a per-profile snapshot and
//! reports how many keys changed since the prior read.

use std::path::Path;

use hermes_config::document::{self, get_path, merged_config, set_text};
use hermes_config::profile_config::{read_config, write_config_text};
use hermes_tools::mcp::manage;
use hermes_tools::registry::{self, Toolset};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::host;
use crate::protocol::{RpcError, refusal, refusal_detail};

const E_ACTION: i32 = 4017;
const E_NAMES: i32 = 4018;
const E_RELOAD_ENV: i32 = 5015;
const E_MCP_RELOAD: i32 = 5019;
const CONFIRM_MESSAGE: &str = "⚠️  /reload mcp invalidates the prompt cache (next message re-sends full input tokens). Reply `/reload mcp now` to proceed, or `/reload mcp always` to proceed and silence this prompt permanently.";

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_default()
}

fn truthy(params: &Map<String, Value>, key: &str, default: bool) -> bool {
    match params.get(key) {
        None | Some(Value::Null) => default,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => {
            !text.trim().is_empty()
                && !matches!(
                    text.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "no" | "off"
                )
        }
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn flat_description(definition: &Value) -> String {
    let raw = definition
        .pointer("/function/description")
        .or_else(|| definition.get("description"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .lines()
        .next()
        .unwrap_or("")
        .trim();
    if let Some(index) = raw.find(". ") {
        raw[..=index].to_owned()
    } else {
        raw.to_owned()
    }
}

fn enabled_toolsets_for_raw(raw: &str, platform: &str) -> Vec<String> {
    crate::server::enabled_toolset_names(raw, platform)
}

fn resolve_toolsets(names: &[String]) -> Vec<Toolset> {
    let mut toolsets = Vec::new();
    for name in names {
        if matches!(name.as_str(), "all" | "*") {
            for toolset in hermes_tools::registry::TOOLSETS {
                if !toolsets.contains(toolset) {
                    toolsets.push(*toolset);
                }
            }
        } else if let Some(toolset) = Toolset::from_name(name) {
            if !toolsets.contains(&toolset) {
                toolsets.push(toolset);
            }
        } else {
            let parts = hermes_tools::toolset_scope::tool_names_for_toolset(name);
            if !parts.is_empty() {
                for tool in parts {
                    if let Some(entry) = registry::lookup(tool)
                        && let Some(toolset) = entry.toolset
                        && !toolsets.contains(&toolset)
                    {
                        toolsets.push(toolset);
                    }
                }
            }
        }
    }
    toolsets
}

pub(crate) async fn show(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let session_id = param_string(params, "session_id");
    let (platform, cwd, root) = if !session_id.is_empty()
        && let Some(session) = server.live_session(&session_id)
    {
        let state = session
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            state.source.clone(),
            state.cwd.clone(),
            server.profile_root().to_path_buf(),
        )
    } else {
        (
            "tui".to_owned(),
            crate::server::default_cwd(),
            server.profile_root().to_path_buf(),
        )
    };
    let root_for_task = root.clone();
    let raw = tokio::task::spawn_blocking(move || read_config(&root_for_task).unwrap_or_default())
        .await
        .map_err(|error| RpcError::new(5000, error.to_string()))?;
    let mut enabled_names = enabled_toolsets_for_raw(&raw, &platform);
    let disabled = hermes_tools::toolset_scope::DisabledToolsets::load(&raw);
    let has_onboarding_record = !session_id.is_empty()
        && hermes_tools::setup_beat::load_record(&root, &session_id).is_some();
    enabled_names = hermes_tools::toolset_scope::apply_session_toolset_folds(
        enabled_names,
        &platform,
        &disabled,
        has_onboarding_record,
    );
    let toolsets = resolve_toolsets(&enabled_names);
    let definitions = tokio::task::spawn_blocking(move || {
        let workspace =
            hermes_tools::workspace::Workspace::open(Path::new(&cwd), &root.join("state")).ok();
        let dispatcher = hermes_tools::dispatcher::Tools::new(false, &toolsets, workspace, &root);
        dispatcher.definitions().unwrap_or_default()
    })
    .await
    .map_err(|error| RpcError::new(5000, error.to_string()))?;
    let mut rows: Vec<(String, String, String)> = Vec::new();
    for definition in &definitions {
        let name = definition
            .pointer("/function/name")
            .or_else(|| definition.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if name.is_empty() {
            continue;
        }
        let toolset = registry::toolset_of(&name).unwrap_or("unknown").to_owned();
        let description = flat_description(definition);
        rows.push((toolset, name, description));
    }
    rows.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.1.cmp(&right.1)));
    let total = rows.len();
    let mut sections: Vec<Value> = Vec::new();
    for (toolset, name, description) in rows {
        let entry = json!({"name": name, "description": description});
        if let Some(section) = sections
            .iter_mut()
            .find(|section| section.get("name").and_then(Value::as_str) == Some(toolset.as_str()))
        {
            if let Some(tools) = section.get_mut("tools").and_then(Value::as_array_mut) {
                tools.push(entry);
            }
        } else {
            sections.push(json!({"name": toolset, "tools": [entry]}));
        }
    }
    sections.sort_by(|left, right| {
        left.get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .cmp(right.get("name").and_then(Value::as_str).unwrap_or(""))
    });
    Ok(json!({"sections": sections, "total": total}))
}

fn clean_names(values: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for value in values {
        let Some(text) = value.as_str() else {
            continue;
        };
        let text = text.trim();
        if !text.is_empty() && !out.iter().any(|name| name == text) {
            out.push(text.to_owned());
        }
    }
    out
}

fn edit_config(
    profile_root: &Path,
    edit: impl FnOnce(&str) -> Result<String, String>,
) -> Result<(), String> {
    let raw = read_config(profile_root).map_err(|error| format!("{error:#}"))?;
    let updated = edit(raw.trim_start_matches('\u{feff}'))?;
    write_config_text(profile_root, &updated).map_err(|error| format!("{error:#}"))
}

fn is_known_toolset(name: &str) -> bool {
    Toolset::from_name(name).is_some()
        || !hermes_tools::toolset_scope::tool_names_for_toolset(name).is_empty()
        || matches!(name, "hermes" | "hermes-cli")
}

pub(crate) async fn configure(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let session_id = param_string(params, "session_id");
    let session = if session_id.is_empty() {
        None
    } else {
        let live = server.live_session(&session_id).ok_or_else(|| {
            refusal_detail("not_found", "session not found", Some("session_id"), None)
        })?;
        let running = live
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .running;
        if running {
            return Err(RpcError::new(
                4009,
                "session busy — wait for the current turn to finish",
            ));
        }
        Some(live)
    };
    let profile = param_string(params, "profile");
    let root = if session.is_some() {
        server.profile_root().to_path_buf()
    } else {
        host::resolve_profile_root(server.profile_root(), &profile).ok_or_else(|| {
            refusal_detail(
                "profile_mismatch",
                "profile_mismatch",
                Some("profile"),
                None,
            )
        })?
    };
    let action = param_string(params, "action").to_ascii_lowercase();
    if !matches!(action.as_str(), "enable" | "disable") {
        return Err(RpcError::new(
            E_ACTION,
            format!("unknown tools action: {action}"),
        ));
    }
    let names = params
        .get("names")
        .and_then(Value::as_array)
        .map(|items| clean_names(items))
        .unwrap_or_default();
    if names.is_empty() {
        return Err(RpcError::new(E_NAMES, "names required"));
    }
    let enable = action == "enable";
    let mut unknown: Vec<String> = Vec::new();
    let mut missing_servers: Vec<String> = Vec::new();
    let mut toolset_targets: Vec<String> = Vec::new();
    let mut mcp_targets: Vec<String> = Vec::new();
    for name in &names {
        if name.contains(':') {
            mcp_targets.push(name.clone());
        } else if is_known_toolset(name) {
            toolset_targets.push(name.clone());
        } else {
            unknown.push(name.clone());
        }
    }
    let _guard = server.profile_write_lock();
    let configured = manage::configured_servers(&root);
    for target in &mcp_targets {
        let server_name = target
            .split_once(':')
            .map(|(server, _)| server)
            .unwrap_or("");
        if !configured.contains_key(server_name)
            && !missing_servers.contains(&server_name.to_owned())
        {
            missing_servers.push(server_name.to_owned());
        }
    }
    let mut mcp_changes: Vec<(String, String)> = Vec::new();
    for target in &mcp_targets {
        let Some((server, tool)) = target.split_once(':') else {
            continue;
        };
        if configured.contains_key(server) {
            mcp_changes.push((server.to_owned(), tool.to_owned()));
        }
    }
    let toolset_changes = toolset_targets.clone();
    let root_for_edit = root.clone();
    let raw_before = read_config(&root).unwrap_or_default();
    let current_enabled = enabled_toolsets_for_raw(&raw_before, "cli");
    let mut next_enabled = current_enabled.clone();
    for target in &toolset_changes {
        if enable {
            if !next_enabled.contains(target) {
                next_enabled.push(target.clone());
            }
        } else {
            next_enabled.retain(|name| name != target);
        }
    }
    let edit_result: Result<(), String> = edit_config(&root_for_edit, |raw| {
        let mut updated = raw.to_owned();
        if !toolset_changes.is_empty() {
            let value = Value::Array(next_enabled.iter().map(|name| json!(name)).collect());
            updated = set_text(&updated, "platform_toolsets.cli", &value, true)
                .map_err(|error| format!("{error:#}"))?;
        }
        if !mcp_changes.is_empty() {
            let parsed = document::parse_document(&updated).unwrap_or_else(|_| json!({}));
            let mut servers = parsed
                .get("mcp_servers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            for (server_name, tool) in &mcp_changes {
                let Some(entry) = servers.get_mut(server_name).and_then(Value::as_object_mut)
                else {
                    continue;
                };
                let tools = entry.entry("tools".to_owned()).or_insert_with(|| json!({}));
                if !tools.is_object() {
                    *tools = json!({});
                }
                let tools_object = tools.as_object_mut().expect("object inserted");
                let excluded = tools_object
                    .entry("exclude".to_owned())
                    .or_insert_with(|| json!([]));
                if !excluded.is_array() {
                    *excluded = json!([]);
                }
                let items = excluded.as_array_mut().expect("array");
                if enable {
                    items.retain(|item| item.as_str() != Some(tool.as_str()));
                } else if !items
                    .iter()
                    .any(|item| item.as_str() == Some(tool.as_str()))
                {
                    items.push(json!(tool));
                }
                if items.is_empty() {
                    tools_object.remove("exclude");
                }
            }
            updated = set_text(&updated, "mcp_servers", &Value::Object(servers), true)
                .map_err(|error| format!("{error:#}"))?;
        }
        Ok(updated)
    });
    if let Err(error) = edit_result {
        return Err(RpcError::new(
            5000,
            format!("tools.configure failed: {error}"),
        ));
    }
    let raw_after = read_config(&root).unwrap_or_default();
    let mut enabled_after = enabled_toolsets_for_raw(&raw_after, "cli");
    enabled_after.sort();
    enabled_after.dedup();
    let mut changed: Vec<String> = Vec::new();
    for target in &names {
        if unknown.contains(target) {
            continue;
        }
        if let Some((server, _)) = target.split_once(':')
            && missing_servers.iter().any(|name| name == server)
        {
            continue;
        }
        changed.push(target.clone());
    }
    let mut info = Value::Null;
    if let Some(session) = session.as_ref() {
        let state = session
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let value = server.session_info(&session.id, &state);
        server.emit(&session.id, "session.info", Some(value.clone()));
        info = value;
    }
    Ok(json!({
        "changed": changed,
        "enabled_toolsets": enabled_after,
        "info": info,
        "missing_servers": missing_servers,
        "reset": session.is_some(),
        "unknown": unknown,
    }))
}

pub(crate) async fn reload_env(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let session_id = param_string(params, "session_id");
    if session_id.is_empty() {
        return Err(refusal_detail(
            "invalid_params",
            "invalid_params",
            Some("session_id"),
            None,
        ));
    }
    let profile = param_string(params, "profile");
    if !profile.is_empty() && !host::profile_matches(server.profile_root(), &profile) {
        return Err(refusal("profile_mismatch"));
    }
    if server.live_session(&session_id).is_none() {
        return Err(refusal("not_found"));
    }
    let root = server.profile_root().to_path_buf();
    let values = tokio::task::spawn_blocking(move || {
        hermes_config::env_file::read_profile_env(&root).map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| RpcError::new(E_RELOAD_ENV, error.to_string()))?
    .map_err(|error| RpcError::new(E_RELOAD_ENV, error))?;
    let updated = server.update_env_snapshot(server.profile_root(), &values);
    Ok(json!({"updated": updated}))
}

fn mcp_rev(root: &Path) -> String {
    let raw = read_config(root).unwrap_or_default();
    let parsed =
        document::parse_document(raw.trim_start_matches('\u{feff}')).unwrap_or(Value::Null);
    let mcp = parsed.get("mcp_servers").cloned().unwrap_or(Value::Null);
    let payload = serde_json::to_vec(&mcp).unwrap_or_default();
    let digest = Sha256::digest(&payload);
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn mcp_reload_confirm_required(root: &Path) -> bool {
    let raw = read_config(root).unwrap_or_default();
    let merged = merged_config(&raw).unwrap_or(Value::Null);
    get_path(&merged, "approvals.mcp_reload_confirm")
        .ok()
        .flatten()
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

pub(crate) async fn reload_mcp(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let root = server.profile_root().to_path_buf();
    let confirm = truthy(params, "confirm", false);
    if !confirm && mcp_reload_confirm_required(&root) {
        return Ok(json!({"status": "confirm_required", "message": CONFIRM_MESSAGE}));
    }
    let always = truthy(params, "always", false);
    if always {
        let _guard = server.profile_write_lock();
        edit_config(&root, |raw| {
            set_text(raw, "approvals.mcp_reload_confirm", &json!(false), true)
                .map_err(|error| format!("{error:#}"))
        })
        .map_err(|error| RpcError::new(E_MCP_RELOAD, error))?;
    }
    let loaded_rev = tokio::task::spawn_blocking(move || mcp_rev(&root))
        .await
        .map_err(|error| RpcError::new(E_MCP_RELOAD, error.to_string()))?;
    let session_id = param_string(params, "session_id");
    let live = if session_id.is_empty() {
        None
    } else {
        server.live_session(&session_id)
    };
    let configured = manage::configured_servers(server.profile_root());
    let mut enabled_servers: Vec<String> = configured
        .iter()
        .filter(|(_, entry)| manage::entry_enabled(entry))
        .map(|(name, _)| name.clone())
        .collect();
    enabled_servers.sort();
    let status = manage::status_for_profile(server.profile_root());
    let connected: Vec<String> = status
        .get("servers")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter(|row| row.get("connected").and_then(Value::as_bool) == Some(true))
                .filter_map(|row| row.get("name").and_then(Value::as_str).map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let unavailable: Vec<String> = enabled_servers
        .iter()
        .filter(|name| !connected.contains(name))
        .cloned()
        .collect();
    let mut result = Map::new();
    result.insert("status".to_owned(), json!("reloaded"));
    result.insert("loaded_rev".to_owned(), json!(loaded_rev));
    result.insert("unavailable".to_owned(), json!(unavailable));
    if let Some(session) = live {
        let running = session
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .running;
        if running {
            result.insert("session".to_owned(), json!("busy"));
        } else {
            result.insert("session".to_owned(), json!("applied"));
            result.insert("session_servers".to_owned(), json!(enabled_servers));
            let state = session
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            let info = server.session_info(&session.id, &state);
            server.emit(&session.id, "session.info", Some(info));
        }
    }
    Ok(Value::Object(result))
}
