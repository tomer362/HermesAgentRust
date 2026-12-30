//! Delegation pause/status and durable session handoff RPCs (`delegation.*`, `handoff.*`).

use std::path::Path;

use hermes_config::delegation::DelegationConfig;
use serde_json::{Map, Value, json};

use crate::host;
use crate::protocol::{RpcError, refusal, refusal_detail};

fn param_string(params: &Map<String, Value>, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned()
}

fn check_profile(server: &crate::RpcServer, params: &Map<String, Value>) -> Result<(), RpcError> {
    let profile = param_string(params, "profile");
    if !profile.is_empty() && !host::profile_matches(server.profile_root(), &profile) {
        return Err(refusal("profile_mismatch"));
    }
    Ok(())
}

pub(crate) async fn delegation_status(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    check_profile(server, params)?;
    let active = server
        .subagent_registry()
        .map(|registry| registry.list_active_snapshot())
        .unwrap_or_default();
    let root = profile_root(server, params)?;
    let config = tokio::task::spawn_blocking(move || {
        let raw = hermes_config::profile_config::read_config(&root).unwrap_or_default();
        DelegationConfig::parse_for_profile(&root, &raw).unwrap_or_default()
    })
    .await
    .map_err(|error| RpcError::new(5000, error.to_string()))?;
    Ok(json!({
        "active": active,
        "paused": server.delegation_paused_public(),
        "max_spawn_depth": config.max_spawn_depth,
        "max_concurrent_children": config.max_concurrent_children,
    }))
}

fn profile_root(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<std::path::PathBuf, RpcError> {
    let profile = param_string(params, "profile");
    host::resolve_profile_root(server.profile_root(), &profile).ok_or_else(|| {
        refusal_detail(
            "profile_mismatch",
            "profile_mismatch",
            Some("profile"),
            None,
        )
    })
}

pub(crate) async fn delegation_pause(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    check_profile(server, params)?;
    let paused = match params.get("paused") {
        None => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(refusal("invalid_params")),
    };
    server.set_delegation_paused_public(paused);
    Ok(json!({"paused": paused}))
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Null => false,
    }
}

fn platform_block<'a>(config: &'a Value, platform: &str) -> Option<&'a Value> {
    let lookup = |section: Option<&'a Value>| {
        section
            .and_then(Value::as_object)
            .and_then(|object| object.get(platform))
    };
    lookup(config.get("platforms"))
        .or_else(|| {
            lookup(
                config
                    .get("gateway")
                    .and_then(|gateway| gateway.get("platforms")),
            )
        })
        .or_else(|| lookup(config.get("gateway")))
        .or_else(|| lookup(Some(config)))
}

fn home_from_block(block: &Value) -> Option<(String, String)> {
    let text = |value: &Value| match value {
        Value::String(text) => {
            let trimmed = text.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    };
    let object = block.as_object();
    let extra = object
        .and_then(|object| object.get("extra"))
        .and_then(Value::as_object);
    let name = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("Home")
            .to_owned()
    };
    if let Some(home) = object
        .and_then(|object| object.get("home_channel"))
        .filter(|value| !value.is_null())
    {
        if let Some(chat_id) = text(home) {
            return Some((chat_id, "Home".to_owned()));
        }
        if let Some(home_object) = home.as_object() {
            let chat_id = ["chat_id", "id", "chat"]
                .iter()
                .find_map(|key| home_object.get(*key).and_then(text))?;
            return Some((chat_id, name(home_object.get("name"))));
        }
    }
    let sources: Vec<&Map<String, Value>> = object.into_iter().chain(extra).collect();
    for source in sources {
        let chat_id = ["home_chat_id", "home_channel_id", "home_channel"]
            .iter()
            .find_map(|key| source.get(*key).and_then(text));
        if let Some(chat_id) = chat_id {
            let home_name = source
                .get("home_channel_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .unwrap_or("Home")
                .to_owned();
            return Some((chat_id, home_name));
        }
    }
    None
}

fn resolve_destination(profile_root: &Path, platform: &str) -> Result<String, RpcError> {
    if !hermes_config::profile_channels::PLATFORM_IDS.contains(&platform) {
        return Err(refusal_detail(
            "invalid_params",
            format!("unknown platform '{platform}'"),
            Some("platform"),
            None,
        ));
    }
    let raw = hermes_config::profile_config::read_config(profile_root).unwrap_or_default();
    let merged = hermes_config::document::merged_config(&raw).unwrap_or(Value::Null);
    let Some(block) = platform_block(&merged, platform) else {
        return Err(refusal_detail(
            "invalid_params",
            format!("platform '{platform}' is not configured/enabled in the gateway"),
            Some("platform"),
            None,
        ));
    };
    let enabled = block.get("enabled").is_some_and(truthy);
    if !enabled {
        return Err(refusal_detail(
            "invalid_params",
            format!("platform '{platform}' is not configured/enabled in the gateway"),
            Some("platform"),
            None,
        ));
    }
    let Some((_chat_id, home_name)) = home_from_block(block) else {
        return Err(refusal_detail(
            "invalid_params",
            format!(
                "no home channel configured for {platform}; set one with /sethome on the destination chat first"
            ),
            Some("platform"),
            None,
        ));
    };
    Ok(home_name)
}

fn running(session: &std::sync::Arc<crate::server::LiveSession>) -> bool {
    session
        .state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .running
}

pub(crate) async fn handoff_request(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    check_profile(server, params)?;
    let session_id = param_string(params, "session_id");
    if session_id.is_empty() {
        return Err(refusal("invalid_params"));
    }
    let Some(session) = server.live_session(&session_id) else {
        return Err(refusal_detail("not_found", "not_found", None, None));
    };
    if running(&session) {
        return Err(refusal_detail(
            "session_busy",
            "session busy — wait for the current turn to finish, then retry the handoff",
            None,
            None,
        ));
    }
    let platform = param_string(params, "platform").to_ascii_lowercase();
    if platform.is_empty() {
        return Err(refusal_detail(
            "invalid_params",
            "platform required",
            Some("platform"),
            None,
        ));
    }
    let root = server.profile_root().to_path_buf();
    let platform_for_task = platform.clone();
    let home_name =
        tokio::task::spawn_blocking(move || resolve_destination(&root, &platform_for_task))
            .await
            .map_err(|error| RpcError::new(5007, error.to_string()))??;
    let queued = hermes_sqlite::request_session_handoff(
        server.profile_root().to_path_buf(),
        session.id.clone(),
        platform.clone(),
    )
    .await
    .map_err(|error| RpcError::new(5007, error.to_string()))?;
    if !queued {
        return Err(refusal_detail(
            "session_busy",
            "a handoff of this session is already in flight; wait for it to settle",
            Some("handoff"),
            None,
        ));
    }
    Ok(json!({
        "queued": true,
        "session_key": session.id,
        "platform": platform,
        "home_name": home_name,
    }))
}

pub(crate) async fn handoff_state(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    check_profile(server, params)?;
    let session_id = param_string(params, "session_id");
    if session_id.is_empty() {
        return Err(refusal("invalid_params"));
    }
    let (session_key, _) = server.resolve_target(&session_id).await?;
    let (state, platform, error) =
        hermes_sqlite::session_handoff_state(server.profile_root().to_path_buf(), session_key)
            .await
            .map_err(|error| RpcError::new(5007, error.to_string()))?;
    Ok(json!({
        "state": state,
        "platform": platform,
        "error": error,
    }))
}

pub(crate) async fn handoff_fail(
    server: &crate::RpcServer,
    params: &Map<String, Value>,
) -> Result<Value, RpcError> {
    check_profile(server, params)?;
    let session_id = param_string(params, "session_id");
    if session_id.is_empty() {
        return Err(refusal("invalid_params"));
    }
    let error = match params.get("error") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(_) => return Err(refusal("invalid_params")),
    };
    let reason: String = error.trim().chars().take(500).collect();
    let reason = if reason.trim().is_empty() {
        "handoff failed".to_owned()
    } else {
        reason
    };
    let (session_key, live) = server.resolve_target(&session_id).await?;
    if live.is_none() && session_key != session_id {
        return Err(refusal_detail("not_found", "not_found", None, None));
    }
    let root = server.profile_root().to_path_buf();
    let id_for_task = session_key.clone();
    let failed = hermes_sqlite::fail_session_handoff(root.clone(), id_for_task, reason)
        .await
        .map_err(|error| RpcError::new(5007, error.to_string()))?;
    let state = if failed {
        "failed".to_owned()
    } else {
        let (state, _, _) = hermes_sqlite::session_handoff_state(root, session_key)
            .await
            .map_err(|error| RpcError::new(5007, error.to_string()))?;
        state
    };
    Ok(json!({"failed": failed, "state": state}))
}
