//! Per-task `auxiliary.<task>` settings read by production auxiliary callers.
//!
//! Bounded port of the task-config read in `agent/auxiliary_client.py::_resolve_task_provider_model`
//! and `hermes_cli/goals.py::{_goal_judge_setting,_goal_judge_timeout}`: route fields reuse
//! [`crate::model::AuxiliaryRoute`], while `model`, `timeout`, `max_tokens`, `reasoning_effort` and
//! `extra_body` are parsed for callers that run a one-shot auxiliary call (goal judge, `/loop
//! --until`, `/goal draft`, and other tasks routed through the same client).

use serde_json::Value;
use std::path::Path;

use crate::model::{AuxiliaryRoute, ReasoningConfig, parse_reasoning_effort_value};

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AuxiliaryTaskSettings {
    /// Task-owned endpoint route (`provider` non-auto, `base_url` or `api_key`). `None` means the
    /// call follows the main route with [`Self::model`] applied when set.
    pub route: Option<AuxiliaryRoute>,
    /// Explicit `auxiliary.<task>.model`, including a model override on the main route.
    pub model: Option<String>,
    pub timeout_seconds: Option<f64>,
    pub max_tokens: Option<u64>,
    pub reasoning_effort: Option<ReasoningConfig>,
    pub extra_body: Option<Value>,
    pub enabled: Option<bool>,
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
        api_mode: text(task, "api_mode"),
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

/// Parse `auxiliary.<task>` from a raw `config.yaml`-shaped JSON value.
pub fn settings_from_document(document: &Value, task: &str) -> AuxiliaryTaskSettings {
    let Some(block) = task_block(document, task) else {
        return AuxiliaryTaskSettings::default();
    };
    let model = text(block, "model").filter(|model| !model.eq_ignore_ascii_case("auto"));
    AuxiliaryTaskSettings {
        route: route_from_task(block),
        model,
        timeout_seconds: block.get("timeout").and_then(positive_f64),
        max_tokens: block.get("max_tokens").and_then(positive_u64),
        reasoning_effort: text(block, "reasoning_effort")
            .and_then(|value| parse_reasoning_effort_value(&value)),
        extra_body: block
            .get("extra_body")
            .filter(|value| value.is_object())
            .cloned(),
        enabled: bool_value(block, "enabled"),
    }
}

/// Parse task settings from a raw config document (no shipped defaults layered in).
pub fn parse_task_settings(source: &str, task: &str) -> Result<AuxiliaryTaskSettings, String> {
    let document = crate::document::parse_document(source).map_err(|error| error.to_string())?;
    Ok(settings_from_document(&document, task))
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
}
