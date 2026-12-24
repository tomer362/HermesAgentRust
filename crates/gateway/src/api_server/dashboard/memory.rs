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
//!   read/write with secret write-only semantics and native type coercion.
//!
//! Provider code is not executed here; panels read `config_schema.json` beside a profile
//! plugin and store non-secret values in `<profile>/<name>/config.json` while secrets go to
//! the profile `.env` under the field's `env_key`.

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
    KIND_BOOL, KIND_JSON, KIND_NUMBER, KIND_SELECT, MemoryProviderConfig, ProviderConfigSchema,
    ProviderField, ProviderStatusRow, STORAGE_FLAT_JSON, STORAGE_PROVIDER, find_installed_provider,
    is_core_memory_provider, is_valid_provider_name, provider_status, provider_statuses,
    validate_env_key, write_env_value,
};
use hermes_tools::profile_config::read_config;
use hermes_tools::profile_store::{write_config, write_private_json};

use super::super::GatewayState;

fn json_error(status: StatusCode, detail: impl Into<String>) -> Response {
    (status, Json(json!({"detail": detail.into()}))).into_response()
}

fn valid_dashboard_provider_name(name: &str) -> bool {
    is_valid_provider_name(name) && !name.contains('.')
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

fn field_present(profile: &Path, field: &ProviderField, values: &Map<String, Value>) -> bool {
    if field.is_secret() {
        let env = ProfileEnv::load(profile);
        let env_set = field
            .env_key
            .iter()
            .chain(field.env_fallbacks.iter())
            .any(|key| {
                env.resolve(key, |name| std::env::var(name).ok())
                    .is_some_and(|value| !value.trim().is_empty())
            });
        if env_set {
            return true;
        }
    }
    values
        .get(&field.key)
        .or_else(|| field.aliases.iter().find_map(|alias| values.get(alias)))
        .is_some_and(|value| match value {
            Value::Null => false,
            Value::String(text) => !text.trim().is_empty(),
            _ => true,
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
    let fields: Vec<Value> = schema
        .fields
        .iter()
        .map(|field| {
            let mut entry = field.dashboard_json();
            let present = field_present(profile, field, &stored);
            if field.is_secret() {
                entry["value"] = json!("");
                entry["is_set"] = json!(present);
            } else {
                let native = stored
                    .get(&field.key)
                    .or_else(|| field.aliases.iter().find_map(|alias| stored.get(alias)));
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
            if !field.placeholder.is_empty() {
                entry["placeholder"] = json!(field.placeholder);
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

/// `GET /api/memory`.
pub(super) async fn status(State(state): State<GatewayState>) -> Json<Value> {
    let raw = read_config(&state.profile_root).unwrap_or_default();
    let config = MemoryProviderConfig::parse(&raw);
    let rows: Vec<Value> = provider_statuses(&state.profile_root, &config)
        .iter()
        .map(ProviderStatusRow::to_json)
        .collect();
    let file_size = |name: &str| -> u64 {
        let path = state.profile_root.join("memories").join(name);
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
}

#[derive(serde::Deserialize)]
struct ProviderSelect {
    provider: Option<String>,
}

/// `PUT /api/memory/provider`.
pub(super) async fn select_provider(State(state): State<GatewayState>, body: Bytes) -> Response {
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
        let raw = read_config(&state.profile_root).unwrap_or_default();
        let config = MemoryProviderConfig::parse(&raw);
        let Some(row) = provider_status(&state.profile_root, &config, &provider) else {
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
    let raw = match read_config(&state.profile_root) {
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
    if let Err(error) = write_config(&state.profile_root, &updated) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}"));
    }
    Json(json!({"ok": true, "active": provider})).into_response()
}

#[derive(serde::Deserialize)]
struct MemoryResetBody {
    target: Option<String>,
}

/// `POST /api/memory/reset`.
pub(super) async fn reset_memory(State(state): State<GatewayState>, body: Bytes) -> Response {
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
        let path = state.profile_root.join("memories").join(file);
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
    let installed = find_installed_provider(&state.profile_root, &name);
    let raw = read_config(&state.profile_root).unwrap_or_default();
    let config = MemoryProviderConfig::parse(&raw);
    let Some(installed) = installed else {
        if query.get("surface").map(String::as_str) == Some("declared") {
            return Json(json!({"name": name, "label": name, "docs_url": "", "fields": []}))
                .into_response();
        }
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Unknown memory provider: {name}"),
        );
    };
    let Some(schema) = installed.schema else {
        if let Some(schema_error) = installed.schema_error {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("Invalid memory provider schema: {schema_error}"),
            );
        }
        if query.get("surface").map(String::as_str) == Some("declared") {
            return Json(json!({"name": name, "label": name, "docs_url": "", "fields": []}))
                .into_response();
        }
        return Json(json!({
            "name": name,
            "label": name,
            "fields": [],
            "setup": installed.status_payload(),
        }))
        .into_response();
    };
    if let Err(error) = read_flat_json(&state.profile_root, &schema) {
        return json_error(StatusCode::BAD_REQUEST, error);
    }
    Json(declared_payload(&state.profile_root, &config, &schema)).into_response()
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

/// `POST /api/memory/providers/{name}/setup` — bounded dependency/readiness report.
///
/// Upstream persists submitted setup values and runs provider pip/external dependency commands.
/// This port never executes provider code or commands: it validates the provider, reports any
/// declared `external_dependencies` as `not_run`, and returns the current readiness/missing-env
/// status. Submitted `values` are refused so callers use `PUT .../config` instead.
pub(super) async fn setup_provider(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !valid_dashboard_provider_name(&name) {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Unknown memory provider: {name}"),
        );
    }
    if !body.is_empty() {
        match serde_json::from_slice::<Value>(&body) {
            Ok(Value::Object(object)) => match object.get("values") {
                None | Some(Value::Null) => {}
                Some(Value::Object(values)) if values.is_empty() => {}
                Some(Value::Object(_)) => {
                    return json_error(
                        StatusCode::BAD_REQUEST,
                        "Setup values are not persisted by this route; use PUT /api/memory/providers/{name}/config.",
                    );
                }
                Some(_) => {
                    return json_error(StatusCode::BAD_REQUEST, "values must be a JSON object");
                }
            },
            Ok(Value::Null) => {}
            _ => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
        }
    }
    let Some(installed) = find_installed_provider(&state.profile_root, &name) else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Unknown memory provider: {name}"),
        );
    };
    let raw = read_config(&state.profile_root).unwrap_or_default();
    let config = MemoryProviderConfig::parse(&raw);
    let Some(row) = provider_status(&state.profile_root, &config, &name) else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Unknown memory provider: {name}"),
        );
    };
    let declarations = installed
        .manifest
        .as_ref()
        .and_then(|manifest| manifest.get("external_dependencies"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let results: Vec<Value> = if declarations.is_empty() {
        vec![json!({
            "kind": "setup",
            "name": name,
            "status": "no_declared_steps",
            "command": "",
            "returncode": null,
            "stdout": "",
            "stderr": "",
        })]
    } else {
        declarations
            .iter()
            .take(8)
            .enumerate()
            .map(|(index, declaration)| {
                let dependency_name = declaration
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.trim().is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("dependency-{}", index + 1));
                json!({
                    "kind": "external_check",
                    "name": dependency_name,
                    "status": "not_run",
                    "command": "",
                    "returncode": null,
                    "stdout": "",
                    "stderr": "",
                })
            })
            .collect()
    };
    Json(json!({
        "ok": true,
        "provider": name,
        "executed": false,
        "results": results,
        "status": row.to_json(),
        "missing_env": row.missing_env,
        "note": "Provider setup commands are not executed in this build; status reflects the existing configuration.",
    }))
    .into_response()
}

/// `PUT /api/memory/providers/{name}/config`.
pub(super) async fn put_provider_config(
    State(state): State<GatewayState>,
    AxumPath(name): AxumPath<String>,
    body: Bytes,
) -> Response {
    if !valid_dashboard_provider_name(&name) {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("Unknown memory provider: {name}"),
        );
    }
    let value: Value = match serde_json::from_slice(&body) {
        Ok(value) => value,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body"),
    };
    let values = value
        .get("values")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(installed) = find_installed_provider(&state.profile_root, &name) else {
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
    if schema.storage == STORAGE_PROVIDER {
        return json_error(
            StatusCode::NOT_IMPLEMENTED,
            format!("memory provider {name} declares storage=provider but cannot write it"),
        );
    }
    if schema.storage != STORAGE_FLAT_JSON {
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
            if !submitted.is_empty()
                && let Some(env_key) = field.env_key.as_deref().filter(|key| !key.is_empty())
            {
                if let Err(error) = validate_env_key(env_key) {
                    return json_error(StatusCode::BAD_REQUEST, format!("{error:#}"));
                }
                secrets.push((env_key.to_owned(), submitted));
            }
            continue;
        }
        match coerce_field(field, raw) {
            Ok(Coerced::Unset) => updates.push((field.key.clone(), None)),
            Ok(Coerced::Value(coerced)) => updates.push((field.key.clone(), Some(coerced))),
            Err(message) => return json_error(StatusCode::BAD_REQUEST, message),
        }
    }
    let _guard = super::state_write_lock();
    let mut stored = match read_flat_json(&state.profile_root, &schema) {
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
    if let Err(message) = write_flat_json(&state.profile_root, &schema, &stored) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, message);
    }
    for (key, value) in &secrets {
        if let Err(error) = write_env_value(&state.profile_root, key, value) {
            return json_error(StatusCode::BAD_REQUEST, format!("{error:#}"));
        }
    }
    let raw = match read_config(&state.profile_root) {
        Ok(raw) => raw,
        Err(error) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")),
    };
    let updated = match document::set_text(
        &raw,
        "memory.provider",
        &Value::String(schema.name.clone()),
        false,
    ) {
        Ok(updated) => updated,
        Err(error) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")),
    };
    if let Err(error) = write_config(&state.profile_root, &updated) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}"));
    }
    Json(json!({"ok": true, "active": schema.name})).into_response()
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
