//! Dashboard custom-provider CRUD/validation (`hermes_cli/web_routers/config_env.py`
//! `/api/providers/custom-endpoints*`).
//!
//! Bounded port of the Desktop custom-endpoint panel:
//! * `GET /api/providers/custom-endpoints` — configured `providers:` entries, legacy
//!   `custom_providers:` rows and a bare direct-config custom route;
//! * `POST /api/providers/custom-endpoints` — upsert with field validation, slug/key
//!   resolution, legacy promotion, model-map/alias normalization, origin-bound credential
//!   guard and `.env` key indirection (keys are never written to `config.yaml`);
//! * `POST /api/providers/custom-endpoints/{id}/activate` — promote an endpoint to the main
//!   model slot;
//! * `DELETE /api/providers/custom-endpoints/{id}` — remove an endpoint and detach a main
//!   route that named it;
//! * `POST /api/providers/custom-endpoints/validate` and `POST /api/providers/validate` —
//!   bounded loopback/HTTP model-list probes with an injectable transport seam.
//!
//! All writes run under the shared profile write lock and use the comment-preserving editor;
//! literal API keys are stored in the profile `.env` behind `key_env`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use hermes_config::document;
use hermes_config::env_file;
use hermes_config::profile_config::read_config;
use hermes_config::secret_refs;
use hermes_providers::capabilities::EFFORT_LADDER;
use serde_json::{Map, Value, json};

use super::super::GatewayState;
use super::{
    is_redacted_credential_preview, json_error, scope, state_write_lock, write_profile_config,
};

const MAX_ENDPOINT_BODY_BYTES: usize = 128 * 1024;
const MAX_NAME_CHARS: usize = 128;
const MAX_MODEL_CHARS: usize = 256;
const MAX_BASE_URL_CHARS: usize = 2048;
const MAX_MODELS: usize = 512;
const ADDRESS_FIELDS: [&str; 4] = ["base_url", "url", "api", "baseUrl"];
const ORIGIN_BOUND_FIELDS: [&str; 11] = [
    "api_key",
    "apiKey",
    "key_env",
    "keyEnv",
    "api_key_env",
    "apiKeyEnv",
    "key_cmd",
    "extra_headers",
    "extraHeaders",
    "headers",
    "authorization",
];

fn has_control(text: &str) -> bool {
    text.chars().any(char::is_control)
}

fn bad_request(message: impl Into<String>) -> (StatusCode, String) {
    (StatusCode::BAD_REQUEST, message.into())
}

/// `coerce_provider_id` + `_custom_endpoint_id`: trim, replace unsafe runs with `-`, strip
/// leading/trailing `-`/`_`, lowercase, fallback `custom`.
pub(super) fn custom_endpoint_id(raw: &str, fallback: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return fallback.to_owned();
    }
    let mut out = String::new();
    let mut last_dash = false;
    for ch in trimmed.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if !last_dash {
            out.push('-');
            last_dash = true;
        }
    }
    let slug = out.trim_matches(['-', '_']).to_owned();
    if slug.is_empty() {
        fallback.to_owned()
    } else {
        slug
    }
}

fn string_field(entry: &Map<String, Value>, names: &[&str]) -> String {
    names
        .iter()
        .find_map(|name| {
            entry
                .get(*name)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_default()
}

fn entry_base_url(entry: &Map<String, Value>) -> String {
    string_field(entry, &["base_url", "url", "api", "baseUrl"])
        .trim_end_matches('/')
        .to_owned()
}

fn canonical_api_mode(raw: &str) -> String {
    let lower = raw.trim().to_ascii_lowercase();
    match lower.as_str() {
        "" => String::new(),
        "chat_completions" | "openai" | "openai_chat" | "openai-chat" | "chat-completions"
        | "chatcompletions" => "chat_completions".to_owned(),
        "anthropic_messages" | "anthropic" | "anthropic-messages" | "messages" => {
            "anthropic_messages".to_owned()
        }
        "codex_responses" | "responses" | "codex-responses" | "codexresponses" => {
            "codex_responses".to_owned()
        }
        _ => String::new(),
    }
}

fn entry_api_mode(entry: &Map<String, Value>) -> String {
    let raw = string_field(entry, &["api_mode", "apiMode"])
        .or_else_empty(|| string_field(entry, &["transport"]));
    canonical_api_mode(&raw)
}

trait EmptyOr: Sized {
    fn or_else_empty(self, fallback: impl FnOnce() -> String) -> String;
}
impl EmptyOr for String {
    fn or_else_empty(self, fallback: impl FnOnce() -> String) -> String {
        if self.is_empty() { fallback() } else { self }
    }
}

fn model_list_from_entry(entry: &Map<String, Value>) -> Vec<String> {
    let mut models = Vec::new();
    let mut seen = BTreeSet::new();
    let default_model = string_field(entry, &["model", "default_model", "defaultModel"]);
    if !default_model.is_empty() && seen.insert(default_model.clone()) {
        models.push(default_model);
    }
    match entry.get("models") {
        Some(Value::Object(map)) => {
            for key in map.keys() {
                let key = key.trim();
                if !key.is_empty() && seen.insert(key.to_owned()) {
                    models.push(key.to_owned());
                }
            }
        }
        Some(Value::Array(items)) => {
            for item in items {
                let Some(text) = item.as_str().map(str::trim).filter(|text| !text.is_empty())
                else {
                    continue;
                };
                if seen.insert(text.to_owned()) {
                    models.push(text.to_owned());
                }
            }
        }
        _ => {}
    }
    models
}

fn api_key_display(entry: &Map<String, Value>) -> (bool, Option<String>) {
    let plaintext = string_field(entry, &["api_key", "apiKey"]);
    if !plaintext.is_empty() {
        return (true, Some("«redacted-secret»".to_owned()));
    }
    let key_env = string_field(entry, &["key_env", "keyEnv", "api_key_env", "apiKeyEnv"]);
    if !key_env.is_empty() {
        return (true, Some(format!("${{{key_env}}}")));
    }
    (false, None)
}

fn model_names_provider(
    model: &Map<String, Value>,
    provider_key: &str,
    entry: &Map<String, Value>,
) -> bool {
    let mut names = BTreeSet::new();
    names.insert(provider_key.trim().to_ascii_lowercase());
    let entry_name = string_field(entry, &["name"]);
    if !entry_name.is_empty() {
        names.insert(entry_name.to_ascii_lowercase());
    }
    let current = string_field(model, &["provider"]).to_ascii_lowercase();
    let current = current
        .strip_prefix("custom:")
        .unwrap_or(&current)
        .to_owned();
    names.contains(&current)
}

#[allow(clippy::too_many_arguments)]
fn endpoint_row(
    endpoint_id: &str,
    name: &str,
    base_url: &str,
    model: &str,
    models: Vec<String>,
    context_length: Value,
    discover_models: bool,
    entry: &Map<String, Value>,
    is_current: bool,
    source: &str,
) -> Value {
    let (has_api_key, api_key_preview) = api_key_display(entry);
    json!({
        "id": endpoint_id,
        "name": name,
        "base_url": base_url,
        "model": model,
        "models": models,
        "api_mode": entry_api_mode(entry),
        "context_length": context_length,
        "discover_models": discover_models,
        "has_api_key": has_api_key,
        "api_key_preview": api_key_preview,
        "is_current": is_current,
        "source": source,
    })
}

fn discover_models(entry: &Map<String, Value>) -> bool {
    match entry.get("discover_models") {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        ),
        _ => true,
    }
}

fn context_length_value(entry: &Map<String, Value>) -> Value {
    entry
        .get("context_length")
        .or_else(|| entry.get("contextLength"))
        .cloned()
        .unwrap_or(Value::Null)
}

fn response_payload(root: &Path) -> Value {
    let raw = read_config(root).unwrap_or_default();
    let doc = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
    let merged = document::merged_config_for_profile(root, &raw).unwrap_or_else(|_| json!({}));
    let model_cfg = merged
        .get("model")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let current_provider = string_field(&model_cfg, &["provider"]);
    let current_model = string_field(&model_cfg, &["default", "name"]);
    let current_base_url = string_field(&model_cfg, &["base_url"]);

    let mut endpoints = Vec::new();
    if let Some(providers) = doc.get("providers").and_then(Value::as_object) {
        for (provider_id, value) in providers {
            let Some(entry) = value.as_object() else {
                continue;
            };
            let base_url = entry_base_url(entry);
            if base_url.is_empty() {
                continue;
            }
            let models = model_list_from_entry(entry);
            let default_model = {
                let configured = string_field(entry, &["model", "default_model", "defaultModel"]);
                if configured.is_empty() {
                    models.first().cloned().unwrap_or_default()
                } else {
                    configured
                }
            };
            endpoints.push(endpoint_row(
                provider_id,
                &{
                    let name = string_field(entry, &["name"]);
                    if name.is_empty() {
                        provider_id.clone()
                    } else {
                        name
                    }
                },
                &base_url,
                &default_model,
                models,
                context_length_value(entry),
                discover_models(entry),
                entry,
                model_names_provider(&model_cfg, provider_id, entry),
                "providers",
            ));
        }
    }
    let mut seen_ids: BTreeSet<String> = endpoints
        .iter()
        .filter_map(|row| row["id"].as_str().map(str::to_owned))
        .collect();
    let is_bare_custom =
        current_provider.eq_ignore_ascii_case("custom") && !current_base_url.is_empty();
    if let Some(legacy) = doc.get("custom_providers").and_then(Value::as_array) {
        for value in legacy {
            let Some(entry) = value.as_object() else {
                continue;
            };
            let name = string_field(entry, &["name"]);
            let base_url = entry_base_url(entry);
            if name.is_empty() || base_url.is_empty() {
                continue;
            }
            let endpoint_id = custom_endpoint_id(&name, "custom");
            if !seen_ids.insert(endpoint_id.clone()) {
                continue;
            }
            let models = model_list_from_entry(entry);
            let default_model = {
                let configured = string_field(entry, &["model", "default_model", "defaultModel"]);
                if configured.is_empty() {
                    models.first().cloned().unwrap_or_default()
                } else {
                    configured
                }
            };
            let is_current = is_bare_custom
                && base_url.trim_end_matches('/') == current_base_url.trim_end_matches('/');
            endpoints.push(endpoint_row(
                &endpoint_id,
                &name,
                &base_url,
                &default_model,
                models,
                context_length_value(entry),
                discover_models(entry),
                entry,
                is_current,
                "custom_providers",
            ));
        }
    }
    if is_bare_custom
        && !endpoints
            .iter()
            .any(|row| row["id"] == "custom" || row["is_current"].as_bool().unwrap_or(false))
    {
        let entry = model_cfg.clone();
        let models = if current_model.is_empty() {
            Vec::new()
        } else {
            vec![current_model.clone()]
        };
        endpoints.insert(
            0,
            endpoint_row(
                "custom",
                "Custom",
                &current_base_url,
                &current_model,
                models,
                context_length_value(&entry),
                true,
                &entry,
                true,
                "direct-config",
            ),
        );
    }
    json!({
        "endpoints": endpoints,
        "current": {
            "provider": current_provider,
            "model": current_model,
            "base_url": current_base_url,
        },
    })
}

/// `GET /api/providers/custom-endpoints`.
pub(super) async fn list_custom_endpoints(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match scope::resolve_query(&state, &query, true) {
        Ok(scoped) => scoped.root,
        Err(response) => return response,
    };
    match tokio::task::spawn_blocking(move || response_payload(&root)).await {
        Ok(payload) => Json(payload).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list custom endpoints",
        ),
    }
}

fn validate_base_url(raw: &str) -> Result<String, String> {
    let base_url = raw.trim().trim_end_matches('/').to_owned();
    if base_url.is_empty() {
        return Err("base_url required".to_owned());
    }
    if base_url.chars().count() > MAX_BASE_URL_CHARS || has_control(&base_url) {
        return Err("base_url is invalid or too long".to_owned());
    }
    let parsed = reqwest::Url::parse(&base_url)
        .map_err(|_| "base_url must include scheme and host".to_owned())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("base_url must include scheme and host".to_owned());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("base_url must not embed credentials".to_owned());
    }
    Ok(base_url)
}

fn validate_text(field: &str, value: &str, max: usize, required: bool) -> Result<String, String> {
    let trimmed = value.trim().to_owned();
    if required && trimmed.is_empty() {
        return Err(format!("{field} required"));
    }
    if trimmed.chars().count() > max || has_control(&trimmed) {
        return Err(format!("{field} is invalid or too long"));
    }
    Ok(trimmed)
}

#[derive(Default)]
struct ModelDetail {
    canonical_model: String,
    reasoning_effort: String,
}

type ParsedEndpointBody = (
    Map<String, Value>,
    Vec<String>,
    BTreeMap<String, ModelDetail>,
    Option<Option<String>>,
);

fn parse_body(payload: &Map<String, Value>) -> Result<ParsedEndpointBody, (StatusCode, String)> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let name = validate_text("name", &name, MAX_NAME_CHARS, true).map_err(|m| bad_request(&m))?;
    let base_url = payload
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let base_url = validate_base_url(&base_url).map_err(|m| bad_request(&m))?;
    let model = payload
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let model =
        validate_text("model", &model, MAX_MODEL_CHARS, true).map_err(|m| bad_request(&m))?;
    let id = match payload.get("id") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => {
            validate_text("id", text, MAX_NAME_CHARS, false).map_err(|m| bad_request(&m))?
        }
        Some(_) => return Err(bad_request("id must be a string")),
    };
    let discover = match payload.get("discover_models") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(bad_request("discover_models must be a boolean")),
    };
    let api_mode = match payload.get("api_mode") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let canonical = canonical_api_mode(text);
            if !text.trim().is_empty() && canonical.is_empty() {
                return Err(bad_request(
                    "api_mode must be one of: chat_completions, codex_responses, anthropic_messages",
                ));
            }
            Some(canonical)
        }
        Some(_) => return Err(bad_request("api_mode must be a string")),
    };
    let context_length = match payload.get("context_length") {
        None | Some(Value::Null) => None,
        Some(Value::Number(number)) => {
            let value = number
                .as_i64()
                .filter(|value| *value > 0)
                .ok_or_else(|| bad_request("context_length must be a positive integer"))?;
            Some(value)
        }
        Some(_) => return Err(bad_request("context_length must be a positive integer")),
    };
    let mut models = Vec::new();
    if let Some(value) = payload.get("models")
        && !value.is_null()
    {
        let Some(items) = value.as_array() else {
            return Err(bad_request("models must be a list of strings"));
        };
        if items.len() > MAX_MODELS {
            return Err(bad_request("models list is too long"));
        }
        for item in items {
            let Some(text) = item.as_str() else {
                return Err(bad_request("models must be a list of strings"));
            };
            let text = validate_text("model id", text, MAX_MODEL_CHARS, false)
                .map_err(|m| bad_request(&m))?;
            if !text.is_empty() && !models.iter().any(|existing| existing == &text) {
                models.push(text);
            }
        }
    }
    let mut details = BTreeMap::new();
    if let Some(value) = payload.get("model_details")
        && !value.is_null()
    {
        {
            let Some(items) = value.as_array() else {
                return Err(bad_request("model_details must be a list"));
            };
            if items.len() > MAX_MODELS {
                return Err(bad_request("model_details list is too long"));
            }
            for item in items {
                let Some(object) = item.as_object() else {
                    return Err(bad_request("model_details entries must be objects"));
                };
                let detail_id = object
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| bad_request("model_details entries need an id"))?;
                let detail_id = validate_text("model detail id", detail_id, MAX_MODEL_CHARS, true)
                    .map_err(|m| bad_request(&m))?;
                let canonical = object
                    .get("canonical_model")
                    .and_then(Value::as_str)
                    .map(|text| validate_text("canonical_model", text, MAX_MODEL_CHARS, false))
                    .transpose()
                    .map_err(|m| bad_request(&m))?
                    .unwrap_or_default();
                let effort_raw = object
                    .get("reasoning_effort")
                    .and_then(Value::as_str)
                    .map(|text| validate_text("reasoning_effort", text, 32, false))
                    .transpose()
                    .map_err(|m| bad_request(&m))?
                    .unwrap_or_default();
                let effort = if effort_raw.is_empty() {
                    String::new()
                } else {
                    let lowered = effort_raw.to_ascii_lowercase();
                    if EFFORT_LADDER.contains(&lowered.as_str()) {
                        lowered
                    } else {
                        return Err(bad_request(
                            "reasoning_effort must be one of: none, minimal, low, medium, high, xhigh, max, ultra",
                        ));
                    }
                };
                details.insert(
                    detail_id,
                    ModelDetail {
                        canonical_model: canonical,
                        reasoning_effort: effort,
                    },
                );
            }
        }
    }
    let make_default = match payload.get("make_default") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err(bad_request("make_default must be a boolean")),
    };
    let api_key = match payload.get("api_key") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => {
            let trimmed = text.trim().to_owned();
            if trimmed.is_empty() {
                Some(None)
            } else {
                if is_redacted_credential_preview(&trimmed) {
                    return Err(bad_request(
                        "Refusing to save a redacted credential preview; re-enter the full secret to replace it.",
                    ));
                }
                if trimmed.starts_with("${") && trimmed.ends_with('}') {
                    return Err(bad_request(
                        "Refusing to save a credential reference here; enter the API key value or leave the field blank.",
                    ));
                }
                Some(Some(trimmed))
            }
        }
        Some(_) => return Err(bad_request("api_key must be a string")),
    };
    let mut out = Map::new();
    out.insert("name".to_owned(), Value::String(name));
    out.insert("base_url".to_owned(), Value::String(base_url));
    out.insert("model".to_owned(), Value::String(model));
    out.insert("id".to_owned(), Value::String(id));
    out.insert("discover_models".to_owned(), Value::Bool(discover));
    if let Some(mode) = api_mode {
        out.insert("api_mode".to_owned(), Value::String(mode));
    }
    if let Some(length) = context_length {
        out.insert("context_length".to_owned(), Value::from(length));
    }
    out.insert("make_default".to_owned(), Value::Bool(make_default));
    Ok((out, models, details, api_key))
}

fn same_origin(left: &str, right: &str) -> bool {
    let Ok(left) = reqwest::Url::parse(left.trim()) else {
        return false;
    };
    let Ok(right) = reqwest::Url::parse(right.trim()) else {
        return false;
    };
    left.scheme().eq_ignore_ascii_case(right.scheme())
        && left.host_str().map(str::to_ascii_lowercase)
            == right.host_str().map(str::to_ascii_lowercase)
        && left.port_or_known_default() == right.port_or_known_default()
}

fn find_provider_entry<'a>(
    providers: &'a Map<String, Value>,
    endpoint_id: &str,
) -> Option<(String, &'a Map<String, Value>)> {
    let wanted = endpoint_id.trim();
    if wanted.is_empty() {
        return None;
    }
    if let Some(entry) = providers.get(wanted).and_then(Value::as_object) {
        return Some((wanted.to_owned(), entry));
    }
    let normalized = custom_endpoint_id(wanted, "");
    if normalized.is_empty() || normalized == wanted {
        return None;
    }
    providers.iter().find_map(|(key, value)| {
        (key.trim() == normalized)
            .then(|| value.as_object().map(|entry| (key.clone(), entry)))
            .flatten()
    })
}

fn pop_legacy_custom_provider(
    document: &mut Value,
    provider_key: &str,
) -> Option<Map<String, Value>> {
    let legacy = document.get_mut("custom_providers")?.as_array_mut()?;
    let index = legacy.iter().position(|entry| {
        entry
            .as_object()
            .and_then(|object| object.get("name"))
            .and_then(Value::as_str)
            .is_some_and(|name| custom_endpoint_id(name, "custom") == provider_key)
    })?;
    let removed = legacy.remove(index);
    removed.as_object().cloned()
}

fn legacy_to_provider_entry(legacy: &Map<String, Value>, provider_key: &str) -> Map<String, Value> {
    let mut entry = Map::new();
    if let Some(name) = legacy.get("name") {
        entry.insert("name".to_owned(), name.clone());
    }
    let base_url = entry_base_url(legacy);
    if !base_url.is_empty() {
        entry.insert("base_url".to_owned(), Value::String(base_url));
    }
    for field in [
        "api_key",
        "key_env",
        "api_key_env",
        "key_cmd",
        "models",
        "models_discovered",
        "context_length",
        "rate_limit_delay",
        "discover_models",
        "extra_body",
        "extra_headers",
        "session_affinity_header",
        "ssl_ca_cert",
        "ssl_verify",
        "catalog_provider",
    ] {
        if let Some(value) = legacy.get(field) {
            entry.insert(field.to_owned(), value.clone());
        }
    }
    if let Some(model) = string_field(legacy, &["model", "default_model"]).into_some() {
        entry.insert("default_model".to_owned(), Value::String(model));
    }
    if let Some(mode) = string_field(legacy, &["api_mode", "transport"]).into_some() {
        entry.insert("api_mode".to_owned(), Value::String(mode));
    }
    entry
        .entry("name".to_owned())
        .or_insert_with(|| Value::String(provider_key.to_owned()));
    entry
}

trait IntoSome: Sized {
    fn into_some(self) -> Option<Self>;
}
impl IntoSome for String {
    fn into_some(self) -> Option<Self> {
        (!self.is_empty()).then_some(self)
    }
}

fn config_references_env(config: &Value, env_name: &str, own_endpoint: &str) -> bool {
    let ref_text = format!("${{{env_name}}}");
    fn walk(value: &Value, env_name: &str, ref_text: &str, own_endpoint: &str) -> bool {
        match value {
            Value::Object(map) => {
                if map
                    .get("key_env")
                    .or_else(|| map.get("keyEnv"))
                    .or_else(|| map.get("api_key_env"))
                    .or_else(|| map.get("apiKeyEnv"))
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.trim() == env_name)
                {
                    return true;
                }
                if map
                    .get("api_key")
                    .or_else(|| map.get("apiKey"))
                    .and_then(Value::as_str)
                    .is_some_and(|text| text.trim() == ref_text)
                {
                    return true;
                }
                map.iter().any(|(key, child)| {
                    if key == "providers"
                        && let Some(providers) = child.as_object()
                    {
                        return providers
                            .iter()
                            .filter(|(provider_id, _)| provider_id.trim() != own_endpoint)
                            .any(|(_, entry)| walk(entry, env_name, ref_text, own_endpoint));
                    }
                    walk(child, env_name, ref_text, own_endpoint)
                })
            }
            Value::Array(items) => items
                .iter()
                .any(|item| walk(item, env_name, ref_text, own_endpoint)),
            _ => false,
        }
    }
    walk(config, env_name, &ref_text, own_endpoint)
}

fn endpoint_env_name(entry: &Map<String, Value>, endpoint_id: &str) -> String {
    let existing = string_field(entry, &["key_env", "keyEnv", "api_key_env", "apiKeyEnv"]);
    if existing.starts_with("HERMES_CUSTOM_") || existing.starts_with("HERMES_PROVIDER_") {
        existing
    } else {
        secret_refs::provider_name_key_env(endpoint_id)
    }
}

fn clear_model_key_fields(model: &mut Map<String, Value>) {
    for field in ["provider", "base_url", "api_key", "key_env", "api_key_env"] {
        model.remove(field);
    }
}

fn detach_main_model_from_provider(
    model: &mut Value,
    provider_key: &str,
    entry: Option<&Map<String, Value>>,
) {
    let Some(model) = model.as_object_mut() else {
        return;
    };
    let matches = {
        let entry_map = entry.cloned().unwrap_or_default();
        model_names_provider(model, provider_key, &entry_map)
    };
    if matches {
        clear_model_key_fields(model);
    }
}

fn normalize_main_model_stub(
    model: &mut Map<String, Value>,
    provider_key: &str,
    model_id: &str,
    base_url: &str,
    key_env: Option<&str>,
    raw_entry: &Map<String, Value>,
) {
    model.insert(
        "provider".to_owned(),
        Value::String(provider_key.to_owned()),
    );
    model.insert("default".to_owned(), Value::String(model_id.to_owned()));
    model.insert("base_url".to_owned(), Value::String(base_url.to_owned()));
    if let Some(env_name) = key_env {
        model.insert("key_env".to_owned(), Value::String(env_name.to_owned()));
        model.remove("api_key");
        model.remove("api");
        model.remove("api_key_env");
    } else {
        model.remove("api_key");
        model.remove("api");
        model.remove("key_env");
        model.remove("api_key_env");
        if let Some(api_key) = string_field(raw_entry, &["api_key", "apiKey"]).into_some()
            && api_key.starts_with("${")
            && api_key.ends_with('}')
        {
            model.insert("api_key".to_owned(), Value::String(api_key));
        }
    }
}

type EndpointChangeResult = (String, Map<String, Value>, bool);

fn apply_endpoint_changes(
    root: &Path,
    raw: &str,
    document_value: &mut Value,
    payload: &Map<String, Value>,
    models: &[String],
    details: &BTreeMap<String, ModelDetail>,
    api_key: &Option<Option<String>>,
) -> Result<EndpointChangeResult, (StatusCode, String)> {
    let internal = |message: String| (StatusCode::INTERNAL_SERVER_ERROR, message);
    let name = payload["name"].as_str().unwrap_or("").to_owned();
    let base_url = payload["base_url"].as_str().unwrap_or("").to_owned();
    let mut model = payload["model"].as_str().unwrap_or("").to_owned();
    let discover = payload["discover_models"].as_bool().unwrap_or(true);
    let make_default = payload["make_default"].as_bool().unwrap_or(false);
    let requested_id = payload["id"].as_str().unwrap_or("");
    let api_mode = payload.get("api_mode").and_then(Value::as_str);
    let context_length = payload.get("context_length").and_then(Value::as_u64);

    let providers_map: Map<String, Value> = document_value
        .get("providers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let lookup_id = if requested_id.trim().is_empty() {
        name.as_str()
    } else {
        requested_id
    };
    let mut stored_key: Option<String> = None;
    let mut existing: Map<String, Value> = Map::new();
    let mut created = true;
    if let Some((key, entry)) = find_provider_entry(&providers_map, lookup_id) {
        stored_key = Some(key);
        existing = entry.clone();
        created = false;
    } else {
        let slug_try = custom_endpoint_id(lookup_id, "custom");
        if let Some(legacy) = pop_legacy_custom_provider(document_value, &slug_try) {
            existing = legacy_to_provider_entry(&legacy, &slug_try);
            stored_key = Some(slug_try.clone());
            created = true;
        }
    }
    let endpoint_id = match &stored_key {
        Some(key) => key.trim().to_owned(),
        None => custom_endpoint_id(lookup_id, "custom"),
    };
    let old_base_url = entry_base_url(&existing);
    let origin_moved = !old_base_url.is_empty() && !same_origin(&old_base_url, &base_url);
    let has_stored_credentials = ORIGIN_BOUND_FIELDS.iter().any(|field| {
        existing.get(*field).is_some_and(|value| {
            !value.is_null() && value.as_str().is_none_or(|text| !text.trim().is_empty())
        })
    });
    if origin_moved && has_stored_credentials && api_key.is_none() {
        return Err(bad_request(format!(
            "The saved API key is for {old_base_url}, not {base_url}. Enter the API key for the new address to save this change."
        )));
    }

    let mut entry = existing.clone();
    if origin_moved {
        for field in ORIGIN_BOUND_FIELDS {
            entry.remove(field);
        }
    }
    for field in ADDRESS_FIELDS {
        if field != "base_url" {
            entry.remove(field);
        }
    }
    entry.insert("name".to_owned(), Value::String(name));
    entry.insert("base_url".to_owned(), Value::String(base_url.clone()));
    entry.insert("model".to_owned(), Value::String(model.clone()));
    entry.insert("discover_models".to_owned(), Value::Bool(discover));
    if let Some(mode) = api_mode {
        entry.remove("transport");
        if mode.is_empty() {
            entry.remove("api_mode");
        } else {
            entry.insert("api_mode".to_owned(), Value::String(mode.to_owned()));
        }
    }
    let mut models_map: Map<String, Value> = match entry.get("models") {
        Some(Value::Object(map)) => map.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(|id| (id.trim().to_owned(), Value::Object(Map::new())))
            .collect(),
        _ => Map::new(),
    };
    let mut candidates: Vec<String> = Vec::new();
    for candidate in models
        .iter()
        .cloned()
        .chain(details.keys().cloned())
        .chain(std::iter::once(model.clone()))
    {
        let candidate = candidate.trim().to_owned();
        if !candidate.is_empty() && !candidates.contains(&candidate) {
            candidates.push(candidate);
        }
    }
    for candidate in &candidates {
        let current = models_map
            .get(candidate)
            .cloned()
            .unwrap_or_else(|| json!({}));
        let mut row = current.as_object().cloned().unwrap_or_default();
        if let Some(detail) = details.get(candidate) {
            if !detail.canonical_model.is_empty() {
                row.insert(
                    "canonical_model".to_owned(),
                    Value::String(detail.canonical_model.clone()),
                );
            }
            if !detail.reasoning_effort.is_empty() {
                row.insert(
                    "reasoning_effort".to_owned(),
                    Value::String(detail.reasoning_effort.clone()),
                );
            }
        }
        models_map.insert(candidate.clone(), Value::Object(row));
    }
    if let Some(length) = context_length {
        entry.insert("context_length".to_owned(), Value::from(length));
        if let Some(row) = models_map.get_mut(&model).and_then(Value::as_object_mut) {
            row.insert("context_length".to_owned(), Value::from(length));
        }
    }
    let mut reasoning_override: Option<(String, String)> = None;
    if let Some(detail) = details.get(&model)
        && !detail.canonical_model.is_empty()
        && detail.canonical_model != model
    {
        let canonical = detail.canonical_model.clone();
        let effort = detail.reasoning_effort.clone();
        if !effort.is_empty() {
            reasoning_override = Some((canonical.clone(), effort));
        }
        model = canonical.clone();
        entry.insert("model".to_owned(), Value::String(canonical.clone()));
        models_map
            .entry(canonical)
            .or_insert_with(|| Value::Object(Map::new()));
    }
    if let Some(canonical) = details
        .get(&model)
        .map(|detail| detail.canonical_model.clone())
        && !canonical.is_empty()
        && canonical != model
    {
        model = canonical;
        entry.insert("model".to_owned(), Value::String(model.clone()));
        models_map
            .entry(model.clone())
            .or_insert_with(|| Value::Object(Map::new()));
    }
    entry.insert("models".to_owned(), Value::Object(models_map));

    // API key lifecycle: literal keys go to `.env`; blank clears the key unless another block
    // still references the variable; missing leaves the stored pointer alone.
    let env_var = endpoint_env_name(&entry, &endpoint_id);
    if let Some(submitted) = api_key {
        match submitted {
            Some(key) => {
                env_file::set_env_value(root, &env_var, key)
                    .map_err(|error| internal(format!("{error:#}")))?;
                entry.insert("key_env".to_owned(), Value::String(env_var));
                entry.remove("api_key");
                entry.remove("apiKey");
            }
            None => {
                let still_used = config_references_env(document_value, &env_var, &endpoint_id);
                if !still_used {
                    let _ = env_file::remove_env_value(root, &env_var);
                }
                entry.remove("key_env");
                entry.remove("keyEnv");
                entry.remove("api_key_env");
                entry.remove("apiKeyEnv");
                entry.remove("api_key");
                entry.remove("apiKey");
            }
        }
    } else if let Some(plaintext) = string_field(&entry, &["api_key", "apiKey"]).into_some()
        && !(plaintext.starts_with("${") && plaintext.ends_with('}'))
    {
        env_file::set_env_value(root, &env_var, &plaintext)
            .map_err(|error| internal(format!("{error:#}")))?;
        entry.insert("key_env".to_owned(), Value::String(env_var));
        entry.remove("api_key");
        entry.remove("apiKey");
    }

    let mut providers = providers_map;
    if let Some(key) = &stored_key
        && key != &endpoint_id
    {
        providers.remove(key);
    }
    providers.insert(endpoint_id.clone(), Value::Object(entry.clone()));

    let mut updated = raw.to_owned();
    let mut document_for_write = document_value.clone();
    if let Some(providers_obj) = document_for_write.as_object_mut() {
        providers_obj.insert("providers".to_owned(), Value::Object(providers));
    }
    let legacy_changed = stored_key.as_deref().is_some_and(|key| key != endpoint_id)
        && document_value.get("custom_providers").is_some();
    if let Some(legacy) = document_value
        .get("custom_providers")
        .and_then(Value::as_array)
    {
        let _ = legacy_changed;
        if legacy.is_empty() {
            if let Some(next) = document::unset_text(&updated, "custom_providers")
                .map_err(|error| internal(format!("{error:#}")))?
            {
                updated = next;
            }
        } else {
            updated = document::set_text(
                &updated,
                "custom_providers",
                &Value::Array(legacy.clone()),
                true,
            )
            .map_err(|error| {
                bad_request(format!("Failed to update custom_providers: {error:#}"))
            })?;
        }
    }
    updated = document::set_text(
        &updated,
        "providers",
        &document_for_write["providers"],
        true,
    )
    .map_err(|error| bad_request(format!("Failed to update providers: {error:#}")))?;

    if let Some((canonical, effort)) = reasoning_override {
        let parsed = document::parse_document(&updated).unwrap_or_else(|_| json!({}));
        let mut agent = parsed
            .get("agent")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut overrides = agent
            .get("reasoning_overrides")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        overrides.insert(canonical, Value::String(effort));
        agent.insert("reasoning_overrides".to_owned(), Value::Object(overrides));
        updated = document::set_text(
            &updated,
            "agent.reasoning_overrides",
            &agent["reasoning_overrides"],
            true,
        )
        .map_err(|error| bad_request(format!("Failed to update reasoning overrides: {error:#}")))?;
    }

    if make_default {
        let parsed = document::parse_document(&updated).unwrap_or_else(|_| json!({}));
        let mut model_map = match parsed.get("model") {
            Some(Value::Object(map)) => map.clone(),
            Some(Value::String(existing)) => {
                let mut map = Map::new();
                map.insert("default".to_owned(), Value::String(existing.clone()));
                map
            }
            _ => Map::new(),
        };
        let key_env = string_field(&entry, &["key_env", "keyEnv", "api_key_env", "apiKeyEnv"]);
        normalize_main_model_stub(
            &mut model_map,
            &endpoint_id,
            &model,
            &base_url,
            (!key_env.is_empty()).then_some(key_env.as_str()),
            &entry,
        );
        updated = document::set_text(&updated, "model", &Value::Object(model_map), true)
            .map_err(|error| bad_request(format!("Failed to update model route: {error:#}")))?;
    }
    write_profile_config(root, &updated)
        .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
    Ok((endpoint_id, entry, created))
}

/// `POST /api/providers/custom-endpoints`.
pub(super) async fn upsert_custom_endpoint(
    State(state): State<GatewayState>,
    Query(query): Query<HashMap<String, String>>,
    body: Bytes,
) -> Response {
    if body.len() > MAX_ENDPOINT_BODY_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Custom endpoint body is too large",
        );
    }
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let (parsed, models, details, api_key) = match parse_body(&payload) {
        Ok(parsed) => parsed,
        Err((status, message)) => return json_error(status, message),
    };
    let requested_profile = payload
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            query
                .get("profile")
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        });
    let root = match scope::resolve_requested(&state, requested_profile.as_deref(), true) {
        Ok(scoped) => scoped.root,
        Err(error) => return json_error(error.status(), error.detail()),
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let _guard = state_write_lock();
        let raw = read_config(&root)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        let mut doc = document::parse_document(&raw)
            .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        let (endpoint_id, _entry, _created) =
            apply_endpoint_changes(&root, &raw, &mut doc, &parsed, &models, &details, &api_key)?;
        let mut response = response_payload(&root);
        if let Some(object) = response.as_object_mut() {
            object.insert("ok".to_owned(), Value::Bool(true));
            object.insert("id".to_owned(), Value::String(endpoint_id));
        }
        Ok(response)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, message))) => json_error(status, message),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to save custom endpoint",
        ),
    }
}

/// `POST /api/providers/custom-endpoints/{endpoint_id}/activate`.
pub(super) async fn activate_custom_endpoint(
    State(state): State<GatewayState>,
    AxumPath(endpoint_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match scope::resolve_query(&state, &query, true) {
        Ok(scoped) => scoped.root,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let _guard = state_write_lock();
        let raw = read_config(&root)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        let mut doc = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
        let providers = doc
            .get("providers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let (stored_key, entry) =
            if let Some((key, entry)) = find_provider_entry(&providers, &endpoint_id) {
                (key.trim().to_owned(), entry.clone())
            } else {
                let provider_key = custom_endpoint_id(&endpoint_id, "custom");
                let Some(legacy) = pop_legacy_custom_provider(&mut doc, &provider_key) else {
                    return Err((
                        StatusCode::NOT_FOUND,
                        "custom endpoint not found".to_owned(),
                    ));
                };
                let converted = legacy_to_provider_entry(&legacy, &provider_key);
                let mut providers = providers;
                providers.insert(provider_key.clone(), Value::Object(converted.clone()));
                if let Some(object) = doc.as_object_mut() {
                    object.insert("providers".to_owned(), Value::Object(providers));
                }
                (provider_key, converted)
            };
        let base_url = entry_base_url(&entry);
        let models = model_list_from_entry(&entry);
        let model = {
            let configured = string_field(&entry, &["model", "default_model", "defaultModel"]);
            if configured.is_empty() {
                models.first().cloned().unwrap_or_default()
            } else {
                configured
            }
        };
        if model.is_empty() || base_url.is_empty() {
            return Err((
                StatusCode::BAD_REQUEST,
                "custom endpoint is incomplete".to_owned(),
            ));
        }
        let parsed = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
        let mut model_map = match parsed.get("model") {
            Some(Value::Object(map)) => map.clone(),
            Some(Value::String(existing)) => {
                let mut map = Map::new();
                map.insert("default".to_owned(), Value::String(existing.clone()));
                map
            }
            _ => Map::new(),
        };
        let key_env = string_field(&entry, &["key_env", "keyEnv", "api_key_env", "apiKeyEnv"]);
        normalize_main_model_stub(
            &mut model_map,
            &stored_key,
            &model,
            &base_url,
            (!key_env.is_empty()).then_some(key_env.as_str()),
            &entry,
        );
        let mut updated = document::set_text(&raw, "model", &Value::Object(model_map), true)
            .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        let original_providers = document::parse_document(&raw)
            .unwrap_or_else(|_| json!({}))
            .get("providers")
            .cloned();
        if doc.get("providers").cloned() != original_providers
            && let Some(providers_value) = doc.get("providers")
        {
            updated = document::set_text(&updated, "providers", providers_value, true)
                .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        }
        if let Some(legacy) = doc.get("custom_providers").and_then(Value::as_array) {
            if legacy.is_empty() {
                if let Some(next) = document::unset_text(&updated, "custom_providers")
                    .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?
                {
                    updated = next;
                }
            } else {
                updated = document::set_text(
                    &updated,
                    "custom_providers",
                    &Value::Array(legacy.clone()),
                    true,
                )
                .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
            }
        }
        write_profile_config(&root, &updated)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
        Ok(json!({
            "ok": true,
            "provider": stored_key,
            "model": model,
        }))
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, message))) => json_error(status, message),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to activate custom endpoint",
        ),
    }
}

/// `DELETE /api/providers/custom-endpoints/{endpoint_id}`.
pub(super) async fn delete_custom_endpoint(
    State(state): State<GatewayState>,
    AxumPath(endpoint_id): AxumPath<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let root = match scope::resolve_query(&state, &query, true) {
        Ok(scoped) => scoped.root,
        Err(response) => return response,
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value, (StatusCode, String)> {
        let _guard = state_write_lock();
        let raw = read_config(&root)
            .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, format!("{error:#}")))?;
        let mut doc = document::parse_document(&raw).unwrap_or_else(|_| json!({}));
        let mut providers = doc
            .get("providers")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let (provider_key, entry) =
            if let Some((stored_key, found)) = find_provider_entry(&providers, &endpoint_id) {
                let found = found.clone();
                let stored_key = stored_key.trim().to_owned();
                providers.remove(&stored_key);
                (stored_key, Some(found))
            } else {
                let slug = custom_endpoint_id(&endpoint_id, "custom");
                if let Some(legacy) = pop_legacy_custom_provider(&mut doc, &slug) {
                    (slug.clone(), Some(legacy_to_provider_entry(&legacy, &slug)))
                } else {
                    return Err((
                        StatusCode::NOT_FOUND,
                        "custom endpoint not found".to_owned(),
                    ));
                }
            };
        let mut updated = raw.clone();
        if let Some(object) = doc.as_object_mut() {
            object.insert("providers".to_owned(), Value::Object(providers));
        }
        if let Some(providers_value) = doc.get("providers") {
            updated = document::set_text(&updated, "providers", providers_value, true)
                .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        }
        if let Some(legacy) = doc.get("custom_providers").and_then(Value::as_array) {
            if legacy.is_empty() {
                if let Some(next) = document::unset_text(&updated, "custom_providers")
                    .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?
                {
                    updated = next;
                }
            } else {
                updated = document::set_text(
                    &updated,
                    "custom_providers",
                    &Value::Array(legacy.clone()),
                    true,
                )
                .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
            }
        }
        let mut parsed = document::parse_document(&updated).unwrap_or_else(|_| json!({}));
        if let Some(model) = parsed.get_mut("model") {
            detach_main_model_from_provider(model, &provider_key, entry.as_ref());
            updated = document::set_text(&updated, "model", model, true)
                .map_err(|error| (StatusCode::BAD_REQUEST, format!("{error:#}")))?;
        }
        let env_var = entry
            .as_ref()
            .map(|item| endpoint_env_name(item, &provider_key))
            .unwrap_or_else(|| secret_refs::custom_endpoint_key_env(&provider_key));
        let still_used = config_references_env(&doc, &env_var, &provider_key);
        if !still_used {
            let _ = env_file::remove_env_value(&root, &env_var);
        }
        write_profile_config(&root, &updated)
            .map_err(|message| (StatusCode::INTERNAL_SERVER_ERROR, message))?;
        let mut response = response_payload(&root);
        if let Some(object) = response.as_object_mut() {
            object.insert("ok".to_owned(), Value::Bool(true));
        }
        Ok(response)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err((status, message))) => json_error(status, message),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to delete custom endpoint",
        ),
    }
}

fn parse_model_probe_payload(payload: &Value) -> (Vec<String>, Vec<Value>) {
    let items = payload
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| payload.as_array());
    let Some(items) = items else {
        return (Vec::new(), Vec::new());
    };
    let mut ids = Vec::new();
    let mut details = Vec::new();
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(id) = object
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        ids.push(id.to_owned());
        let mut detail = Map::new();
        detail.insert("id".to_owned(), Value::String(id.to_owned()));
        if let Some(canonical) = object
            .get("canonical_model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            detail.insert(
                "canonical_model".to_owned(),
                Value::String(canonical.to_owned()),
            );
        }
        if let Some(effort) = object
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            detail.insert(
                "reasoning_effort".to_owned(),
                Value::String(effort.to_owned()),
            );
        }
        details.push(Value::Object(detail));
    }
    (ids, details)
}

fn probe_models_endpoint(
    base_url: &str,
    api_key: &str,
) -> (String, Option<reqwest::blocking::Response>) {
    let base = base_url.trim().trim_end_matches('/').to_owned();
    let alternate = if base.to_ascii_lowercase().ends_with("/v1") {
        base[..base.len() - 3].trim_end_matches('/').to_owned()
    } else {
        format!("{base}/v1")
    };
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(8))
        .redirect(reqwest::redirect::Policy::none())
        .build();
    let Ok(client) = client else {
        return (base, None);
    };
    let mut resolved = base.clone();
    let mut response = None;
    for candidate in [base, alternate] {
        let mut request = client
            .get(format!("{candidate}/models"))
            .header("Accept", "application/json");
        if !api_key.trim().is_empty() {
            request = request.header("Authorization", format!("Bearer {}", api_key.trim()));
        }
        let Ok(candidate_response) = request.send() else {
            continue;
        };
        let is_success = candidate_response.status().is_success();
        let status = candidate_response.status().as_u16();
        let replace = response
            .as_ref()
            .is_none_or(|existing: &reqwest::blocking::Response| {
                is_success || existing.status().as_u16() == 404
            });
        if replace {
            resolved = candidate.clone();
            response = Some(candidate_response);
        }
        if is_success {
            break;
        }
        if status == 404
            && response
                .as_ref()
                .is_some_and(|existing| existing.status().is_success())
        {
            break;
        }
    }
    (resolved, response)
}

/// `POST /api/providers/custom-endpoints/validate`.
pub(super) async fn validate_custom_endpoint(
    State(_state): State<GatewayState>,
    body: Bytes,
) -> Response {
    if body.len() > MAX_ENDPOINT_BODY_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Custom endpoint body is too large",
        );
    }
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let base_url = payload
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_owned();
    if base_url.is_empty() {
        return Json(json!({
            "ok": false,
            "reachable": true,
            "message": "Enter an endpoint URL first.",
            "models": [],
            "model_details": [],
        }))
        .into_response();
    }
    if let Err(message) = validate_base_url(&base_url) {
        return json_error(StatusCode::BAD_REQUEST, message);
    }
    let api_key = payload
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if is_redacted_credential_preview(&api_key) {
        return json_error(
            StatusCode::BAD_REQUEST,
            "Refusing to save a redacted credential preview; re-enter the full secret to replace it.",
        );
    }
    let requested_mode = payload
        .get("api_mode")
        .and_then(Value::as_str)
        .map(canonical_api_mode)
        .unwrap_or_default();
    let requested_model = payload
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let result = tokio::task::spawn_blocking(move || {
        let (resolved, response) = probe_models_endpoint(&base_url, &api_key);
        let Some(response) = response else {
            return json!({
                "ok": false,
                "reachable": false,
                "message": format!("Could not reach {base_url}/models."),
                "models": [],
                "model_details": [],
            });
        };
        let status = response.status().as_u16();
        if status == 401 || status == 403 {
            return json!({
                "ok": false,
                "reachable": true,
                "message": "The endpoint rejected the API key.",
                "models": [],
                "model_details": [],
            });
        }
        if !(200..300).contains(&status) {
            return json!({
                "ok": false,
                "reachable": true,
                "message": format!("Endpoint returned HTTP {status}."),
                "models": [],
                "model_details": [],
            });
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_owned();
        let text = response.text().unwrap_or_default();
        let parsed: Option<Value> = serde_json::from_str(&text).ok();
        let (ids, details) = parsed
            .as_ref()
            .map(parse_model_probe_payload)
            .unwrap_or_default();
        if ids.is_empty() {
            let message = if parsed.is_none() {
                format!(
                    "Connected to {resolved}/models, but it returned {} instead of a JSON model list — the URL may be an SPA catch-all or a wrong base URL, not an OpenAI-compatible API.",
                    if content_type.is_empty() {
                        "a non-JSON body".to_owned()
                    } else {
                        content_type
                    }
                )
            } else {
                format!(
                    "Connected to {resolved}/models, but it advertised no models. Start a model on that endpoint and try again."
                )
            };
            return json!({
                "ok": false,
                "reachable": true,
                "message": message,
                "models": [],
                "model_details": [],
                "resolved_base_url": resolved,
            });
        }
        let mode = if requested_mode.is_empty() {
            hermes_providers::ApiMode::infer_from_url(&resolved).wire_name().to_owned()
        } else {
            requested_mode
        };
        let probe_model = if requested_model.is_empty() {
            ids.first().cloned().unwrap_or_default()
        } else {
            requested_model
        };
        let route = match mode.as_str() {
            "chat_completions" => "/chat/completions",
            "codex_responses" => "/responses",
            "anthropic_messages" => "/messages",
            _ => "",
        };
        let mut missing = String::new();
        if !route.is_empty()
            && !probe_model.is_empty()
            && let Ok(client) = reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(8))
                .redirect(reqwest::redirect::Policy::none())
                .build()
        {
                let payload = match mode.as_str() {
                    "anthropic_messages" => json!({
                        "model": probe_model,
                        "max_tokens": 1,
                        "messages": [{"role": "user", "content": "hi"}],
                    }),
                    "codex_responses" => json!({
                        "model": probe_model,
                        "input": "hi",
                        "max_output_tokens": 16,
                    }),
                    _ => json!({
                        "model": probe_model,
                        "max_tokens": 1,
                        "messages": [{"role": "user", "content": "hi"}],
                    }),
                };
                let mut request = client
                    .post(format!("{resolved}{route}"))
                    .header("Accept", "application/json")
                    .json(&payload);
                if mode == "anthropic_messages" {
                    request = request.header("anthropic-version", "2023-06-01");
                    if !api_key.is_empty() {
                        request = request
                            .header("Authorization", format!("Bearer {api_key}"))
                            .header("x-api-key", api_key.clone());
                    }
                } else if !api_key.is_empty() {
                    request = request.header("Authorization", format!("Bearer {api_key}"));
                }
                if let Ok(probe_response) = request.send() {
                    let status = probe_response.status().as_u16();
                    if matches!(status, 404 | 405 | 501) {
                        let label = match mode.as_str() {
                            "anthropic_messages" => "Anthropic Messages",
                            "codex_responses" => "Responses API",
                            _ => "Chat Completions",
                        };
                        missing = format!(
                            "{resolved}/models answered, but POST {route} returned HTTP {status}: this host does not serve the {label} API. Pick the API mode it does serve."
                        );
                    }
                }
        }
        json!({
            "ok": missing.is_empty(),
            "reachable": true,
            "message": missing,
            "models": ids,
            "model_details": details,
            "transport_checked": mode,
            "resolved_base_url": resolved,
        })
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to validate custom endpoint",
        ),
    }
}

/// `POST /api/providers/validate` (credential / local-endpoint probe).
pub(super) async fn validate_provider_credential(
    State(_state): State<GatewayState>,
    body: Bytes,
) -> Response {
    if body.len() > MAX_ENDPOINT_BODY_BYTES {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "Provider validation body is too large",
        );
    }
    let Ok(Value::Object(payload)) = serde_json::from_slice::<Value>(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "Invalid JSON in request body");
    };
    let key = payload
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let value = payload
        .get("value")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    if value.is_empty() {
        return Json(json!({
            "ok": false,
            "reachable": true,
            "message": "Enter a value first.",
        }))
        .into_response();
    }
    if key == "OPENAI_BASE_URL" {
        if let Err(message) = validate_base_url(&value) {
            return json_error(StatusCode::BAD_REQUEST, message);
        }
        let api_key = payload
            .get("api_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let base = value.trim().trim_end_matches('/').to_owned();
        let result = tokio::task::spawn_blocking(move || {
            let (resolved, response) = probe_models_endpoint(&base, &api_key);
            let Some(response) = response else {
                return json!({
                    "ok": false,
                    "reachable": false,
                    "message": format!("Could not reach {resolved}/models."),
                });
            };
            let status = response.status().as_u16();
            let text = response.text().unwrap_or_default();
            let parsed: Option<Value> = serde_json::from_str(&text).ok();
            let (models, details) = parsed
                .as_ref()
                .map(parse_model_probe_payload)
                .unwrap_or_default();
            if models.is_empty() && !(200..300).contains(&status) {
                return json!({
                    "ok": false,
                    "reachable": true,
                    "message": format!("{resolved}/models answered HTTP {status}."),
                    "models": [],
                    "model_details": [],
                });
            }
            json!({
                "ok": true,
                "reachable": true,
                "message": "",
                "models": models,
                "model_details": details,
                "resolved_base_url": resolved,
            })
        })
        .await;
        return match result {
            Ok(value) => Json(value).into_response(),
            Err(_) => json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to validate provider endpoint",
            ),
        };
    }
    let probe = match key.as_str() {
        "OPENROUTER_API_KEY" => Some(("https://openrouter.ai/api/v1/key", true)),
        "OPENAI_API_KEY" => Some(("https://api.openai.com/v1/models", true)),
        "XAI_API_KEY" => Some(("https://api.x.ai/v1/models", true)),
        "GEMINI_API_KEY" => Some((
            "https://generativelanguage.googleapis.com/v1beta/models",
            false,
        )),
        _ => None,
    };
    let Some((url, bearer)) = probe else {
        return Json(json!({
            "ok": true,
            "reachable": false,
            "message": "",
        }))
        .into_response();
    };
    let result = tokio::task::spawn_blocking(move || {
        let Ok(client) = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
        else {
            return json!({
                "ok": false,
                "reachable": false,
                "message": "Could not reach the provider to verify the key.",
            });
        };
        let mut request = client.get(url).header("Accept", "application/json");
        request = if bearer {
            request.header("Authorization", format!("Bearer {value}"))
        } else {
            request.header("x-goog-api-key", value)
        };
        match request.send() {
            Err(_) => json!({
                "ok": false,
                "reachable": false,
                "message": "Could not reach the provider to verify the key.",
            }),
            Ok(response) => {
                let status = response.status().as_u16();
                if status == 401 || status == 403 {
                    json!({
                        "ok": false,
                        "reachable": true,
                        "message": "That API key was rejected. Double-check it and try again.",
                    })
                } else if status == 429 || (200..300).contains(&status) {
                    json!({"ok": true, "reachable": true, "message": ""})
                } else {
                    json!({
                        "ok": false,
                        "reachable": true,
                        "message": format!("Provider returned HTTP {status} for this key."),
                    })
                }
            }
        }
    })
    .await;
    match result {
        Ok(value) => Json(value).into_response(),
        Err(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to validate provider credential",
        ),
    }
}

/// Router fragment for custom-endpoint and provider validation routes.
pub(super) fn router() -> axum::Router<GatewayState> {
    use axum::routing::{delete, get, post};
    axum::Router::new()
        .route(
            "/api/providers/custom-endpoints",
            get(list_custom_endpoints).post(upsert_custom_endpoint),
        )
        .route(
            "/api/providers/custom-endpoints/validate",
            post(validate_custom_endpoint),
        )
        .route(
            "/api/providers/custom-endpoints/{endpoint_id}/activate",
            post(activate_custom_endpoint),
        )
        .route(
            "/api/providers/custom-endpoints/{endpoint_id}",
            delete(delete_custom_endpoint),
        )
        .route(
            "/api/providers/validate",
            post(validate_provider_credential),
        )
}
