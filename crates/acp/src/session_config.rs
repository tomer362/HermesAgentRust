//! ACP model picker, config options and service-tier inventory helpers.
//!
//! Bounded mirror of upstream `acp_adapter/model_catalog.py` and
//! `acp_adapter/gateway_session_meta.py`: the current model always appears, the provider's static
//! catalog contributes rows when known (capped per provider), `configOptions` exposes the edit
//! mode, model, reasoning effort and (when the route supports it) service tier pickers.

use std::collections::HashMap;
use std::path::Path;

use serde_json::{Value, json};

pub const EDIT_APPROVAL_POLICY_CONFIG_ID: &str = "edit_approval_policy";
pub const REASONING_CONFIG_ID: &str = "reasoning_effort";
pub const SERVICE_TIER_CONFIG_ID: &str = "service_tier";
pub const MAX_MODELS_PER_PROVIDER: usize = 200;

pub const SERVICE_TIER_LABELS: &[(&str, &str)] = &[
    ("normal", "Normal"),
    ("fast", "Fast"),
    ("auto", "Auto"),
    ("cold", "Cold"),
    ("ultrafast", "Ultrafast"),
];

pub const REASONING_LEVELS: &[&str] = &[
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

pub fn policy_for_mode(mode: &str) -> &'static str {
    match mode {
        "accept_edits" => "workspace_session",
        "dont_ask" => "session",
        _ => "ask",
    }
}

pub fn mode_for_policy(policy: &str) -> &'static str {
    match policy.trim().to_ascii_lowercase().as_str() {
        "workspace_session" | "accept_edits" => "accept_edits",
        "session" | "dont_ask" => "dont_ask",
        _ => "default",
    }
}

pub fn service_tier_supported(model: &str, provider: &str) -> bool {
    let model = model.trim();
    if model.is_empty() {
        return false;
    }
    let provider_lower = provider.trim().to_ascii_lowercase();
    let normalized = hermes_providers::catalog::normalize_provider(&provider_lower);
    if hermes_providers::capabilities::is_anthropic_fast_mode_model(model) {
        return provider_lower.is_empty()
            || normalized == "anthropic"
            || provider_lower == "anthropic";
    }
    if hermes_providers::catalog::is_openai_fast_model(model) {
        return provider_lower.is_empty()
            || matches!(
                normalized.as_str(),
                "openai" | "openai-api" | "openai-codex"
            )
            || matches!(
                provider_lower.as_str(),
                "openai" | "openai-api" | "openai-codex"
            );
    }
    false
}

fn model_choice(provider: &str, model: &str) -> String {
    let provider = provider.trim();
    let model = model.trim();
    if provider.is_empty() || provider == "fixture" {
        model.to_owned()
    } else {
        format!("{provider}:{model}")
    }
}

fn split_choice(choice: &str) -> (String, String) {
    match choice.split_once(':') {
        Some((provider, model)) if !provider.is_empty() && !model.is_empty() => {
            (provider.to_owned(), model.to_owned())
        }
        _ => (String::new(), choice.to_owned()),
    }
}

/// Build the ACP `models` state (`currentModelId` + bounded `availableModels`).
pub fn model_state(model: &str, provider: &str, _profile_root: Option<&Path>) -> Option<Value> {
    let model = model.trim();
    if model.is_empty() {
        return None;
    }
    let provider = provider.trim();
    let current = model_choice(provider, model);
    let mut seen = std::collections::HashSet::new();
    let mut rows = Vec::new();
    let provider_label = if provider.is_empty() {
        "model".to_owned()
    } else {
        hermes_providers::catalog::provider_label(provider)
    };
    rows.push(json!({
        "modelId": current,
        "name": model,
        "description": format!("Provider: {provider_label} • current"),
    }));
    seen.insert(current.clone());
    if !provider.is_empty() && !matches!(provider, "fixture" | "fake") {
        let normalized = hermes_providers::catalog::normalize_provider(provider);
        for catalog_model in hermes_providers::catalog::static_catalog(&normalized)
            .iter()
            .take(MAX_MODELS_PER_PROVIDER.saturating_sub(1))
        {
            let row_choice = model_choice(provider, catalog_model);
            if !seen.insert(row_choice.clone()) {
                continue;
            }
            rows.push(json!({
                "modelId": row_choice,
                "name": catalog_model,
                "description": format!("Provider: {provider_label}"),
            }));
        }
    }
    Some(json!({
        "currentModelId": current,
        "availableModels": rows,
    }))
}

fn select_option(
    id: &str,
    name: &str,
    category: &str,
    current: Value,
    options: Vec<(&str, &str)>,
) -> Value {
    json!({
        "id": id,
        "name": name,
        "category": category,
        "type": "select",
        "currentValue": current,
        "options": options
            .into_iter()
            .map(|(value, label)| json!({"value": value, "name": label}))
            .collect::<Vec<_>>(),
    })
}

/// Build the ACP `configOptions` list from the session mode, model state and config values.
pub fn config_options(
    models: Option<&Value>,
    mode: &str,
    config: &HashMap<String, String>,
) -> Vec<Value> {
    let mut options = vec![select_option(
        EDIT_APPROVAL_POLICY_CONFIG_ID,
        "Edits",
        "mode",
        json!(policy_for_mode(mode)),
        vec![
            ("ask", "Default"),
            ("workspace_session", "Accept Edits"),
            ("session", "Don't Ask"),
        ],
    )];
    if let Some(models) = models {
        let current = models
            .get("currentModelId")
            .and_then(Value::as_str)
            .unwrap_or("");
        let rows: Vec<(&str, &str)> = models
            .get("availableModels")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        Some((
                            row.get("modelId").and_then(Value::as_str)?,
                            row.get("name").and_then(Value::as_str).unwrap_or(""),
                        ))
                    })
                    .collect()
            })
            .unwrap_or_default();
        options.push(select_option(
            "model",
            "Model",
            "model",
            json!(current),
            rows,
        ));
    }
    let effort = config
        .get(REASONING_CONFIG_ID)
        .map(String::as_str)
        .filter(|value| REASONING_LEVELS.contains(value));
    let current_effort = effort.unwrap_or("default");
    let effort_choices: Vec<(&str, &str)> = if effort.is_some() {
        REASONING_LEVELS
            .iter()
            .map(|level| (*level, *level))
            .collect()
    } else {
        std::iter::once(("default", "default"))
            .chain(REASONING_LEVELS.iter().map(|level| (*level, *level)))
            .collect()
    };
    options.push(select_option(
        REASONING_CONFIG_ID,
        "Reasoning effort",
        "thought_level",
        json!(current_effort),
        effort_choices,
    ));
    if let Some(models) = models
        && let Some(current_model_id) = models.get("currentModelId").and_then(Value::as_str)
    {
        let (provider, model) = split_choice(current_model_id);
        let provider = if provider.is_empty() {
            current_model_id
                .split_once(':')
                .map(|(provider, _)| provider.to_owned())
                .unwrap_or_default()
        } else {
            provider
        };
        if service_tier_supported(&model, &provider) {
            let current = config
                .get(SERVICE_TIER_CONFIG_ID)
                .map(String::as_str)
                .filter(|value| SERVICE_TIER_LABELS.iter().any(|(key, _)| key == value))
                .unwrap_or("normal");
            options.push(select_option(
                SERVICE_TIER_CONFIG_ID,
                "Service tier",
                "other",
                json!(current),
                SERVICE_TIER_LABELS
                    .iter()
                    .map(|(key, label)| (*key, *label))
                    .collect(),
            ));
        }
    }
    options
}

pub fn service_tier_value(value: &str) -> bool {
    SERVICE_TIER_LABELS.iter().any(|(key, _)| *key == value)
}

pub fn reasoning_value(value: &str) -> bool {
    value == "default" || REASONING_LEVELS.contains(&value)
}

pub fn option_by_id<'a>(options: &'a [Value], id: &str) -> Option<&'a Value> {
    options
        .iter()
        .find(|option| option.get("id").and_then(Value::as_str) == Some(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_state_lists_current_and_provider_catalog_rows() {
        let state = model_state("gpt-6.1-sol", "openai", None).unwrap();
        assert_eq!(state["currentModelId"], "openai:gpt-6.1-sol");
        let rows = state["availableModels"].as_array().unwrap();
        assert_eq!(rows[0]["modelId"], "openai:gpt-6.1-sol");
        assert!(rows.len() > 1);
        assert!(rows.len() <= MAX_MODELS_PER_PROVIDER + 1);
        let fallback = model_state("fake-model", "fake", None).unwrap();
        assert_eq!(fallback["currentModelId"], "fake:fake-model");
        assert_eq!(fallback["availableModels"].as_array().unwrap().len(), 1);
        assert!(model_state("", "openai", None).is_none());
    }

    #[test]
    fn config_options_expose_mode_model_effort_and_service_tier_when_supported() {
        let models = model_state("gpt-6.1-sol", "openai", None).unwrap();
        let mut config = HashMap::new();
        config.insert(SERVICE_TIER_CONFIG_ID.to_owned(), "fast".to_owned());
        let options = config_options(Some(&models), "accept_edits", &config);
        assert_eq!(
            option_by_id(&options, EDIT_APPROVAL_POLICY_CONFIG_ID).unwrap()["currentValue"],
            "workspace_session"
        );
        assert_eq!(
            option_by_id(&options, "model").unwrap()["currentValue"],
            "openai:gpt-6.1-sol"
        );
        let effort = option_by_id(&options, REASONING_CONFIG_ID).unwrap();
        assert_eq!(effort["currentValue"], "default");
        let tier = option_by_id(&options, SERVICE_TIER_CONFIG_ID).unwrap();
        assert_eq!(tier["currentValue"], "fast");
        assert_eq!(tier["options"].as_array().unwrap().len(), 5);
        let unsupported = model_state("fake-model", "fake", None).unwrap();
        let options = config_options(Some(&unsupported), "default", &config);
        assert!(option_by_id(&options, SERVICE_TIER_CONFIG_ID).is_none());
        assert!(service_tier_supported("gpt-6.1-sol", "openai"));
        assert!(!service_tier_supported("gpt-6.1-sol", "fixture"));
        assert!(service_tier_supported("claude-opus-4-8", "anthropic"));
    }
}
