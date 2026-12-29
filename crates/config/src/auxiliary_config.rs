//! Per-task `auxiliary.<task>` settings read by production auxiliary callers.
//!
//! Bounded port of the task-config read in `agent/auxiliary_client.py::_resolve_task_provider_model`
//! and `hermes_cli/goals.py::{_goal_judge_setting,_goal_judge_timeout}`: route fields reuse
//! [`crate::model::AuxiliaryRoute`], while `model`, `timeout`, `max_tokens`, `reasoning_effort` and
//! `extra_body` are parsed for callers that run a one-shot auxiliary call (goal judge, `/loop
//! --until`, `/goal draft`, and other tasks routed through the same client).

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use crate::auxiliary_task::{PluginAuxiliaryTask, auxiliary_task_config};
use crate::model::{AuxiliaryRoute, ReasoningConfig, parse_reasoning_effort_value};

/// One `auxiliary.<task>.fallback_chain` entry: a complete route to try after the primary
/// candidate fails, plus the entry's own timeout when configured.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AuxiliaryFallbackEntry {
    pub route: AuxiliaryRoute,
    pub timeout_seconds: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AuxiliaryTaskSettings {
    /// Task-owned endpoint route (`provider` non-auto, `base_url` or `api_key`). `None` means the
    /// call follows the main route with [`Self::model`] applied when set.
    pub route: Option<AuxiliaryRoute>,
    /// Explicit `auxiliary.<task>.model`, including a model override on the main route.
    pub model: Option<String>,
    pub timeout_seconds: Option<f64>,
    pub max_tokens: Option<u64>,
    /// Raw `auxiliary.<task>.max_input_tokens` (signed; `<= 0` disables a caller budget).
    pub max_input_tokens: Option<i64>,
    pub reasoning_effort: Option<ReasoningConfig>,
    /// The raw `reasoning_effort` string before validation, so callers can warn on invalid values.
    pub reasoning_effort_raw: Option<String>,
    pub extra_body: Option<Value>,
    /// `auxiliary.<task>.extra_tools`: trimmed, deduplicated tool names for dispatch whitelists.
    pub extra_tools: Vec<String>,
    pub enabled: Option<bool>,
    /// Ordered fallback candidates from `auxiliary.<task>.fallback_chain`.
    pub fallback_chain: Vec<AuxiliaryFallbackEntry>,
    /// `auxiliary.transient_retries` (clamped 0..=6); `None` keeps the client default (2).
    pub transient_retries: Option<u8>,
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn bool_value(value: &Value, key: &str) -> Option<bool> {
    match value.get(key)? {
        Value::Bool(flag) => Some(*flag),
        Value::Number(number) => Some(number.as_f64().is_some_and(|value| value != 0.0)),
        Value::String(text) => {
            let text = text.trim().to_ascii_lowercase();
            Some(!matches!(
                text.as_str(),
                "0" | "false" | "no" | "off" | "none" | ""
            ))
        }
        _ => None,
    }
}

fn positive_f64(value: &Value) -> Option<f64> {
    let number = match value {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    (number.is_finite() && number > 0.0).then_some(number)
}

fn positive_u64(value: &Value) -> Option<u64> {
    let number = match value {
        Value::Number(number) => number.as_u64().or_else(|| {
            number
                .as_f64()
                .filter(|number| number.is_finite() && *number > 0.0)
                .map(|number| number as u64)
        })?,
        Value::String(text) => text.trim().parse::<u64>().ok()?,
        _ => return None,
    };
    (number > 0).then_some(number)
}

/// Python `int()`-like parsing for signed auxiliary overrides (`max_input_tokens`).
fn signed_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().or_else(|| {
            number
                .as_f64()
                .filter(|number| number.is_finite())
                .map(|number| number.trunc() as i64)
        }),
        Value::String(text) => text.trim().parse::<i64>().ok(),
        Value::Bool(flag) => Some(i64::from(*flag)),
        _ => None,
    }
}

fn extra_tools(value: &Value) -> Vec<String> {
    let mut tools: Vec<String> = Vec::new();
    for item in value.as_array().into_iter().flatten() {
        let Some(name) = item.as_str().map(str::trim).filter(|name| !name.is_empty()) else {
            continue;
        };
        if !tools.iter().any(|existing| existing == name) {
            tools.push(name.to_owned());
        }
    }
    tools
}

fn route_from_task(task: &Value) -> Option<AuxiliaryRoute> {
    let provider = text(task, "provider")
        .map(|provider| provider.to_ascii_lowercase())
        .filter(|provider| provider != "auto");
    let base_url = text(task, "base_url");
    let api_key = text(task, "api_key");
    if provider.is_none() && base_url.is_none() && api_key.is_none() {
        return None;
    }
    let model = text(task, "model").filter(|model| !model.eq_ignore_ascii_case("auto"));
    let entra_scope = text(task, "entra_scope")
        .or_else(|| task.get("entra").and_then(|entra| text(entra, "scope")));
    Some(AuxiliaryRoute {
        provider,
        model,
        base_url,
        api_key,
        key_env: text(task, "key_env").or_else(|| text(task, "api_key_env")),
        api_mode: text(task, "api_mode").or_else(|| text(task, "transport")),
        region: text(task, "region"),
        deployment: text(task, "deployment").or_else(|| text(task, "deployment_name")),
        api_version: text(task, "api_version").or_else(|| text(task, "azure_api_version")),
        auth_mode: text(task, "auth_mode").map(|value| value.to_ascii_lowercase()),
        credentials: text(task, "credentials")
            .or_else(|| text(task, "credentials_path"))
            .or_else(|| text(task, "credentials_file")),
        profile: text(task, "profile").or_else(|| text(task, "aws_profile")),
        project_id: text(task, "project_id"),
        entra_scope,
    })
}

/// Effective `auxiliary.<task>` block. The curator slot also accepts the deprecated
/// `curator.auxiliary.{provider,model,...}` block when `auxiliary.curator` does not name both a
/// provider and model (upstream `agent/curator.py::_resolve_review_runtime`).
fn task_block<'a>(document: &'a Value, task: &str) -> Option<&'a Value> {
    let aux_block = document
        .get("auxiliary")
        .and_then(Value::as_object)
        .and_then(|auxiliary| auxiliary.get(task))
        .filter(|block| block.is_object());
    if task == "curator" {
        let has_task_route = aux_block.is_some_and(|block| {
            text(block, "provider").is_some_and(|provider| !provider.eq_ignore_ascii_case("auto"))
                && text(block, "model").is_some()
        });
        if !has_task_route
            && let Some(legacy) = document
                .get("curator")
                .and_then(|curator| curator.get("auxiliary"))
                .filter(|block| block.is_object())
            && text(legacy, "provider").is_some()
            && text(legacy, "model").is_some()
        {
            return Some(legacy);
        }
    }
    aux_block
}

fn fallback_chain_from_task(task: &Value) -> Vec<AuxiliaryFallbackEntry> {
    let Some(entries) = task.get("fallback_chain").and_then(Value::as_array) else {
        return Vec::new();
    };
    entries
        .iter()
        .filter_map(|entry| {
            if !entry.is_object() {
                return None;
            }
            // Upstream requires a concrete provider on every configured fallback entry.
            let provider = text(entry, "provider")?.to_ascii_lowercase();
            if provider == "auto" {
                return None;
            }
            let mut route = route_from_task(entry)?;
            route.provider = Some(provider);
            Some(AuxiliaryFallbackEntry {
                route,
                timeout_seconds: entry.get("timeout").and_then(positive_f64),
            })
        })
        .collect()
}

fn transient_retries_from_document(document: &Value) -> Option<u8> {
    let raw = document
        .get("auxiliary")
        .and_then(Value::as_object)
        .and_then(|auxiliary| auxiliary.get("transient_retries"))?;
    let value = match raw {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value.trunc() as i64))?,
        Value::String(text) => text.trim().parse::<i64>().ok()?,
        _ => return None,
    };
    Some(value.clamp(0, 6) as u8)
}

fn settings_from_block(
    block: Option<&Value>,
    transient_retries: Option<u8>,
) -> AuxiliaryTaskSettings {
    let Some(block) = block.filter(|block| block.is_object()) else {
        return AuxiliaryTaskSettings {
            transient_retries,
            ..AuxiliaryTaskSettings::default()
        };
    };
    let model = text(block, "model").filter(|model| !model.eq_ignore_ascii_case("auto"));
    let reasoning_effort_raw = text(block, "reasoning_effort");
    AuxiliaryTaskSettings {
        route: route_from_task(block),
        model,
        timeout_seconds: block.get("timeout").and_then(positive_f64),
        max_tokens: block.get("max_tokens").and_then(positive_u64),
        max_input_tokens: block.get("max_input_tokens").and_then(signed_i64),
        reasoning_effort: reasoning_effort_raw
            .as_deref()
            .and_then(parse_reasoning_effort_value),
        reasoning_effort_raw,
        extra_body: block
            .get("extra_body")
            .filter(|value| value.is_object())
            .cloned(),
        extra_tools: block
            .get("extra_tools")
            .map(extra_tools)
            .unwrap_or_default(),
        enabled: bool_value(block, "enabled"),
        fallback_chain: fallback_chain_from_task(block),
        transient_retries,
    }
}

/// Parse `auxiliary.<task>` from a raw `config.yaml`-shaped JSON value.
pub fn settings_from_document(document: &Value, task: &str) -> AuxiliaryTaskSettings {
    let block = task_block(document, task);
    settings_from_block(block, transient_retries_from_document(document))
}

/// Parse `auxiliary.<task>` with plugin-registered task defaults and `inherit_from`
/// resolution (`agent/auxiliary_task_config.py::_get_auxiliary_task_config`).
pub fn settings_from_document_with_plugins(
    document: &Value,
    task: &str,
    registered: &BTreeMap<String, PluginAuxiliaryTask>,
) -> AuxiliaryTaskSettings {
    let block = Value::Object(auxiliary_task_config(task, document, registered));
    settings_from_block(Some(&block), transient_retries_from_document(document))
}

/// Parse task settings from a raw config document (no shipped defaults layered in).
pub fn parse_task_settings(source: &str, task: &str) -> Result<AuxiliaryTaskSettings, String> {
    let document = crate::document::parse_document(source).map_err(|error| error.to_string())?;
    Ok(settings_from_document(&document, task))
}

/// [`parse_task_settings`] with plugin auxiliary-task registrations for `inherit_from`/defaults.
pub fn parse_task_settings_with_plugins(
    source: &str,
    task: &str,
    registered: &BTreeMap<String, PluginAuxiliaryTask>,
) -> Result<AuxiliaryTaskSettings, String> {
    let document = crate::document::parse_document(source).map_err(|error| error.to_string())?;
    Ok(settings_from_document_with_plugins(
        &document, task, registered,
    ))
}

/// Parse task settings from the profile's config with defaults, env references and secret refs
/// resolved (the production path).
pub fn task_settings_for_profile(
    root: &Path,
    source: &str,
    task: &str,
) -> Result<AuxiliaryTaskSettings, String> {
    let document = crate::document::merged_config_for_profile(root, source)
        .map_err(|error| error.to_string())?;
    Ok(settings_from_document(&document, task))
}

/// [`task_settings_for_profile`] with plugin auxiliary-task registrations layered in.
pub fn task_settings_for_profile_with_plugins(
    root: &Path,
    source: &str,
    task: &str,
    registered: &BTreeMap<String, PluginAuxiliaryTask>,
) -> Result<AuxiliaryTaskSettings, String> {
    let document = crate::document::merged_config_for_profile(root, source)
        .map_err(|error| error.to_string())?;
    Ok(settings_from_document_with_plugins(
        &document, task, registered,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_goal_judge_route_and_limits() {
        let settings = parse_task_settings(
            "auxiliary:\n  goal_judge:\n    provider: deepseek\n    model: deepseek-flash\n    timeout: 120\n    max_tokens: 2048\n    reasoning_effort: none\n    extra_body: {thinking: {type: disabled}}\n",
            "goal_judge",
        )
        .unwrap();
        let route = settings.route.expect("route");
        assert_eq!(route.provider.as_deref(), Some("deepseek"));
        assert_eq!(route.model.as_deref(), Some("deepseek-flash"));
        assert_eq!(settings.model.as_deref(), Some("deepseek-flash"));
        assert_eq!(settings.timeout_seconds, Some(120.0));
        assert_eq!(settings.max_tokens, Some(2048));
        assert_eq!(settings.reasoning_effort, Some(ReasoningConfig::Disabled));
        assert_eq!(
            settings.extra_body,
            Some(json!({"thinking": {"type": "disabled"}}))
        );
    }

    #[test]
    fn auto_route_keeps_a_model_override_and_ignores_bad_numbers() {
        let settings = parse_task_settings(
            "auxiliary:\n  goal_judge:\n    provider: auto\n    model: cheap\n    timeout: fast\n    max_tokens: 0\n",
            "goal_judge",
        )
        .unwrap();
        assert!(settings.route.is_none());
        assert_eq!(settings.model.as_deref(), Some("cheap"));
        assert_eq!(settings.timeout_seconds, None);
        assert_eq!(settings.max_tokens, None);
        assert_eq!(
            parse_task_settings("", "goal_judge").unwrap(),
            AuxiliaryTaskSettings::default()
        );
    }

    #[test]
    fn profile_settings_resolve_env_defaults_and_secret_references() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "CUSTOM_KEY=sk-from-env\n").unwrap();
        let settings = task_settings_for_profile(
            dir.path(),
            "auxiliary:\n  goal_judge:\n    provider: custom\n    base_url: http://127.0.0.1:1/v1\n    api_key: ${CUSTOM_KEY}\n",
            "goal_judge",
        )
        .unwrap();
        assert_eq!(
            settings.route.unwrap().api_key.as_deref(),
            Some("sk-from-env")
        );
        // The merged defaults carry the shipped 60s timeout when the user does not set one.
        assert_eq!(settings.timeout_seconds, Some(60.0));
    }
    #[test]
    fn curator_slot_prefers_auxiliary_block_then_legacy_then_main() {
        let modern = parse_task_settings(
            "curator:\n  auxiliary:\n    provider: legacy\n    model: legacy-model\nauxiliary:\n  curator:\n    provider: deepseek\n    model: curator-modern\n    timeout: 120\n",
            "curator",
        )
        .unwrap();
        assert_eq!(
            modern.route.as_ref().unwrap().provider.as_deref(),
            Some("deepseek")
        );
        assert_eq!(modern.model.as_deref(), Some("curator-modern"));

        let legacy = parse_task_settings(
            "curator:\n  auxiliary:\n    provider: legacy\n    model: legacy-model\n    timeout: 90\nauxiliary:\n  curator:\n    provider: auto\n    model: \"\"\n",
            "curator",
        )
        .unwrap();
        assert_eq!(
            legacy.route.as_ref().unwrap().provider.as_deref(),
            Some("legacy")
        );
        assert_eq!(
            legacy.route.as_ref().unwrap().model.as_deref(),
            Some("legacy-model")
        );
        assert_eq!(legacy.model.as_deref(), Some("legacy-model"));
        assert_eq!(legacy.timeout_seconds, Some(90.0));

        let main = parse_task_settings(
            "curator:\n  auxiliary:\n    provider: legacy\n    model: \"\"\nauxiliary:\n  curator:\n    provider: auto\n",
            "curator",
        )
        .unwrap();
        assert!(main.route.is_none());
        assert!(main.model.is_none());
    }

    #[test]
    fn parses_fallback_chain_entries_with_their_own_route_and_timeout() {
        let settings = parse_task_settings(
            "auxiliary:\n  goal_judge:\n    provider: custom\n    model: primary\n    base_url: http://127.0.0.1:1/v1\n    fallback_chain:\n      - provider: custom\n        model: backup\n        base_url: http://127.0.0.1:2/v1\n        transport: responses\n        timeout: 45\n      - provider: auto\n        model: ignored\n      - model: no-provider\n      - provider: openrouter\n        model: pooled\n        timeout: -1\n",
            "goal_judge",
        )
        .unwrap();
        assert_eq!(settings.fallback_chain.len(), 2);
        let first = &settings.fallback_chain[0];
        assert_eq!(first.route.provider.as_deref(), Some("custom"));
        assert_eq!(first.route.model.as_deref(), Some("backup"));
        assert_eq!(first.route.api_mode.as_deref(), Some("responses"));
        assert_eq!(first.timeout_seconds, Some(45.0));
        let second = &settings.fallback_chain[1];
        assert_eq!(second.route.provider.as_deref(), Some("openrouter"));
        assert_eq!(second.timeout_seconds, None);
    }

    #[test]
    fn transient_retries_clamp_and_ignore_garbage() {
        assert_eq!(
            parse_task_settings("auxiliary: {transient_retries: 99}\n", "mcp")
                .unwrap()
                .transient_retries,
            Some(6)
        );
        assert_eq!(
            parse_task_settings("auxiliary: {transient_retries: -4}\n", "mcp")
                .unwrap()
                .transient_retries,
            Some(0)
        );
        assert_eq!(
            parse_task_settings("auxiliary: {transient_retries: soon}\n", "mcp")
                .unwrap()
                .transient_retries,
            None
        );
    }

    #[test]
    fn plugin_task_defaults_and_inherit_from_resolve_into_settings() {
        use crate::auxiliary_task::build_plugin_auxiliary_task;

        let mut registered = BTreeMap::new();
        let entry = build_plugin_auxiliary_task(
            "plug",
            "plug",
            "plug_aux",
            "Plug Aux",
            "d",
            Some(
                json!({"timeout": 90, "max_tokens": 111})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
            Some("compression"),
            &registered,
        )
        .unwrap();
        registered.insert("plug_aux".to_owned(), entry);
        let source = "plugins:\n  entries:\n    plug:\n      llm:\n        allow_task_override: true\nauxiliary:\n  compression:\n    provider: custom\n    model: base-model\n    base_url: http://127.0.0.1:1/v1\n    max_tokens: 77\n    fallback_chain:\n      - provider: custom\n        model: backup\n        base_url: http://127.0.0.1:2/v1\n";
        let settings = parse_task_settings_with_plugins(source, "plug_aux", &registered).unwrap();
        let route = settings.route.expect("inherited route");
        assert_eq!(route.provider.as_deref(), Some("custom"));
        assert_eq!(route.model.as_deref(), Some("base-model"));
        assert_eq!(route.base_url.as_deref(), Some("http://127.0.0.1:1/v1"));
        assert_eq!(settings.timeout_seconds, Some(90.0));
        assert_eq!(settings.max_tokens, Some(111));
        assert_eq!(settings.fallback_chain.len(), 1);
        assert_eq!(
            settings.fallback_chain[0].route.model.as_deref(),
            Some("backup")
        );

        // Pinning a route on the task replaces the inherited route as a unit.
        let pinned = format!("{source}  plug_aux:\n    provider: anthropic\n    model: claude-x\n");
        let settings = parse_task_settings_with_plugins(&pinned, "plug_aux", &registered).unwrap();
        let route = settings.route.expect("pinned route");
        assert_eq!(route.provider.as_deref(), Some("anthropic"));
        assert_eq!(route.model.as_deref(), Some("claude-x"));
        assert_eq!(route.base_url, None);
        // Without the override grant a core-rooted inheritance carries no route.
        let ungranted = source.replace("        allow_task_override: true\n", "");
        let settings =
            parse_task_settings_with_plugins(&ungranted, "plug_aux", &registered).unwrap();
        assert!(settings.route.is_none());
        assert_eq!(settings.timeout_seconds, Some(90.0));
    }

    #[test]
    fn parses_review_input_budget_extra_tools_and_raw_effort() {
        let settings = parse_task_settings(
            "auxiliary:\n  background_review:\n    max_input_tokens: '250000'\n    reasoning_effort: ludicrous\n    extra_tools: [\" propose_shared_memory \", propose_shared_memory, '', 7]\n",
            "background_review",
        )
        .unwrap();
        assert_eq!(settings.max_input_tokens, Some(250_000));
        assert_eq!(
            settings.extra_tools,
            vec!["propose_shared_memory".to_owned()]
        );
        assert_eq!(settings.reasoning_effort_raw.as_deref(), Some("ludicrous"));
        assert_eq!(settings.reasoning_effort, None);

        let disabled = parse_task_settings(
            "auxiliary:\n  background_review:\n    max_input_tokens: 0\n    extra_tools: not-a-list\n",
            "background_review",
        )
        .unwrap();
        assert_eq!(disabled.max_input_tokens, Some(0));
        assert!(disabled.extra_tools.is_empty());
        let malformed = parse_task_settings(
            "auxiliary:\n  background_review:\n    max_input_tokens: soon\n",
            "background_review",
        )
        .unwrap();
        assert_eq!(malformed.max_input_tokens, None);
    }
}
