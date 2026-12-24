//! Mixture-of-Agents configuration (`hermes_cli/moa_config.py`).
//!
//! Pure read-time normalization and write-time validation for `moa.*`: named presets with
//! reference model slots and an aggregator, flat legacy compatibility fields, temperature /
//! timeout / fan-out / degraded-reference-policy coercion and privacy-filter normalization.
//! The dashboard `GET/PUT /api/model/moa` routes and the CLI share this shape.

use serde_json::{Map, Value, json};

pub const DEFAULT_MOA_PRESET_NAME: &str = "default";

/// Default MoA reference models (`DEFAULT_MOA_REFERENCE_MODELS`).
pub const DEFAULT_MOA_REFERENCE_MODELS: &[(&str, &str)] = &[
    ("openai-codex", "gpt-6.1-sol"),
    ("openrouter", "deepseek/deepseek-v4-pro"),
];

/// Default MoA aggregator (`DEFAULT_MOA_AGGREGATOR`).
pub const DEFAULT_MOA_AGGREGATOR: (&str, &str) = ("openrouter", "anthropic/claude-opus-4.8");

const FLAT_PRESET_KEYS: [&str; 8] = [
    "reference_models",
    "aggregator",
    "reference_temperature",
    "aggregator_temperature",
    "reference_timeout",
    "degraded_reference_policy",
    "fanout",
    "enabled",
];

const VALID_EFFORTS: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra",
];

fn clean_reasoning_effort(value: Option<&Value>) -> Option<String> {
    let raw = match value? {
        Value::String(text) => text.trim().to_ascii_lowercase(),
        Value::Bool(true) => return None,
        Value::Bool(false) => "none".to_owned(),
        _ => return None,
    };
    VALID_EFFORTS.contains(&raw.as_str()).then_some(raw)
}

fn coerce_bool(value: Option<&Value>, default: bool) -> bool {
    match value {
        None | Some(Value::Null) => default,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => true,
            "0" | "false" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(_) => default,
    }
}

fn coerce_float(value: Option<&Value>) -> Option<f64> {
    let number = match value? {
        Value::Number(number) => number.as_f64()?,
        Value::String(text) => text.trim().parse::<f64>().ok()?,
        _ => return None,
    };
    number.is_finite().then_some(number)
}

fn coerce_positive_float(value: Option<&Value>) -> Option<f64> {
    coerce_float(value).filter(|number| *number > 0.0)
}

fn coerce_reference_timeout(value: Option<&Value>) -> Option<f64> {
    match value {
        Some(Value::Bool(_)) => None,
        _ => coerce_positive_float(value),
    }
}

fn coerce_int(value: Option<&Value>) -> Option<i64> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64)),
        Value::String(text) => text
            .trim()
            .parse::<i64>()
            .ok()
            .or_else(|| text.trim().parse::<f64>().ok().map(|value| value as i64)),
        _ => None,
    }
}

fn coerce_fanout(value: Option<&Value>) -> String {
    let fanout_every_n = |n: i64| -> String {
        if n >= 2 {
            format!("every_n:{n}")
        } else if n == 1 {
            "per_iteration".to_owned()
        } else {
            "user_turn".to_owned()
        }
    };
    if let Some(Value::Object(object)) = value {
        let mode = object
            .get("mode")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if mode == "every_n" {
            return fanout_every_n(coerce_int(object.get("n")).unwrap_or(0));
        }
        return coerce_fanout(Some(&Value::String(mode)));
    }
    let mode = value
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match mode.as_str() {
        "per_iteration" | "user_turn" => mode,
        other if other.starts_with("every_n") => {
            let rest = other
                .split_once(':')
                .map(|(_, rest)| rest.trim())
                .unwrap_or("");
            fanout_every_n(if rest.is_empty() {
                0
            } else {
                coerce_int(Some(&Value::String(rest.to_owned()))).unwrap_or(0)
            })
        }
        _ => "user_turn".to_owned(),
    }
}

/// `coerce_privacy_filter`: `""` (off), `"display"` or `"full"`.
pub fn coerce_privacy_filter(value: Option<&Value>) -> String {
    match value {
        Some(Value::Bool(true)) => "full".to_owned(),
        Some(Value::Null) | Some(Value::Bool(false)) | None => String::new(),
        Some(Value::String(text)) => {
            let mode = text.trim().to_ascii_lowercase();
            if mode == "display" || mode == "full" {
                mode
            } else if matches!(mode.as_str(), "true" | "on" | "yes" | "1") {
                "full".to_owned()
            } else {
                String::new()
            }
        }
        Some(other) => {
            let mode = other.to_string().trim().to_ascii_lowercase();
            if mode == "display" || mode == "full" {
                mode
            } else {
                String::new()
            }
        }
    }
}

fn slot_problem(slot: &Value) -> Option<String> {
    let Some(object) = slot.as_object() else {
        return Some("must be an object with 'provider' and 'model'".to_owned());
    };
    let provider = object
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if provider.is_empty() && model.is_empty() {
        return Some("provider and model are required".to_owned());
    }
    if provider.is_empty() {
        return Some("provider is required".to_owned());
    }
    if model.is_empty() {
        return Some(format!(
            "model is required (provider '{provider}' has no model selected)"
        ));
    }
    if provider.eq_ignore_ascii_case("moa") {
        return Some(
            "the Mixture of Agents provider cannot be used inside a preset (recursive MoA)"
                .to_owned(),
        );
    }
    None
}

fn clean_slot(slot: &Value, include_enabled: bool) -> Option<Value> {
    if slot_problem(slot).is_some() {
        return None;
    }
    let object = slot.as_object()?;
    let provider = object
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let model = object
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let mut clean = Map::new();
    clean.insert("provider".to_owned(), Value::String(provider.to_owned()));
    clean.insert("model".to_owned(), Value::String(model.to_owned()));
    if let Some(effort) = clean_reasoning_effort(object.get("reasoning_effort")) {
        clean.insert("reasoning_effort".to_owned(), Value::String(effort));
    }
    if include_enabled {
        clean.insert(
            "enabled".to_owned(),
            Value::Bool(coerce_bool(object.get("enabled"), true)),
        );
    }
    Some(Value::Object(clean))
}

fn default_reference_models() -> Vec<Value> {
    DEFAULT_MOA_REFERENCE_MODELS
        .iter()
        .map(|(provider, model)| {
            json!({
                "provider": provider,
                "model": model,
                "enabled": true,
            })
        })
        .collect()
}

fn default_aggregator() -> Value {
    let (provider, model) = DEFAULT_MOA_AGGREGATOR;
    json!({"provider": provider, "model": model})
}

fn reference_slots(raw: Option<&Value>) -> Vec<Value> {
    match raw {
        Some(Value::String(text)) => serde_json::from_str::<Value>(text)
            .ok()
            .map(|value| reference_slots(Some(&value)))
            .unwrap_or_default(),
        Some(Value::Array(items)) => items.clone(),
        Some(Value::Object(_)) => vec![raw.cloned().unwrap_or(Value::Null)],
        _ => Vec::new(),
    }
}

fn normalize_preset(raw: &Value) -> Value {
    let raw = raw.as_object();
    let references: Vec<Value> =
        reference_slots(raw.and_then(|object| object.get("reference_models")))
            .iter()
            .filter_map(|slot| clean_slot(slot, true))
            .collect();
    let references = if references.is_empty() {
        default_reference_models()
    } else {
        references
    };
    let aggregator = raw
        .and_then(|object| object.get("aggregator"))
        .and_then(|slot| clean_slot(slot, false))
        .unwrap_or_else(default_aggregator);
    let policy = raw
        .and_then(|object| object.get("degraded_reference_policy"))
        .and_then(Value::as_str)
        .unwrap_or("loud")
        .trim()
        .to_ascii_lowercase();
    let degraded = if policy == "silent" { "silent" } else { "loud" };
    let temperature = |key: &str| match coerce_float(raw.and_then(|object| object.get(key))) {
        Some(value) => json!(value),
        None => Value::Null,
    };
    let timeout = coerce_reference_timeout(raw.and_then(|object| object.get("reference_timeout")));
    json!({
        "enabled": coerce_bool(raw.and_then(|object| object.get("enabled")), true),
        "reference_models": references,
        "aggregator": aggregator,
        "reference_temperature": temperature("reference_temperature"),
        "aggregator_temperature": temperature("aggregator_temperature"),
        "reference_timeout": timeout.map_or(Value::Null, |value| json!(value)),
        "degraded_reference_policy": degraded,
        "fanout": coerce_fanout(raw.and_then(|object| object.get("fanout"))),
    })
}

/// `normalize_moa_config`: validated MoA config with named presets and the flattened default
/// preset view existing dashboard/desktop callers read.
pub fn normalize_moa_config(raw: &Value) -> Value {
    let raw_object = raw.as_object();
    let mut presets = Map::new();
    if let Some(mapping) = raw_object
        .and_then(|object| object.get("presets"))
        .and_then(Value::as_object)
    {
        for (name, preset) in mapping {
            let clean_name = name.trim();
            if !clean_name.is_empty() {
                presets.insert(clean_name.to_owned(), normalize_preset(preset));
            }
        }
    }
    if presets.is_empty() {
        presets.insert(DEFAULT_MOA_PRESET_NAME.to_owned(), normalize_preset(raw));
    }
    let default_name = raw_object
        .and_then(|object| object.get("default_preset"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| presets.contains_key(*name))
        .map(str::to_owned)
        .unwrap_or_else(|| {
            presets
                .keys()
                .next()
                .cloned()
                .unwrap_or_else(|| DEFAULT_MOA_PRESET_NAME.to_owned())
        });
    let active_name = raw_object
        .and_then(|object| object.get("active_preset"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| presets.contains_key(*name))
        .map(str::to_owned)
        .unwrap_or_default();
    let default_preset = presets
        .get(&default_name)
        .cloned()
        .unwrap_or_else(|| normalize_preset(raw));
    let mut result = Map::new();
    result.insert("default_preset".to_owned(), Value::String(default_name));
    result.insert("active_preset".to_owned(), Value::String(active_name));
    result.insert("presets".to_owned(), Value::Object(presets));
    if let Some(object) = default_preset.as_object() {
        for key in FLAT_PRESET_KEYS {
            if let Some(value) = object.get(key) {
                result.insert(key.to_owned(), value.clone());
            }
        }
    }
    result.insert(
        "privacy_filter".to_owned(),
        Value::String(coerce_privacy_filter(
            raw_object.and_then(|object| object.get("privacy_filter")),
        )),
    );
    Value::Object(result)
}

/// `validate_moa_payload`: problems `normalize_moa_config` would silently paper over.
pub fn validate_moa_payload(raw: &Value) -> Vec<String> {
    let Some(raw_object) = raw.as_object() else {
        return vec!["MoA config must be an object".to_owned()];
    };
    let presets_owned;
    let presets: Map<String, Value> = match raw_object.get("presets").and_then(Value::as_object) {
        Some(map) if !map.is_empty() => map.clone(),
        _ => {
            presets_owned = {
                let mut map = Map::new();
                map.insert(DEFAULT_MOA_PRESET_NAME.to_owned(), raw.clone());
                map
            };
            presets_owned.clone()
        }
    };
    let mut problems = Vec::new();
    for (name, preset) in presets {
        let label = if name.trim().is_empty() {
            "(unnamed)".to_owned()
        } else {
            name.trim().to_owned()
        };
        let Some(preset_object) = preset.as_object() else {
            problems.push(format!("preset '{label}': must be an object"));
            continue;
        };
        let references = reference_slots(preset_object.get("reference_models"));
        let mut issues = Vec::new();
        for (index, slot) in references.iter().enumerate() {
            if let Some(issue) = slot_problem(slot) {
                problems.push(format!("preset '{label}' reference {}: {issue}", index + 1));
                issues.push(issue);
            }
        }
        if issues.len() == references.len() {
            problems.push(format!(
                "preset '{label}': needs at least one complete reference model"
            ));
        }
        if let Some(issue) = preset_object
            .get("aggregator")
            .map(slot_problem)
            .unwrap_or_else(|| Some("must be an object with 'provider' and 'model'".to_owned()))
        {
            problems.push(format!("preset '{label}' aggregator: {issue}"));
        }
    }
    problems
}

/// `resolve_moa_preset`: one normalized preset by name (default preset when omitted), or None.
pub fn resolve_moa_preset(config: &Value, name: Option<&str>) -> Option<Value> {
    let config = normalize_moa_config(config);
    let wanted = name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| {
            config
                .get("default_preset")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_MOA_PRESET_NAME)
        });
    config.get("presets")?.get(wanted).cloned()
}

/// `skip_deep_merge`: `moa.presets` is an authoritative named map, not a default-union target.
pub fn skip_deep_merge(prefix: &str, key: &str) -> bool {
    prefix == "moa" && key == "presets"
}

/// `exact_moa_preset_name`: an exact enabled preset name, or None.
pub fn exact_moa_preset_name(config: &Value, text: &str) -> Option<String> {
    let wanted = text.trim();
    if wanted.is_empty() {
        return None;
    }
    let normalized = normalize_moa_config(config);
    let preset = normalized.get("presets")?.get(wanted)?;
    coerce_bool(preset.get("enabled"), true).then(|| wanted.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_and_legacy_flat_configs_normalize_shape() {
        let defaults = normalize_moa_config(&json!({}));
        assert_eq!(defaults["default_preset"], "default");
        assert_eq!(defaults["active_preset"], "");
        assert_eq!(
            defaults["presets"]["default"]["reference_models"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert_eq!(
            defaults["presets"]["default"]["aggregator"]["provider"],
            "openrouter"
        );
        assert_eq!(defaults["fanout"], "user_turn");
        assert_eq!(defaults["degraded_reference_policy"], "loud");
        assert_eq!(defaults["privacy_filter"], "");

        let legacy = normalize_moa_config(&json!({
            "reference_models": [{"provider": "custom", "model": "one", "enabled": false}],
            "aggregator": {"provider": "custom", "model": "two"},
            "reference_temperature": 0.2,
            "fanout": "every_n:3",
            "privacy_filter": true,
        }));
        let preset = &legacy["presets"]["default"];
        assert_eq!(preset["reference_models"][0]["model"], "one");
        assert_eq!(preset["reference_models"][0]["enabled"], false);
        assert_eq!(preset["aggregator"]["model"], "two");
        assert_eq!(preset["reference_temperature"], 0.2);
        assert_eq!(preset["fanout"], "every_n:3");
        assert_eq!(legacy["privacy_filter"], "full");
        assert_eq!(legacy["reference_models"][0]["provider"], "custom");
    }

    #[test]
    fn merged_profile_config_preserves_named_presets() {
        let raw = "moa:\n  default_preset: custom\n  privacy_filter: display\n  presets:\n    custom:\n      timeout: 45\n      reference_models:\n        - provider: openrouter\n          model: deepseek\n      aggregator:\n        provider: openrouter\n        model: opus\n";
        let merged = crate::document::merged_config(raw).unwrap();
        let normalized = normalize_moa_config(&merged["moa"]);
        assert_eq!(normalized["default_preset"], "custom");
        assert_eq!(
            normalized["presets"]["custom"]["reference_models"][0]["model"],
            "deepseek"
        );
        assert_eq!(
            normalized["presets"]["custom"]["aggregator"]["model"],
            "opus"
        );
    }

    #[test]
    fn validation_rejects_incomplete_recursive_and_non_object_presets() {
        assert_eq!(
            validate_moa_payload(&json!([])),
            ["MoA config must be an object"]
        );
        assert!(
            validate_moa_payload(&json!({
                "reference_models": [{"provider": "openrouter", "model": "m"}],
                "aggregator": {"provider": "openrouter", "model": "a"}
            }))
            .is_empty()
        );
        let problems = validate_moa_payload(&json!({
            "reference_models": [{"provider": "openrouter"}],
            "aggregator": {"provider": "moa", "model": "a"}
        }));
        assert!(
            problems.iter().any(|p| p.contains("model is required")),
            "{problems:?}"
        );
        assert!(
            problems.iter().any(|p| p.contains("recursive MoA")),
            "{problems:?}"
        );
        let problems = validate_moa_payload(&json!({"presets": {"bad": {"aggregator": {}}}}));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("needs at least one complete reference model"))
        );
    }

    #[test]
    fn fanout_and_resolution_follow_upstream_coercion() {
        assert_eq!(coerce_fanout(Some(&json!(false))), "user_turn");
        assert_eq!(coerce_fanout(Some(&json!("every_n:1"))), "per_iteration");
        assert_eq!(
            coerce_fanout(Some(&json!({"mode": "every_n", "n": 4}))),
            "every_n:4"
        );
        assert_eq!(coerce_fanout(Some(&json!("bogus"))), "user_turn");
        assert_eq!(coerce_reference_timeout(Some(&json!(true))), None);
        assert_eq!(coerce_reference_timeout(Some(&json!(0))), None);
        assert_eq!(coerce_reference_timeout(Some(&json!(12.5))), Some(12.5));
        let config = json!({"presets": {"a": {"reference_models": [{"provider": "p", "model": "m"}], "aggregator": {"provider": "p", "model": "g"}, "enabled": false}}});
        assert_eq!(exact_moa_preset_name(&config, "a"), None);
        assert_eq!(
            resolve_moa_preset(&config, Some("a")).unwrap()["enabled"],
            false
        );
        assert!(skip_deep_merge("moa", "presets"));
        assert!(!skip_deep_merge("moa", "default_preset"));
    }
}
