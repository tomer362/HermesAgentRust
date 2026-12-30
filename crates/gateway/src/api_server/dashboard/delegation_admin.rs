//! Dashboard delegation routing routes (`/api/delegation/*`).
//!
//! Bounded port of `hermes_cli/web_routers/delegation.py`: reads the profile's selected
//! `delegation.backend`, the registered backend list (the native `default` backend only in this
//! port), the `model_map` / `profile_routes` route blocks and local profile names, and replaces
//! one backend block wholesale with the same validation, redacted `api_key` previews, stored-key
//! round-trip and comment-preserving config writes upstream performs. Plugin-registered
//! delegation backends remain an explicit gap in `DASHBOARD_PARITY.md`.

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{is_redacted_credential_preview, json_error, read_config, scope, state_write_lock};
use hermes_config::document;
use hermes_config::managed;

const DEFAULT_BACKEND: &str = "default";
const MODEL_MAP: &str = "model_map";
const PROFILE_ROUTES: &str = "profile_routes";
const OPTION_TEXT_KEYS: [&str; 6] = [
    "name",
    "description",
    "provider",
    "model",
    "base_url",
    "api_mode",
];
const ROUTE_KEYS: [&str; 11] = [
    "model",
    "provider",
    "base_url",
    "api_key",
    "api_mode",
    "request_overrides",
    "reasoning_effort",
    "service_tier",
    "fallback_providers",
    "profile",
    "label",
];
const REASONING_EFFORTS: [&str; 7] = ["minimal", "low", "medium", "high", "xhigh", "max", "ultra"];

type ApiResult = Result<Value, (StatusCode, String)>;

fn bad_request(message: impl Into<String>) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, message.into())
}

fn parse_config(raw: &str) -> Result<Value, String> {
    if raw.trim().is_empty() {
        Ok(json!({}))
    } else {
        document::parse_document(raw).map_err(|error| format!("{error:#}"))
    }
}

fn mapping<'a>(value: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    value.get(key).and_then(Value::as_object)
}

fn nonempty_text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

fn redacted_preview(value: &str) -> String {
    format!("«redacted:{}»", document::mask_secret(value))
}

fn redacted_options(options: &[Value]) -> Vec<Value> {
    options
        .iter()
        .filter_map(Value::as_object)
        .map(|entry| {
            let mut row = entry.clone();
            if let Some(key) = nonempty_text(row.get("api_key")) {
                let preview = redacted_preview(key);
                row.insert("api_key".to_owned(), Value::String(preview));
            }
            Value::Object(row)
        })
        .collect()
}

fn registered_backends() -> Vec<Value> {
    vec![json!({
        "name": DEFAULT_BACKEND,
        "label": "Default",
        "description": "Run delegated children on the delegation section or inherit the parent route.",
        "available": true,
        "reason": "",
        "route_keys": [],
        "builtin": true,
    })]
}

fn configured_backend(delegation: Option<&Map<String, Value>>) -> String {
    delegation
        .and_then(|section| nonempty_text(section.get("backend")))
        .map(|name| name.to_ascii_lowercase())
        .unwrap_or_else(|| DEFAULT_BACKEND.to_owned())
}

fn blocked_reason(backend: &str, backends: &[Value]) -> Value {
    if backend == DEFAULT_BACKEND {
        return Value::Null;
    }
    let available = backends.iter().any(|row| {
        row.get("name").and_then(Value::as_str) == Some(backend)
            && row.get("available").and_then(Value::as_bool) == Some(true)
    });
    if available {
        Value::Null
    } else {
        json!(format!(
            "Delegation backend '{backend}' is not installed: no enabled plugin provides it. Install or enable the plugin that does (`hermes plugins list`), or switch back to the default backend (`hermes config set delegation.backend default`)."
        ))
    }
}

fn routing_payload(state: &GatewayState, root: &std::path::Path) -> Result<Value, String> {
    let raw = read_config(root).map_err(|error| format!("{error:#}"))?;
    let config = parse_config(&raw)?;
    let delegation = mapping(&config, "delegation");
    let backends = registered_backends();
    let configured = configured_backend(delegation);
    let blocks = delegation
        .and_then(|section| section.get("backends"))
        .and_then(Value::as_object);
    let model_map = blocks
        .and_then(|blocks| blocks.get(MODEL_MAP))
        .and_then(Value::as_object);
    let profile_routes = blocks
        .and_then(|blocks| blocks.get(PROFILE_ROUTES))
        .and_then(Value::as_object);
    let options: Vec<Value> = model_map
        .and_then(|block| block.get("options"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let profiles: Vec<Value> = profile_routes
        .and_then(|block| block.get("profiles"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.is_object())
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let mut names: Vec<String> = scope::profile_homes(state)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    names.sort();
    names.dedup();
    Ok(json!({
        "configured": configured,
        "blocked_reason": blocked_reason(&configured, &backends),
        "backends": backends,
        MODEL_MAP: {
            "options": redacted_options(&options),
            "default": model_map.and_then(|block| nonempty_text(block.get("default"))),
        },
        PROFILE_ROUTES: {
            "profiles": profiles,
            "default": profile_routes.and_then(|block| nonempty_text(block.get("default"))),
        },
        "profiles": names,
    }))
}

/// Resolve an optional profile named in the JSON body over the `?profile=` query.
fn body_or_query_profile(
    state: &GatewayState,
    query: &HashMap<String, String>,
    body: &Map<String, Value>,
) -> Result<scope::ProfileScope, Response> {
    let requested = nonempty_text(body.get("profile"))
        .map(str::to_owned)
        .or_else(|| query.get("profile").map(|value| value.trim().to_owned()))
        .filter(|value| !value.is_empty());
    scope::resolve_requested(state, requested.as_deref(), true)
        .map_err(|error| json_error(error.status(), error.detail()))
}

fn parse_body_object(body: &[u8]) -> Result<Map<String, Value>, Response> {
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

fn managed_refusal(state: &GatewayState, action: &str) -> Option<Response> {
    let root = scope::state_root(&state.profile_root);
    let system = managed::managed_system_for(&root)?;
    Some(json_error(
        StatusCode::CONFLICT,
        format!(
            "Cannot {action}: this Hermes installation is managed by {system}. Use your package manager to upgrade or reinstall Hermes."
        ),
    ))
}

fn write_config_value(
    root: &std::path::Path,
    key: &str,
    value: &Value,
) -> Result<(), (StatusCode, String)> {
    let raw = read_config(root).map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read config: {error:#}"),
        )
    })?;
    let updated = document::set_text(&raw, key, value, false)
        .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
    hermes_tools::profile_store::write_config(root, &updated).map_err(|error| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to save config: {error:#}"),
        )
    })
}

/// `GET /api/delegation/routing?profile=`.
pub(super) async fn get_routing(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let profile = match scope::resolve_query(&state, &query, true) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let root = profile.root;
    let state_for_names = state.clone();
    let result =
        tokio::task::spawn_blocking(move || routing_payload(&state_for_names, &root)).await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err(error)) => json_error(StatusCode::INTERNAL_SERVER_ERROR, error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read delegation routing",
        ),
    }
}

/// `PUT /api/delegation/backend`.
pub(super) async fn select_backend(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let payload = match parse_body_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    if let Some(response) = managed_refusal(&state, "set delegation.backend") {
        return response;
    }
    let scope = match body_or_query_profile(&state, &query, &payload) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let name = nonempty_text(payload.get("backend"))
        .map(|name| name.to_ascii_lowercase())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| DEFAULT_BACKEND.to_owned());
    if name != DEFAULT_BACKEND {
        let backends = registered_backends();
        let reason = blocked_reason(&name, &backends);
        return json_error(
            StatusCode::BAD_REQUEST,
            reason
                .as_str()
                .unwrap_or("Delegation backend is not available")
                .to_owned(),
        );
    }
    let root = scope.root;
    let backend = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<(), (StatusCode, String)> {
        let _guard = state_write_lock();
        write_config_value(&root, "delegation.backend", &Value::String(backend))
    })
    .await;
    match result {
        Ok(Ok(())) => Json(json!({"ok": true, "backend": name})).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save delegation backend",
        ),
    }
}

fn text_field(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned()
}

fn is_empty_route_value(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::String(text) => text.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(map) => map.is_empty(),
        _ => false,
    }
}

fn clean_model_option(
    index: usize,
    entry: &Map<String, Value>,
    stored: &BTreeMap<String, Map<String, Value>>,
) -> Result<Map<String, Value>, (StatusCode, String)> {
    let mut row = Map::new();
    for key in OPTION_TEXT_KEYS {
        let text = text_field(&Value::Object(entry.clone()), key);
        if !text.is_empty() {
            row.insert(key.to_owned(), Value::String(text));
        }
    }
    let label = format!("Route {}", index + 1);
    if row.get("name").is_none() {
        return Err(bad_request(format!("{label} needs a name.")));
    }
    let name = row["name"].as_str().unwrap_or_default().to_owned();
    let label = format!("Route '{name}'");
    if row.get("description").is_none() {
        return Err(bad_request(format!(
            "{label} needs a description: it is what the agent reads to choose it."
        )));
    }
    if row.get("model").is_none() {
        return Err(bad_request(format!("{label} needs a model.")));
    }
    if row.get("provider").is_none() && row.get("base_url").is_none() {
        return Err(bad_request(format!("{label} needs a provider.")));
    }
    let effort = text_field(&Value::Object(entry.clone()), "reasoning_effort");
    if !effort.is_empty() {
        let normalized = effort.to_ascii_lowercase();
        if normalized != "none" && !REASONING_EFFORTS.contains(&normalized.as_str()) {
            return Err(bad_request(format!(
                "{label}: unknown reasoning effort '{effort}'. Use none or one of: {}.",
                REASONING_EFFORTS.join(", ")
            )));
        }
        row.insert("reasoning_effort".to_owned(), Value::String(normalized));
    }
    let tier = text_field(&Value::Object(entry.clone()), "service_tier");
    if !tier.is_empty() {
        let lowered = tier.to_ascii_lowercase();
        let valid = matches!(
            lowered.as_str(),
            "normal"
                | "default"
                | "standard"
                | "off"
                | "none"
                | "fast"
                | "priority"
                | "on"
                | "ultrafast"
                | "ultra"
        );
        if !valid {
            return Err(bad_request(format!(
                "{label}: unknown service tier '{tier}'. Use normal, fast or ultrafast."
            )));
        }
        row.insert("service_tier".to_owned(), Value::String(tier));
    }
    if let Some(fallbacks) = entry
        .get("fallback_providers")
        .filter(|value| value.is_array())
    {
        row.insert("fallback_providers".to_owned(), fallbacks.clone());
    }
    let validated = [
        "name",
        "description",
        "provider",
        "model",
        "base_url",
        "api_mode",
        "api_key",
        "reasoning_effort",
        "service_tier",
        "fallback_providers",
    ];
    for field in ROUTE_KEYS {
        if validated.contains(&field) {
            continue;
        }
        if let Some(value) = entry.get(field)
            && !is_empty_route_value(value)
        {
            row.insert(field.to_owned(), value.clone());
        }
    }
    let entry_value = Value::Object(entry.clone());
    let source_key = text_field(&entry_value, "original_name");
    let source = stored
        .get(&source_key)
        .or_else(|| stored.get(&name))
        .cloned();
    if let Some(source) = &source {
        for (field, value) in source {
            if !row.contains_key(field)
                && !ROUTE_KEYS.contains(&field.as_str())
                && field != "api_key"
                && entry.get(field) == Some(value)
            {
                row.insert(field.clone(), value.clone());
            }
        }
    }
    let mut key = entry.get("api_key").and_then(Value::as_str);
    if let Some(candidate) = key
        && is_redacted_credential_preview(candidate)
    {
        key = source
            .as_ref()
            .and_then(|source| source.get("api_key"))
            .and_then(Value::as_str);
    }
    if let Some(key) = key.map(str::trim).filter(|key| !key.is_empty()) {
        row.insert("api_key".to_owned(), Value::String(key.to_owned()));
    }
    Ok(row)
}

fn stored_model_options(current: &Map<String, Value>) -> BTreeMap<String, Map<String, Value>> {
    current
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(Value::as_object)
                .filter_map(|entry| {
                    let name = nonempty_text(entry.get("name"))?.to_owned();
                    Some((name, entry.clone()))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn write_backend_block(
    root: &std::path::Path,
    backend: &str,
    block: Map<String, Value>,
) -> Result<Value, (StatusCode, String)> {
    let key = format!("delegation.backends.{backend}");
    let value = Value::Object(block);
    write_config_value(root, &key, &value)?;
    Ok(value)
}

/// `PUT /api/delegation/backends/model_map`.
pub(super) async fn put_model_map(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if let Some(response) = managed_refusal(&state, "save delegation.backends.model_map") {
        return response;
    }
    let payload = match parse_body_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let scope = match body_or_query_profile(&state, &query, &payload) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let Some(options) = payload.get("options").and_then(Value::as_array) else {
        return json_error(StatusCode::BAD_REQUEST, "options must be a list");
    };
    let options = options.clone();
    let requested_default = payload
        .get("default")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || -> ApiResult {
        let _guard = state_write_lock();
        let raw = read_config(&root)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        let config = parse_config(&raw).map_err(|error| (StatusCode::BAD_REQUEST, error))?;
        let current = config
            .get("delegation")
            .and_then(|section| section.get("backends"))
            .and_then(|blocks| blocks.get(MODEL_MAP))
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let stored = stored_model_options(&current);
        let mut cleaned = Vec::with_capacity(options.len());
        for (index, entry) in options.iter().enumerate() {
            let Some(entry) = entry.as_object() else {
                return Err(bad_request(format!("Route {} needs a name.", index + 1)));
            };
            cleaned.push(Value::Object(clean_model_option(index, entry, &stored)?));
        }
        let mut names = Vec::with_capacity(cleaned.len());
        for row in &cleaned {
            names.push(row["name"].as_str().unwrap_or_default().to_owned());
        }
        if let Some(duplicate) = names
            .iter()
            .find(|name| names.iter().filter(|other| other == name).count() > 1)
        {
            return Err(bad_request(format!(
                "Two routes are named '{duplicate}'; route names must be unique."
            )));
        }
        if let Some(default) = requested_default.as_deref()
            && !names.iter().any(|name| name == default)
        {
            return Err(bad_request(format!(
                "Default route '{default}' is not in the list."
            )));
        }
        let mut block = Map::new();
        block.insert("options".to_owned(), Value::Array(cleaned.clone()));
        if let Some(default) = requested_default {
            block.insert("default".to_owned(), Value::String(default));
        }
        let written = write_backend_block(&root, MODEL_MAP, block)?;
        Ok(json!({
            "ok": true,
            MODEL_MAP: {
                "options": redacted_options(written["options"].as_array().map(Vec::as_slice).unwrap_or(&[])),
                "default": written.get("default").cloned().unwrap_or(Value::Null),
            }
        }))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save delegation model routes",
        ),
    }
}

/// `PUT /api/delegation/backends/profile_routes`.
pub(super) async fn put_profile_routes(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if let Some(response) = managed_refusal(&state, "save delegation.backends.profile_routes") {
        return response;
    }
    let payload = match parse_body_object(&body) {
        Ok(payload) => payload,
        Err(response) => return response,
    };
    let scope = match body_or_query_profile(&state, &query, &payload) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let Some(profiles) = payload.get("profiles").and_then(Value::as_array) else {
        return json_error(StatusCode::BAD_REQUEST, "profiles must be a list");
    };
    let profiles = profiles.clone();
    let requested_default = payload
        .get("default")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let known: HashSet<String> = scope::profile_homes(&state)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    let root = scope.root;
    let result = tokio::task::spawn_blocking(move || -> ApiResult {
        let _guard = state_write_lock();
        let mut rows = Vec::with_capacity(profiles.len());
        let mut names = Vec::with_capacity(profiles.len());
        for entry in &profiles {
            let Some(entry) = entry.as_object() else {
                return Err(bad_request("A profile route needs a profile name."));
            };
            let name = text_field(&Value::Object(entry.clone()), "name");
            if name.is_empty() {
                return Err(bad_request("A profile route needs a profile name."));
            }
            if !known.contains(&name) {
                return Err(bad_request(format!("Profile '{name}' does not exist.")));
            }
            if names.iter().any(|existing| existing == &name) {
                return Err(bad_request(format!("Profile '{name}' is listed twice.")));
            }
            names.push(name.clone());
            let description = text_field(&Value::Object(entry.clone()), "description");
            let mut row = Map::new();
            row.insert("name".to_owned(), Value::String(name));
            if !description.is_empty() {
                row.insert("description".to_owned(), Value::String(description));
            }
            rows.push(Value::Object(row));
        }
        if let Some(default) = requested_default.as_deref()
            && !names.iter().any(|name| name == default)
        {
            return Err(bad_request(format!(
                "Default profile '{default}' is not in the list."
            )));
        }
        let mut block = Map::new();
        block.insert("profiles".to_owned(), Value::Array(rows));
        if let Some(default) = requested_default {
            block.insert("default".to_owned(), Value::String(default));
        }
        let written = write_backend_block(&root, PROFILE_ROUTES, block)?;
        Ok(json!({
            "ok": true,
            PROFILE_ROUTES: {
                "profiles": written["profiles"].clone(),
                "default": written.get("default").cloned().unwrap_or(Value::Null),
            }
        }))
    })
    .await;
    match result {
        Ok(Ok(body)) => Json(body).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save delegation profile routes",
        ),
    }
}

pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{get, put};
    axum::Router::new()
        .route("/api/delegation/routing", get(get_routing))
        .route("/api/delegation/backend", put(select_backend))
        .route("/api/delegation/backends/model_map", put(put_model_map))
        .route(
            "/api/delegation/backends/profile_routes",
            put(put_profile_routes),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_and_redacts_model_routes() {
        let mut stored = BTreeMap::new();
        stored.insert(
            "fast".to_owned(),
            serde_json::from_value::<Map<String, Value>>(json!({
                "name": "fast",
                "description": "Fast route",
                "model": "m",
                "provider": "openai",
                "api_key": "sk-secret-value-123456",
                "label": "keep",
            }))
            .unwrap(),
        );
        let entry = json!({
            "name": "fast",
            "description": "Fast route",
            "model": "m",
            "provider": "openai",
            "api_key": "«redacted:sk-s...3456»",
            "label": "keep",
            "reasoning_effort": "HIGH",
            "service_tier": "fast",
            "fallback_providers": [{"provider": "openrouter", "model": "x"}],
        });
        let row = clean_model_option(0, entry.as_object().unwrap(), &stored).unwrap();
        assert_eq!(row["reasoning_effort"], json!("high"));
        assert_eq!(row["service_tier"], json!("fast"));
        assert_eq!(row["label"], json!("keep"));
        assert_eq!(row["api_key"], json!("sk-secret-value-123456"));

        let missing = json!({"name": "fast"});
        assert!(clean_model_option(0, missing.as_object().unwrap(), &stored).is_err());
        let bad_effort = json!({"name":"a","description":"d","model":"m","provider":"p","reasoning_effort":"extreme"});
        assert!(clean_model_option(0, bad_effort.as_object().unwrap(), &stored).is_err());
        let bad_tier =
            json!({"name":"a","description":"d","model":"m","provider":"p","service_tier":"cold"});
        assert!(clean_model_option(0, bad_tier.as_object().unwrap(), &stored).is_err());

        let preview =
            redacted_options(&[json!({"name": "x", "api_key": "sk-secret-value-123456"})]);
        assert!(
            preview[0]["api_key"]
                .as_str()
                .unwrap()
                .starts_with("«redacted:")
        );
        assert!(!preview[0].to_string().contains("sk-secret-value-123456"));
    }
}
