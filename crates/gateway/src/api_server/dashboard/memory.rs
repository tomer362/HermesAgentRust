//! Dashboard memory-provider status and declared-config routes.
//!
//! Bounded port of upstream `hermes_cli/web_routers/memory_providers.py` and the memory
//! routes in `hermes_cli/web_routers/ops.py`:
//!
//! * `GET /api/memory` — active external provider, discovered provider status rows, built-in
//!   memory file sizes;
//! * `PUT /api/memory/provider` — select a ready provider (or `""` / core sentinel for built-in);
//! * `POST /api/memory/reset` — erase `MEMORY.md` / `USER.md` (target `all|memory|user`);
//! * `GET/PUT /api/memory/providers/{name}/config` — declarative `config_schema.json` field
//!   read/write with secret write-only semantics and native type coercion; `storage=provider`
//!   delegates to a registered provider's `read_config_fields`/`write_config_fields` and fails
//!   closed (503/501/400) without saving secrets first; legacy `get_config_schema()` panels use
//!   the registered provider's schema/save_config;
//! * `POST /api/memory/providers/{name}/setup` — optional legacy value persistence plus declared
//!   external dependency check/install through the injectable `MemorySetupRunner`;
//! * `GET /api/memory/providers/{name}/oauth/status` / `POST .../oauth/start` — injectable
//!   `MemoryProviderOAuthFlow` seam (default fail-closed unsupported);
//! * `/api/config/schema` exposes dynamic `memory.provider` select options (discovered providers
//!   plus the currently configured one).
//!
//! Provider code is not loaded by default; hosts/tests register native providers through the
//! dashboard memory registry. Declarative panels read `config_schema.json` beside a profile
//! plugin and store non-secret values in `<profile>/<name>/config.json` while secrets go to the
//! profile `.env` under the field's `env_key`.

use std::collections::HashMap;
use std::fs;
use std::path::Path;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use hermes_config::credentials::ProfileEnv;
use hermes_config::document;
use hermes_config::memory_provider::{
    InstalledProvider, KIND_BOOL, KIND_JSON, KIND_NUMBER, KIND_SECRET, KIND_SELECT,
    MemoryProviderConfig, ProviderConfigSchema, ProviderField, ProviderStatusRow,
    STORAGE_FLAT_JSON, STORAGE_PROVIDER, declared_dependency_notice, find_installed_provider,
    installed_providers, is_core_memory_provider, is_provider_parked, is_valid_provider_name,
    provider_status, provider_statuses, validate_env_key, write_env_value,
};
use hermes_tools::memory_provider::{
    CONFIG_SAVE_FALLBACK, MemoryProvider, MemoryProviderRegistry,
    config_write_unimplemented_message,
};
use hermes_tools::profile_config::read_config;
use hermes_tools::profile_store::{write_config, write_private_json};

use super::super::GatewayState;
use super::memory_runtime::{MemoryOAuthFlowError, run_setup_step};
use super::scope;
use hermes_config::memory_setup::trim_setup_output;

fn json_error(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({"detail": detail.into()}))).into_response()
}

fn valid_dashboard_provider_name(name: &str) -> bool {
    is_valid_provider_name(name) && !name.contains('.')
}

fn valid_oauth_provider_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= 64
        && (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn read_flat_json(
    profile: &Path,
    schema: &ProviderConfigSchema,
) -> Result<Map<String, Value>, String> {
    let path = profile.join(&schema.name).join("config.json");
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => return Err(format!("read {}: {error}", path.display())),
    };
    if !metadata.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let text =
        fs::read_to_string(&path).map_err(|error| format!("read {}: {error}", path.display()))?;
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    let value: Value = serde_json::from_str(text.trim_start_matches('\u{feff}'))
        .map_err(|error| format!("{error}"))?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| "memory provider config must be a JSON object".to_owned())
}

fn write_flat_json(
    profile: &Path,
    schema: &ProviderConfigSchema,
    values: &Map<String, Value>,
) -> Result<(), String> {
    let directory = profile.join(&schema.name);
    fs::create_dir_all(&directory)
        .map_err(|error| format!("create {}: {error}", directory.display()))?;
    write_private_json(
        &directory.join("config.json"),
        &Value::Object(values.clone()),
    )
    .map_err(|error| format!("{error:#}"))
}

fn serialize_field_value(field: &ProviderField, value: Option<&Value>) -> String {
    let Some(value) = value else {
        return field.default.clone();
    };
    match value {
        Value::Null => field.default.clone(),
        Value::Bool(flag) => if *flag { "true" } else { "false" }.to_owned(),
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

fn env_value(profile: &Path, field: &ProviderField) -> Option<String> {
    let env = ProfileEnv::load(profile);
    field
        .env_key
        .iter()
        .chain(field.env_fallbacks.iter())
        .find_map(|key| {
            env.resolve(key, |name| std::env::var(name).ok())
                .filter(|value| !value.trim().is_empty())
        })
}

fn stored_field_value<'a>(
    field: &ProviderField,
    values: &'a Map<String, Value>,
) -> Option<&'a Value> {
    values
        .get(&field.key)
        .or_else(|| field.aliases.iter().find_map(|alias| values.get(alias)))
        .filter(|value| !value.is_null())
}

fn field_present(profile: &Path, field: &ProviderField, values: &Map<String, Value>) -> bool {
    if field.is_secret() && env_value(profile, field).is_some() {
        return true;
    }
    stored_field_value(field, values).is_some_and(|value| match value {
        Value::Null => false,
        Value::String(text) => !text.trim().is_empty(),
        _ => true,
    })
}

fn declared_payload_from_sources(
    profile: &Path,
    schema: &ProviderConfigSchema,
    stored: &Map<String, Value>,
    placeholders: &Map<String, Value>,
    own_storage: bool,
) -> Value {
    let env = ProfileEnv::load(profile);
    let fields: Vec<Value> = schema
        .fields
        .iter()
        .map(|field| {
            let mut entry = field.dashboard_json();
            let native = stored_field_value(field, stored);
            let present = if own_storage {
                if field.is_secret() {
                    env.resolve(field.env_key.as_deref().unwrap_or_default(), |name| {
                        std::env::var(name).ok()
                    })
                    .is_some_and(|value| !value.trim().is_empty())
                        || field.env_fallbacks.iter().any(|key| {
                            env.resolve(key, |name| std::env::var(name).ok())
                                .is_some_and(|value| !value.trim().is_empty())
                        })
                        || native.is_some_and(|value| match value {
                            Value::String(text) => !text.trim().is_empty(),
                            _ => true,
                        })
                } else {
                    native.is_some()
                }
            } else {
                field_present(profile, field, stored)
            };
            if field.is_secret() {
                entry["value"] = json!("");
                entry["is_set"] = json!(present);
            } else {
                let serialized = serialize_field_value(field, native);
                let value = if field.kind == KIND_SELECT
                    && !serialized.is_empty()
                    && !field.options.is_empty()
                    && !field.allowed_values().contains(serialized.as_str())
                {
                    field.default.clone()
                } else {
                    serialized
                };
                entry["value"] = json!(value);
                entry["is_set"] = json!(present);
            }
            if entry["placeholder"].as_str().is_none_or(str::is_empty)
                && let Some(placeholder) = placeholders.get(&field.key)
            {
                let placeholder = match placeholder {
                    Value::String(text) => text.clone(),
                    Value::Null => String::new(),
                    other => other.to_string(),
                };
                if !placeholder.is_empty() {
                    entry["placeholder"] = json!(placeholder);
                }
            }
            if let Some(env_key) = &field.env_key {
                entry["env_key"] = json!(env_key);
            }
            entry["required"] = json!(field.required);
            entry
        })
        .collect();
    json!({
        "name": schema.name,
        "label": schema.label,
        "docs_url": schema.docs_url,
        "fields": fields,
    })
}

fn declared_payload(
    profile: &Path,
    config: &MemoryProviderConfig,
    schema: &ProviderConfigSchema,
) -> Value {
    let mut stored = config.provider_values(&schema.name);
    if schema.storage == STORAGE_FLAT_JSON
        && let Ok(file) = read_flat_json(profile, schema)
    {
        stored.extend(file);
    }
    declared_payload_from_sources(profile, schema, &stored, &Map::new(), false)
}

fn resolve_provider(
    registry: &MemoryProviderRegistry,
    profile: &Path,
    name: &str,
) -> Result<Box<dyn MemoryProvider>, (StatusCode, String)> {
    if is_provider_parked(profile, name) {
        let active = MemoryProviderConfig::parse(&read_config(profile).unwrap_or_default());
        let suffix = if active.provider.as_deref() == Some(name) {
            " external memory is off while it is parked."
        } else {
            ""
        };
        return Err((
            StatusCode::SERVICE_UNAVAILABLE,
            format!(
                "Memory provider '{name}' is turned off because plugins.disabled lists it. Enable it with `hermes plugins enable {name}` before editing its configuration;{suffix}"
            ),
        ));
    }
    match registry.create(name) {
        Some(Ok(provider)) => Ok(provider),
        Some(Err(error)) => Err((
            StatusCode::SERVICE_UNAVAILABLE,
            format!("Memory provider {name} could not be loaded: {error}"),
        )),
        None => {
            let notice = declared_dependency_notice(profile, name)
                .map(|notice| format!(" {notice}"))
                .unwrap_or_default();
            Err((
                StatusCode::SERVICE_UNAVAILABLE,
                format!(
                    "Memory provider {name} could not be loaded in this build; external provider plugins are not loaded.{notice}"
                ),
            ))
        }
    }
}

fn provider_storage_payload(
    profile: &Path,
    schema: &ProviderConfigSchema,
    provider: &mut dyn MemoryProvider,
) -> Result<Value, (StatusCode, String)> {
    let values = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        provider.read_config_fields(profile)
    }))
    .map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!(
                "Memory provider {} failed while reading its config",
                schema.name
            ),
        )
    })?
    .map_err(|error| (StatusCode::BAD_REQUEST, error))?;
    Ok(declared_payload_from_sources(
        profile,
        schema,
        &values.values,
        &values.placeholders,
        true,
    ))
}

/// `GET /api/memory`.
pub(super) async fn status(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let scoped = match scope::resolve_query(&state, &query, true) {
        Ok(scoped) => scoped,
        Err(response) => return response,
    };
    let root = scoped.root;
    let raw = read_config(&root).unwrap_or_default();
    let config = MemoryProviderConfig::parse(&raw);
    let rows: Vec<Value> = provider_statuses(&root, &config)
        .iter()
        .map(ProviderStatusRow::to_json)
        .collect();
    let file_size = |name: &str| -> u64 {
        let path = root.join("memories").join(name);
        fs::symlink_metadata(path)
            .ok()
            .filter(|metadata| metadata.file_type().is_file())
            .map_or(0, |metadata| metadata.len())
    };
    Json(json!({
        "active": config.provider.clone().unwrap_or_default(),
        "providers": rows,
        "builtin_files": {
            "memory": file_size("MEMORY.md"),
            "user": file_size("USER.md"),
        },
    }))
    .into_response()
}

#[derive(serde::Deserialize)]
struct ProviderSelect {
    provider: Option<String>,
}

/// `PUT /api/memory/provider`.
pub(super) async fn select_provider(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let scoped = match scope::resolve_query(&state, &query, true) {
        Ok(scoped) => scoped,
        Err(response) => return response,
    };
    let root = scoped.root;
    let Ok(body) = serde_json::from_slice::<ProviderSelect>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let requested = body.provider.unwrap_or_default();
    let provider = if is_core_memory_provider(Some(&requested)) {
        String::new()
    } else {
        requested.trim().to_owned()
    };
    if !provider.is_empty() {
        if !valid_dashboard_provider_name(&provider) {
            return json_error(
                StatusCode::NOT_FOUND,
                format!("Unknown memory provider: {provider}"),
            );
        }
        let raw = read_config(&root).unwrap_or_default();
        let config = MemoryProviderConfig::parse(&raw);
        let Some(row) = provider_status(&root, &config, &provider) else {
            return json_error(
                StatusCode::NOT_FOUND,
                format!("Unknown memory provider: {provider}"),
            );
        };
        if row.status != "ready" {
            let status = row.status.replace('_', " ");
            return json_error(
                StatusCode::BAD_REQUEST,
                format!(
                    "Memory provider '{provider}' is not ready ({status}). Configure it in the dashboard first."
                ),
            );
        }
    }
    let _guard = super::state_write_lock();
    let raw = match read_config(&root) {
        Ok(raw) => raw,
        Err(error) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")),
    };
    let updated = match document::set_text(
        &raw,
        "memory.provider",
        &Value::String(provider.clone()),
        false,
    ) {
        Ok(updated) => updated,
        Err(error) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")),
    };
    if let Err(error) = write_config(&root, &updated) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}"));
    }
    Json(json!({"ok": true, "active": provider})).into_response()
}

#[derive(serde::Deserialize)]
struct MemoryResetBody {
    target: Option<String>,
}

/// `POST /api/memory/reset`.
pub(super) async fn reset_memory(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    let scoped = match scope::resolve_query(&state, &query, true) {
        Ok(scoped) => scoped,
        Err(response) => return response,
    };
    let root = scoped.root;
    let body = if body.is_empty() {
        MemoryResetBody { target: None }
    } else {
        match serde_json::from_slice::<MemoryResetBody>(&body) {
            Ok(body) => body,
            Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
        }
    };
    let target = body.target.unwrap_or_else(|| "all".to_owned());
    let target = target.trim().to_ascii_lowercase();
    if !matches!(target.as_str(), "all" | "memory" | "user") {
        return json_error(
            StatusCode::BAD_REQUEST,
            "target must be all, memory, or user",
        );
    }
    let mut deleted = Vec::new();
    for (file, key) in [("MEMORY.md", "memory"), ("USER.md", "user")] {
        if target != "all" && target != key {
            continue;
        }
        let path = root.join("memories").join(file);
        match fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_file() => {
                if let Err(error) = fs::remove_file(&path) {
                    return json_error(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        format!("Could not delete {file}: {error}"),
                    );
                }
                deleted.push(file);
            }
            Ok(_) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("memory file {file} is not a regular file"),
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not inspect {file}: {error}"),
                );
            }
        }
    }
    Json(json!({"ok": true, "deleted": deleted})).into_response()
}

/// `GET /api/memory/providers/{name}/config`.
pub(super) async fn get_provider_config(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !valid_dashboard_provider_name(&name) {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Unknown memory provider: {name}"),
        );
    }
    let scoped = match scope::resolve_query(&state, &query, true) {
        Ok(scoped) => scoped,
        Err(response) => return response,
    };
    let root = scoped.root;
    let declared = query.get("surface").map(String::as_str) == Some("declared");
    let registry = state.dashboard.memory_registry();
    let installed = find_installed_provider(&root, &name);
    let raw = read_config(&root).unwrap_or_default();
    let config = MemoryProviderConfig::parse(&raw);
    let registered = registry.contains(&name);
    if !declared && registered {
        let mut provider = match resolve_provider(&registry, &root, &name) {
            Ok(provider) => provider,
            Err((status, detail)) => return json_error(status, detail),
        };
        return Json(legacy_provider_payload(
            &root,
            &config,
            &name,
            provider.as_mut(),
            installed.as_ref(),
        ))
        .into_response();
    }
    let Some(installed) = installed else {
        if declared {
            return Json(json!({"name": name, "label": name, "docs_url": "", "fields": []}))
                .into_response();
        }
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Unknown memory provider: {name}"),
        );
    };
    if let Some(schema_error) = installed.schema_error {
        if declared && schema_error.contains("unsupported storage") {
            return Json(json!({"name": name, "label": name, "docs_url": "", "fields": []}))
                .into_response();
        }
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Invalid memory provider schema: {schema_error}"),
        );
    }
    let Some(schema) = installed.schema.clone() else {
        if declared {
            return Json(json!({"name": name, "label": name, "docs_url": "", "fields": []}))
                .into_response();
        }
        return Json(json!({
            "name": name,
            "label": legacy_title(&name),
            "fields": [],
            "setup": installed.setup_info_payload(),
        }))
        .into_response();
    };
    match schema.storage.as_str() {
        STORAGE_FLAT_JSON => {
            if let Err(error) = read_flat_json(&root, &schema) {
                return json_error(StatusCode::BAD_REQUEST, error);
            }
            Json(declared_payload(&root, &config, &schema)).into_response()
        }
        STORAGE_PROVIDER => {
            let mut provider = match resolve_provider(&registry, &root, &name) {
                Ok(provider) => provider,
                Err((status, detail)) => return json_error(status, detail),
            };
            match provider_storage_payload(&root, &schema, provider.as_mut()) {
                Ok(payload) => Json(payload).into_response(),
                Err((status, detail)) => json_error(status, detail),
            }
        }
        _ => {
            // Unknown storage kinds show no panel (never a flat-file write).
            Json(json!({
                "name": schema.name,
                "label": schema.label,
                "docs_url": schema.docs_url,
                "fields": [],
            }))
            .into_response()
        }
    }
}

enum Coerced {
    Unset,
    Value(Value),
}

fn is_truthy_text(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

fn coerce_field(field: &ProviderField, raw: &Value) -> Result<Coerced, String> {
    let text = match raw {
        Value::Null => String::new(),
        Value::Bool(flag) => if *flag { "true" } else { "false" }.to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.trim().to_owned(),
        other => other.to_string(),
    };
    match field.kind.as_str() {
        KIND_SELECT => {
            let value = if text.is_empty() {
                field.default.clone()
            } else {
                text
            };
            if !field.options.is_empty() && !field.allowed_values().contains(value.as_str()) {
                return Err(format!("Invalid value for '{}'", field.key));
            }
            if value.is_empty() {
                Ok(Coerced::Unset)
            } else {
                Ok(Coerced::Value(Value::String(value)))
            }
        }
        KIND_BOOL => Ok(Coerced::Value(Value::Bool(is_truthy_text(&text)))),
        KIND_NUMBER => {
            if text.is_empty() {
                return Ok(Coerced::Unset);
            }
            let number: f64 = text
                .parse()
                .map_err(|_| format!("Invalid number for '{}'", field.key))?;
            if !number.is_finite() {
                return Err(format!("Invalid number for '{}'", field.key));
            }
            Ok(Coerced::Value(if number.fract() == 0.0 {
                json!(number as i64)
            } else {
                json!(number)
            }))
        }
        KIND_JSON => {
            if text.is_empty() {
                return Ok(Coerced::Unset);
            }
            let parsed: Value = serde_json::from_str(&text)
                .map_err(|_| format!("Invalid JSON for '{}'", field.key))?;
            if parsed.is_object() || parsed.is_array() {
                Ok(Coerced::Value(parsed))
            } else {
                Err(format!("'{}' must be a JSON object or array", field.key))
            }
        }
        _ => {
            if text.is_empty() {
                Ok(Coerced::Unset)
            } else {
                Ok(Coerced::Value(Value::String(text)))
            }
        }
    }
}

fn legacy_title(name: &str) -> String {
    name.replace(['_', '-'], " ")
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => {
                    first.to_uppercase().collect::<String>() + &chars.as_str().to_lowercase()
                }
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn normalize_legacy_fields(raw: Vec<ProviderField>) -> Vec<ProviderField> {
    raw.into_iter()
        .filter_map(|mut field| {
            let key = field.key.trim().to_owned();
            if key.is_empty() {
                return None;
            }
            field.key = key;
            let original = field.kind.trim().to_ascii_lowercase();
            let is_secret = original == KIND_SECRET || field.kind == KIND_SECRET;
            field.kind = if is_secret {
                KIND_SECRET.to_owned()
            } else if !field.options.is_empty() && !matches!(original.as_str(), "bool" | "boolean")
            {
                KIND_SELECT.to_owned()
            } else {
                match original.as_str() {
                    "bool" | "boolean" => KIND_BOOL.to_owned(),
                    "number" | "integer" | "int" | "float" => KIND_NUMBER.to_owned(),
                    "json" => KIND_JSON.to_owned(),
                    "select" => KIND_SELECT.to_owned(),
                    _ => hermes_config::memory_provider::KIND_TEXT.to_owned(),
                }
            };
            if field.label.trim().is_empty() {
                field.label = legacy_title(&field.key);
            }
            Some(field)
        })
        .collect()
}

fn legacy_kind_name(kind: &str) -> &'static str {
    match kind {
        KIND_BOOL => "boolean",
        KIND_NUMBER => "number",
        KIND_SELECT => "select",
        KIND_SECRET => "secret",
        KIND_JSON => "json",
        _ => "text",
    }
}

fn legacy_env_value(env: &ProfileEnv, field: &ProviderField) -> Option<String> {
    field
        .env_key
        .iter()
        .chain(field.env_fallbacks.iter())
        .find_map(|key| {
            env.resolve(key, |name| std::env::var(name).ok())
                .filter(|value| !value.trim().is_empty())
        })
}

fn legacy_field_json(field: &ProviderField, data: &Map<String, Value>, env: &ProfileEnv) -> Value {
    let native = stored_field_value(field, data);
    let env_value = legacy_env_value(env, field);
    let build = |value: Value, is_set: bool| {
        json!({
            "key": field.key,
            "label": field.label,
            "kind": legacy_kind_name(&field.kind),
            "description": field.description,
            "placeholder": field.placeholder,
            "required": field.required,
            "default": field.default,
            "options": field.options,
            "url": field.url,
            "value": value,
            "is_set": is_set,
        })
    };
    if field.is_secret() {
        let is_set = env_value.is_some()
            || native.is_some_and(|value| match value {
                Value::String(text) => !text.trim().is_empty(),
                _ => true,
            });
        return build(json!(""), is_set);
    }
    let raw: Value = match native {
        Some(value) if !matches!(value, Value::String(text) if text.is_empty()) => value.clone(),
        _ => match env_value {
            Some(text) => Value::String(text),
            None => Value::String(field.default.clone()),
        },
    };
    let value = match field.kind.as_str() {
        KIND_BOOL => {
            let flag = match &raw {
                Value::Bool(flag) => *flag,
                Value::String(text) => is_truthy_text(text),
                Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
                _ => is_truthy_text(&field.default),
            };
            Value::Bool(flag)
        }
        KIND_SELECT => {
            let text = match &raw {
                Value::String(text) => text.clone(),
                other => serialize_field_value(field, Some(other)),
            };
            let allowed = field.allowed_values();
            let chosen = if allowed.is_empty() || allowed.contains(text.as_str()) {
                text
            } else {
                field.default.clone()
            };
            Value::String(chosen)
        }
        KIND_NUMBER => Value::String(serialize_field_value(field, Some(&raw))),
        KIND_JSON => match &raw {
            Value::Object(_) | Value::Array(_) => Value::String(raw.to_string()),
            Value::String(text) => Value::String(text.clone()),
            _ => Value::String(field.default.clone()),
        },
        _ => match &raw {
            Value::String(text) => Value::String(text.clone()),
            Value::Null => Value::String(field.default.clone()),
            other => Value::String(serialize_field_value(field, Some(other))),
        },
    };
    let is_set = !matches!(value, Value::Null) && value != Value::String(String::new());
    build(value, is_set)
}

fn read_json_object_best_effort(path: &Path) -> Map<String, Value> {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return Map::new();
    };
    if !metadata.file_type().is_file() {
        return Map::new();
    }
    let Ok(text) = fs::read_to_string(path) else {
        return Map::new();
    };
    let Ok(value) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return Map::new();
    };
    value.as_object().cloned().unwrap_or_default()
}

fn legacy_provider_values(
    profile: &Path,
    config: &MemoryProviderConfig,
    name: &str,
) -> Map<String, Value> {
    let mut values = Map::new();
    if let Some(legacy) = config
        .legacy_provider_config
        .as_ref()
        .and_then(Value::as_object)
    {
        values.extend(legacy.clone());
    }
    values.extend(read_json_object_best_effort(
        &profile.join(format!("{name}.json")),
    ));
    values.extend(read_json_object_best_effort(
        &profile.join(name).join("config.json"),
    ));
    if let Some(named) = config.profiles.get(name).and_then(Value::as_object) {
        values.extend(named.clone());
    }
    if name == "holographic"
        && let Ok(raw) = read_config(profile)
        && let Ok(document) = document::parse_document(raw.trim_start_matches('\u{feff}'))
        && let Some(block) = document
            .get("plugins")
            .and_then(|plugins| plugins.get("hermes-memory-store"))
            .and_then(Value::as_object)
    {
        values.extend(block.clone());
    }
    values
}

fn provider_setup_info(installed: Option<&InstalledProvider>) -> Value {
    installed
        .map(InstalledProvider::setup_info_payload)
        .unwrap_or_else(|| {
            json!({
                "pip_dependencies": [],
                "python_dependencies_declared": false,
                "external_dependencies": [],
                "required_env": [],
                "dependencies_installed": false,
            })
        })
}

fn legacy_provider_payload(
    profile: &Path,
    config: &MemoryProviderConfig,
    name: &str,
    provider: &mut dyn MemoryProvider,
    installed: Option<&InstalledProvider>,
) -> Value {
    let raw_fields = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        provider.get_config_schema()
    }))
    .unwrap_or_default();
    let fields = normalize_legacy_fields(raw_fields);
    let data = legacy_provider_values(profile, config, name);
    let env = ProfileEnv::load(profile);
    let field_rows: Vec<Value> = fields
        .iter()
        .map(|field| legacy_field_json(field, &data, &env))
        .collect();
    json!({
        "name": name,
        "label": legacy_title(name),
        "fields": field_rows,
        "setup": provider_setup_info(installed),
    })
}

fn stringify_legacy(raw: &Value) -> String {
    match raw {
        Value::Null => String::new(),
        Value::Bool(flag) => if *flag { "true" } else { "false" }.to_owned(),
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        other => other.to_string(),
    }
}

fn coerce_legacy_value(field: &ProviderField, raw: Option<&Value>) -> Result<Value, String> {
    match field.kind.as_str() {
        KIND_BOOL => {
            let default = is_truthy_text(&field.default);
            match raw {
                None | Some(Value::Null) => Ok(Value::Bool(default)),
                Some(Value::Bool(flag)) => Ok(Value::Bool(*flag)),
                Some(Value::Number(number)) => Ok(Value::Bool(
                    number.as_f64().is_some_and(|value| value != 0.0),
                )),
                Some(Value::String(text)) => {
                    let trimmed = text.trim().to_ascii_lowercase();
                    if trimmed.is_empty() {
                        Ok(Value::Bool(default))
                    } else if matches!(trimmed.as_str(), "1" | "true" | "yes" | "on") {
                        Ok(Value::Bool(true))
                    } else if matches!(trimmed.as_str(), "0" | "false" | "no" | "off") {
                        Ok(Value::Bool(false))
                    } else {
                        Err(format!("Invalid boolean value: {text}"))
                    }
                }
                Some(other) => Err(format!("Invalid boolean value: {other}")),
            }
        }
        KIND_NUMBER => {
            let text = match raw {
                None | Some(Value::Null) => String::new(),
                Some(value) => stringify_legacy(value),
            };
            let text = if text.is_empty() {
                field.default.trim().to_owned()
            } else {
                text
            };
            if text.is_empty() {
                return Ok(Value::Null);
            }
            let number: f64 = text
                .parse()
                .map_err(|_| format!("Invalid numeric value for '{}'", field.key))?;
            if !number.is_finite() {
                return Err(format!("Invalid numeric value for '{}'", field.key));
            }
            Ok(if number.fract() == 0.0 {
                json!(number as i64)
            } else {
                json!(number)
            })
        }
        KIND_SELECT => {
            let default = if field.default.trim().is_empty() {
                field
                    .options
                    .first()
                    .map(|option| option.value.clone())
                    .unwrap_or_default()
            } else {
                field.default.trim().to_owned()
            };
            let text = match raw {
                None | Some(Value::Null) => String::new(),
                Some(value) => stringify_legacy(value),
            };
            let value = if text.is_empty() { default } else { text };
            if !field.options.is_empty() && !field.allowed_values().contains(value.as_str()) {
                return Err(format!("Invalid value for '{}'", field.key));
            }
            Ok(Value::String(value))
        }
        KIND_JSON => {
            let Some(raw) = raw else {
                return Ok(Value::String(field.default.clone()));
            };
            match raw {
                Value::String(text) if text.trim().is_empty() => {
                    Ok(Value::String(field.default.clone()))
                }
                Value::String(text) => serde_json::from_str::<Value>(text)
                    .map_err(|error| format!("Invalid JSON for '{}': {error}", field.key)),
                Value::Null => Ok(Value::String(field.default.clone())),
                other => Ok(other.clone()),
            }
        }
        _ => {
            let text = raw.map(stringify_legacy).unwrap_or_default();
            let value = if text.is_empty() {
                field.default.trim().to_owned()
            } else {
                text
            };
            Ok(Value::String(value))
        }
    }
}

fn apply_legacy_provider_values(
    profile: &Path,
    provider: &mut dyn MemoryProvider,
    values: &Map<String, Value>,
) -> Result<(), String> {
    let name = provider.name().to_owned();
    let raw_config = read_config(profile).map_err(|error| format!("{error:#}"))?;
    let config = MemoryProviderConfig::parse(&raw_config);
    let raw_fields = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        provider.get_config_schema()
    }))
    .map_err(|_| format!("memory provider {name} failed while reading its config schema"))?;
    let fields = normalize_legacy_fields(raw_fields);
    let existing = legacy_provider_values(profile, &config, &name);
    let mut config_values = Map::new();
    let mut secrets: Vec<(String, String)> = Vec::new();
    for field in &fields {
        if field.is_secret() {
            let submitted = values
                .get(&field.key)
                .map(stringify_legacy)
                .unwrap_or_default();
            if submitted.is_empty() {
                continue;
            }
            if let Some(env_key) = field.env_key.as_deref().filter(|key| !key.is_empty()) {
                validate_env_key(env_key).map_err(|error| format!("{error:#}"))?;
                secrets.push((env_key.to_owned(), submitted));
            }
            continue;
        }
        let raw = match values.get(&field.key) {
            Some(value) => Some(value),
            None => stored_field_value(field, &existing),
        };
        let coerced = coerce_legacy_value(field, raw)?;
        config_values.insert(field.key.clone(), coerced);
    }
    let saved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        provider.save_config(&Value::Object(config_values.clone()), profile)
    }))
    .map_err(|_| format!("memory provider {name} failed while saving config"))?;
    match saved {
        Ok(()) => {}
        Err(error) if error == CONFIG_SAVE_FALLBACK => {
            write_legacy_config_values(profile, &name, &config_values)?;
        }
        Err(error) => return Err(format!("memory provider {name} refused config: {error}")),
    }
    for (key, value) in secrets {
        write_env_value(profile, &key, &value).map_err(|error| format!("{error:#}"))?;
    }
    Ok(())
}

/// Default legacy setup storage (upstream `_save_memory_provider_native_config`): merge the
/// coerced non-secret values into `memory.<name>` in `config.yaml` when the provider does not
/// override `save_config`.
fn write_legacy_config_values(
    profile: &Path,
    name: &str,
    values: &Map<String, Value>,
) -> Result<(), String> {
    if values.is_empty() {
        return Ok(());
    }
    let raw = read_config(profile).map_err(|error| format!("{error:#}"))?;
    let mut updated = raw;
    for (key, value) in values {
        let path = format!("memory.{name}.{key}");
        updated = document::set_text(&updated, &path, value, false)
            .map_err(|error| format!("{error:#}"))?;
    }
    write_config(profile, &updated).map_err(|error| format!("{error:#}"))
}

/// Re-check provider readiness after a legacy config write; activation is refused unless the
/// provider reports ready/available (upstream `_require_memory_provider_ready`).
fn require_provider_ready(
    profile: &Path,
    name: &str,
    provider: &mut dyn MemoryProvider,
) -> Result<(), (StatusCode, String)> {
    let raw = read_config(profile).unwrap_or_default();
    let config = MemoryProviderConfig::parse(&raw);
    if let Some(row) = provider_status(profile, &config, name) {
        if row.parked {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "Memory provider '{name}' is not ready (parked). {}",
                    row.notice.unwrap_or_default()
                ),
            ));
        }
        if row.status != "ready" {
            return Err((
                StatusCode::BAD_REQUEST,
                format!(
                    "Memory provider '{name}' is not ready ({}). Configure it in the dashboard first.",
                    row.status.replace('_', " ")
                ),
            ));
        }
    }
    let available =
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| provider.is_available()))
            .unwrap_or(false);
    if !available {
        let reason = provider.unavailable_reason();
        let suffix = if reason.trim().is_empty() {
            String::new()
        } else {
            format!(" {}", reason.trim())
        };
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "Memory provider '{name}' is not ready (unavailable). Configure it in the dashboard first.{suffix}"
            ),
        ));
    }
    Ok(())
}

fn activate_memory_provider(profile: &Path, name: &str) -> Result<(), String> {
    let raw = read_config(profile).map_err(|error| format!("{error:#}"))?;
    let updated = document::set_text(
        &raw,
        "memory.provider",
        &Value::String(name.to_owned()),
        false,
    )
    .map_err(|error| format!("{error:#}"))?;
    write_config(profile, &updated).map_err(|error| format!("{error:#}"))
}

pub(super) fn memory_provider_schema_options(profile: &Path) -> Vec<String> {
    let mut options = vec![String::new()];
    for installed in installed_providers(profile) {
        if !options.contains(&installed.name) {
            options.push(installed.name);
        }
    }
    let raw = read_config(profile).unwrap_or_default();
    let config = MemoryProviderConfig::parse(&raw);
    if let Some(current) = config.provider
        && !options.contains(&current)
    {
        options.push(current);
    }
    options
}

/// `POST /api/memory/providers/{name}/setup` — persist optional legacy provider values and run
/// declared external dependency check/install commands through the injectable runner.
pub(super) async fn setup_provider(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if !valid_dashboard_provider_name(&name) {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Unknown memory provider: {name}"),
        );
    }
    let scoped = match scope::resolve_query(&state, &query, true) {
        Ok(scoped) => scoped,
        Err(response) => return response,
    };
    let mut submitted_values: Option<Map<String, Value>> = None;
    if !body.is_empty() {
        match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(object)) => match object.get("values") {
                None | Some(Value::Null) => {}
                Some(Value::Object(values)) if values.is_empty() => {}
                Some(Value::Object(values)) => submitted_values = Some(values.clone()),
                Some(_) => {
                    return json_error(StatusCode::BAD_REQUEST, "values must be a JSON object");
                }
            },
            Ok(Value::Null) => {}
            _ => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
        }
    }
    let profile_root = scoped.root;
    let registry = state.dashboard.memory_registry();
    let runner = state.dashboard.memory_setup_runner();
    let name_for_task = name.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let installed = find_installed_provider(&profile_root, &name_for_task);
        let registered = registry.contains(&name_for_task);
        if installed.is_none() && !registered {
            return Err((
                StatusCode::NOT_FOUND,
                format!("Unknown memory provider: {name_for_task}"),
            ));
        }
        if let Some(values) = submitted_values.as_ref() {
            if !registered {
                return Err((
                    StatusCode::BAD_REQUEST,
                    format!(
                        "Setup values are not persisted by this route; use PUT /api/memory/providers/{name_for_task}/config."
                    ),
                ));
            }
            let mut provider = resolve_provider(&registry, &profile_root, &name_for_task)?;
            apply_legacy_provider_values(&profile_root, provider.as_mut(), values)
                .map_err(|error| (StatusCode::BAD_REQUEST, error))?;
        }
        let mut results = Vec::new();
        let mut executed = false;
        if let Some(installed) = &installed {
            let pip_dependencies = installed.pip_dependencies();
            if !pip_dependencies.is_empty() {
                if let Some(prepared) = runner.prepare_python_dependencies(
                    &profile_root,
                    &name_for_task,
                    &pip_dependencies,
                ) {
                    executed = true;
                    match prepared {
                        Ok(status) => results.push(json!({
                            "kind": "pip",
                            "name": name_for_task,
                            "status": status,
                            "command": "hermes pm install",
                            "returncode": 0,
                            "stdout": "",
                            "stderr": "",
                        })),
                        Err(error) => results.push(json!({
                            "kind": "pip",
                            "name": name_for_task,
                            "status": "failed",
                            "command": "hermes pm install",
                            "returncode": null,
                            "stdout": "",
                            "stderr": trim_setup_output(&error),
                        })),
                    }
                } else {
                    results.push(json!({
                        "kind": "pip",
                        "name": name_for_task,
                        "status": "not_run",
                        "command": "hermes pm install",
                        "returncode": null,
                        "stdout": "",
                        "stderr": "Python dependency preparation is not available in this build.",
                    }));
                }
            }
            for dependency in installed.external_dependencies().into_iter().take(8) {
                let dependency_name = if dependency.name.trim().is_empty() {
                    "dependency".to_owned()
                } else {
                    dependency.name.trim().to_owned()
                };
                let check_command = dependency.check.trim().to_owned();
                let install_command = dependency.install.trim().to_owned();
                if !check_command.is_empty() {
                    let has_install = !install_command.is_empty();
                    let returncode = run_setup_step(
                        &mut results,
                        runner.as_ref(),
                        &mut executed,
                        "external_check",
                        &dependency_name,
                        &check_command,
                        false,
                        20,
                        |ok| {
                            if ok {
                                "already_installed"
                            } else if has_install {
                                "missing"
                            } else {
                                "failed"
                            }
                        },
                    );
                    if returncode == Some(0) {
                        continue;
                    }
                }
                if install_command.is_empty() {
                    continue;
                }
                let returncode = run_setup_step(
                    &mut results,
                    runner.as_ref(),
                    &mut executed,
                    "external_install",
                    &dependency_name,
                    &install_command,
                    true,
                    300,
                    |ok| if ok { "installed" } else { "failed" },
                );
                if returncode == Some(0) && !check_command.is_empty() {
                    run_setup_step(
                        &mut results,
                        runner.as_ref(),
                        &mut executed,
                        "external_check",
                        &dependency_name,
                        &check_command,
                        false,
                        20,
                        |ok| if ok { "verified" } else { "failed" },
                    );
                }
            }
        }
        if results.is_empty() {
            results.push(json!({
                "kind": "setup",
                "name": name_for_task,
                "status": "no_declared_steps",
                "command": "",
                "returncode": null,
                "stdout": "",
                "stderr": "",
            }));
        }
        let ok = results
            .iter()
            .all(|row| row.get("status").and_then(Value::as_str) != Some("failed"));
        let raw = read_config(&profile_root).unwrap_or_default();
        let config = MemoryProviderConfig::parse(&raw);
        let row = provider_status(&profile_root, &config, &name_for_task);
        let status = row
            .as_ref()
            .map(ProviderStatusRow::to_json)
            .unwrap_or(Value::Null);
        let missing_env = row
            .as_ref()
            .map(|row| row.missing_env.clone())
            .or_else(|| {
                installed
                    .as_ref()
                    .map(|installed| installed.missing_env(&profile_root))
            })
            .unwrap_or_default();
        let note = if executed {
            "Declared provider setup commands were executed."
        } else {
            "Provider setup commands are not executed in this build; status reflects the existing configuration."
        };
        Ok(json!({
            "ok": ok,
            "provider": name_for_task,
            "executed": executed,
            "results": results,
            "status": status,
            "missing_env": missing_env,
            "note": note,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, detail))) => json_error(status, detail),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to run provider setup",
        ),
    }
}

/// `PUT /api/memory/providers/{name}/config`.
pub(super) async fn put_provider_config(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if !valid_dashboard_provider_name(&name) {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Unknown memory provider: {name}"),
        );
    }
    let scoped = match scope::resolve_query(&state, &query, true) {
        Ok(scoped) => scoped,
        Err(response) => return response,
    };
    let root = scoped.root;
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
    };
    let values = match value.get("values") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(values)) => values.clone(),
        Some(_) => return json_error(StatusCode::BAD_REQUEST, "values must be a JSON object"),
    };
    let declared_surface = query.get("surface").map(String::as_str) == Some("declared");
    let registry = state.dashboard.memory_registry();
    let installed = find_installed_provider(&root, &name);
    if !declared_surface && registry.contains(&name) {
        let _guard = super::state_write_lock();
        let mut provider = match resolve_provider(&registry, &root, &name) {
            Ok(provider) => provider,
            Err((status, detail)) => return json_error(status, detail),
        };
        if let Err(error) = apply_legacy_provider_values(&root, provider.as_mut(), &values) {
            return json_error(StatusCode::BAD_REQUEST, error);
        }
        if let Err((status, detail)) = require_provider_ready(&root, &name, provider.as_mut()) {
            return json_error(status, detail);
        }
        if let Err(error) = activate_memory_provider(&root, &name) {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, error);
        }
        return Json(json!({"ok": true, "active": name})).into_response();
    }
    let Some(installed) = installed else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Unknown memory provider: {name}"),
        );
    };
    if let Some(schema_error) = installed.schema_error {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!("Invalid memory provider schema: {schema_error}"),
        );
    }
    let Some(schema) = installed.schema else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Unknown memory provider: {name}"),
        );
    };
    let provider_storage = schema.storage == STORAGE_PROVIDER;
    if !provider_storage && schema.storage != STORAGE_FLAT_JSON {
        return json_error(
            StatusCode::BAD_REQUEST,
            format!(
                "Memory provider {name} declares unsupported config storage {:?}",
                schema.storage
            ),
        );
    }
    // Coerce and validate every field before writing anything, so a bad value saves no secret
    // and does not switch the active provider.
    let mut updates: Vec<(String, Option<Value>)> = Vec::new();
    let mut secrets: Vec<(String, String)> = Vec::new();
    let mut provider_fields = Map::new();
    for field in &schema.fields {
        let Some(raw) = values.get(&field.key) else {
            continue;
        };
        if field.is_secret() {
            let submitted = match raw {
                Value::Null => String::new(),
                Value::String(text) => text.trim().to_owned(),
                other if !other.is_null() => other.to_string().trim().to_owned(),
                _ => String::new(),
            };
            if submitted.is_empty() {
                continue;
            }
            if let Some(env_key) = field.env_key.as_deref().filter(|key| !key.is_empty()) {
                if let Err(error) = validate_env_key(env_key) {
                    return json_error(StatusCode::BAD_REQUEST, format!("{error:#}"));
                }
                secrets.push((env_key.to_owned(), submitted.clone()));
            }
            if provider_storage {
                provider_fields.insert(field.key.clone(), Value::String(submitted));
            }
            continue;
        }
        match coerce_field(field, raw) {
            Ok(Coerced::Unset) => {
                updates.push((field.key.clone(), None));
                if provider_storage {
                    provider_fields.insert(field.key.clone(), Value::Null);
                }
            }
            Ok(Coerced::Value(coerced)) => {
                if provider_storage {
                    provider_fields.insert(field.key.clone(), coerced.clone());
                }
                updates.push((field.key.clone(), Some(coerced)));
            }
            Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
        }
    }
    if provider_storage {
        let mut provider = match resolve_provider(&registry, &root, &name) {
            Ok(provider) => provider,
            Err((status, detail)) => return json_error(status, detail),
        };
        let _guard = super::state_write_lock();
        let saved = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            provider.write_config_fields(&Value::Object(provider_fields), &root)
        }));
        match saved {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                let status = if error == config_write_unimplemented_message(&name) {
                    StatusCode::NOT_IMPLEMENTED
                } else {
                    StatusCode::BAD_REQUEST
                };
                return json_error(status, error);
            }
            Err(_) => {
                return json_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Memory provider {name} failed while writing its config"),
                );
            }
        }
        for (key, value) in &secrets {
            if let Err(error) = write_env_value(&root, key, value) {
                return json_error(StatusCode::BAD_REQUEST, format!("{error:#}"));
            }
        }
        if let Err(error) = activate_memory_provider(&root, &name) {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, error);
        }
        return Json(json!({"ok": true, "active": schema.name})).into_response();
    }
    let _guard = super::state_write_lock();
    let mut stored = match read_flat_json(&root, &schema) {
        Ok(stored) => stored,
        Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
    };
    for (key, value) in &updates {
        match value {
            Some(value) => {
                stored.insert(key.clone(), value.clone());
            }
            None => {
                stored.remove(key);
                if let Some(field) = schema.fields.iter().find(|field| &field.key == key) {
                    for alias in &field.aliases {
                        stored.remove(alias);
                    }
                }
            }
        }
    }
    if let Err(message) = write_flat_json(&root, &schema, &stored) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, message);
    }
    for (key, value) in &secrets {
        if let Err(error) = write_env_value(&root, key, value) {
            return json_error(StatusCode::BAD_REQUEST, format!("{error:#}"));
        }
    }
    if let Err(error) = activate_memory_provider(&root, &schema.name) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, error);
    }
    Json(json!({"ok": true, "active": schema.name})).into_response()
}

/// `GET /api/memory/providers/{name}/oauth/status` — provider OAuth seam status payload.
pub(super) async fn provider_oauth_status(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !valid_oauth_provider_name(&name) {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("unknown memory provider '{name}'"),
        );
    }
    let scoped = match scope::resolve_query(&state, &query, true) {
        Ok(scoped) => scoped,
        Err(response) => return response,
    };
    let driver = state.dashboard.memory_oauth_driver();
    let profile_root = scoped.root;
    let name_for_task = name.clone();
    let result =
        tokio::task::spawn_blocking(move || driver.status(&profile_root, &name_for_task)).await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => oauth_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to read {name} OAuth status"),
        ),
    }
}

/// `POST /api/memory/providers/{name}/oauth/start` — start a provider OAuth flow via the seam.
pub(super) async fn provider_oauth_start(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !valid_oauth_provider_name(&name) {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("unknown memory provider '{name}'"),
        );
    }
    let scoped = match scope::resolve_query(&state, &query, true) {
        Ok(scoped) => scoped,
        Err(response) => return response,
    };
    let driver = state.dashboard.memory_oauth_driver();
    let profile_root = scoped.root;
    let name_for_task = name.clone();
    let result =
        tokio::task::spawn_blocking(move || driver.start(&profile_root, &name_for_task)).await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => oauth_error_response(error),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("Failed to start {name} OAuth"),
        ),
    }
}

fn oauth_error_response(error: MemoryOAuthFlowError) -> Response {
    let status = match &error {
        MemoryOAuthFlowError::NotFound(_) | MemoryOAuthFlowError::Unsupported(_) => {
            StatusCode::NOT_FOUND
        }
        MemoryOAuthFlowError::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    json_error(status, error.detail())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_config::memory_provider::ProviderFieldOption;

    fn schema() -> ProviderConfigSchema {
        ProviderConfigSchema {
            name: "ownprov".to_owned(),
            label: "Own Provider".to_owned(),
            storage: STORAGE_FLAT_JSON.to_owned(),
            docs_url: String::new(),
            fields: vec![
                ProviderField {
                    key: "apiKey".to_owned(),
                    label: "API key".to_owned(),
                    kind: "secret".to_owned(),
                    default: String::new(),
                    description: String::new(),
                    placeholder: String::new(),
                    options: vec![],
                    env_key: Some("OWNPROV_API_KEY".to_owned()),
                    aliases: vec![],
                    env_fallbacks: vec![],
                    inline: false,
                    group: String::new(),
                    info: String::new(),
                    scope: "host".to_owned(),
                    required: false,
                    url: String::new(),
                },
                ProviderField {
                    key: "mode".to_owned(),
                    label: "Mode".to_owned(),
                    kind: "select".to_owned(),
                    default: "one".to_owned(),
                    description: String::new(),
                    placeholder: String::new(),
                    options: vec![
                        ProviderFieldOption {
                            value: "one".to_owned(),
                            label: "One".to_owned(),
                            description: String::new(),
                        },
                        ProviderFieldOption {
                            value: "two".to_owned(),
                            label: "Two".to_owned(),
                            description: String::new(),
                        },
                    ],
                    env_key: None,
                    aliases: vec![],
                    env_fallbacks: vec![],
                    inline: false,
                    group: String::new(),
                    info: String::new(),
                    scope: "host".to_owned(),
                    required: false,
                    url: String::new(),
                },
                ProviderField {
                    key: "saveMessages".to_owned(),
                    label: "Save messages".to_owned(),
                    kind: "bool".to_owned(),
                    default: "true".to_owned(),
                    description: String::new(),
                    placeholder: String::new(),
                    options: vec![],
                    env_key: None,
                    aliases: vec![],
                    env_fallbacks: vec![],
                    inline: false,
                    group: String::new(),
                    info: String::new(),
                    scope: "host".to_owned(),
                    required: false,
                    url: String::new(),
                },
            ],
        }
    }

    #[test]
    fn coercion_matches_dashboard_types_and_rejects_bad_input() {
        let schema = schema();
        let mode = &schema.fields[1];
        assert!(
            matches!(coerce_field(mode, &json!("two")), Ok(Coerced::Value(Value::String(value))) if value == "two")
        );
        assert!(coerce_field(mode, &json!("bad")).is_err());
        let flag = &schema.fields[2];
        assert!(matches!(
            coerce_field(flag, &json!("false")),
            Ok(Coerced::Value(Value::Bool(false)))
        ));
        assert!(matches!(
            coerce_field(flag, &json!("")),
            Ok(Coerced::Value(Value::Bool(false)))
        ));
    }

    #[test]
    fn declared_payload_never_returns_secret_values_and_tracks_presence() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        let schema = schema();
        let directory = profile.join("ownprov");
        fs::create_dir_all(&directory).unwrap();
        fs::write(
            directory.join("config.json"),
            json!({"mode": "two", "saveMessages": false, "apiKey": "stored-secret"}).to_string(),
        )
        .unwrap();
        let config = MemoryProviderConfig::parse("memory:\n  provider: ownprov\n");
        let payload = declared_payload(profile, &config, &schema);
        let fields = payload["fields"].as_array().unwrap();
        let api = fields
            .iter()
            .find(|field| field["key"] == "apiKey")
            .unwrap();
        assert_eq!(api["value"], json!(""));
        assert_eq!(api["is_set"], json!(true));
        assert!(!payload.to_string().contains("stored-secret"));
        let mode = fields.iter().find(|field| field["key"] == "mode").unwrap();
        assert_eq!(mode["value"], json!("two"));
        let save = fields
            .iter()
            .find(|field| field["key"] == "saveMessages")
            .unwrap();
        assert_eq!(save["value"], json!("false"));
        assert_eq!(save["is_set"], json!(true));
    }

    #[test]
    fn status_rows_expose_missing_provider_and_file_sizes() {
        let temporary = tempfile::tempdir().unwrap();
        let profile = temporary.path();
        fs::create_dir_all(profile.join("memories")).unwrap();
        fs::write(profile.join("memories/MEMORY.md"), "12345").unwrap();
        fs::write(profile.join("config.yaml"), "memory:\n  provider: honcho\n").unwrap();
        let raw = read_config(profile).unwrap();
        let config = MemoryProviderConfig::parse(&raw);
        let rows = provider_statuses(profile, &config);
        assert!(rows.iter().any(|row| row.name == "honcho" && row.missing));
        let size = fs::metadata(profile.join("memories/MEMORY.md"))
            .unwrap()
            .len();
        assert_eq!(size, 5);
    }
}
