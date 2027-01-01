//! Plugin-contributed Automation Blueprints (`cron/blueprint_plugins.py`).
//!
//! Validates the field mapping a plugin hands to `ctx.register_automation_blueprint` with the
//! same namespace (`<plugin>:<key>`), slot-type, placeholder and uniqueness rules as upstream
//! `build_plugin_blueprint`, without pulling in the gateway dashboard's cron catalog. The
//! validated descriptor is exposed through `PluginHost::automation_blueprint_registrations()`.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

const SLOT_TYPES: [&str; 4] = ["time", "enum", "text", "weekdays"];
const SLOT_FIELDS: [&str; 8] = [
    "name", "type", "label", "default", "options", "optional", "help", "strict",
];
const MAX_KEY_CHARS: usize = 64;
const MAX_NAMESPACE_CHARS: usize = 64;
const MAX_TEXT_CHARS: usize = 8_000;

/// One validated `BlueprintSlot` (field mapping subset accepted by upstream).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginBlueprintSlot {
    pub name: String,
    #[serde(rename = "type")]
    pub slot_type: String,
    pub label: String,
    #[serde(default)]
    pub default: Option<Value>,
    #[serde(default)]
    pub options: Vec<Value>,
    #[serde(default)]
    pub optional: bool,
    #[serde(default)]
    pub help: String,
    #[serde(default = "default_true")]
    pub strict: bool,
}

fn default_true() -> bool {
    true
}

/// One validated plugin automation blueprint, keyed `<plugin_name>:<key>`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PluginAutomationBlueprint {
    pub plugin_key: String,
    pub plugin: String,
    pub key: String,
    pub title: String,
    pub description: String,
    pub category: String,
    pub schedule_template: String,
    pub prompt_template: String,
    pub slots: Vec<PluginBlueprintSlot>,
    pub deliver_default: String,
    pub skills: Vec<String>,
    pub tags: Vec<String>,
}

fn valid_namespace(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_NAMESPACE_CHARS
        && value
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric())
        && value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

fn valid_blueprint_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_KEY_CHARS
        && key
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit())
        && key
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '_' | '-'))
}

fn valid_slot_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

fn required_text(name: &str, value: Option<&Value>) -> Result<String, String> {
    let text = value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .ok_or_else(|| format!("{name} must be a non-empty string"))?;
    if text.chars().count() > MAX_TEXT_CHARS {
        return Err(format!("{name} exceeds {MAX_TEXT_CHARS} characters"));
    }
    Ok(text.to_owned())
}

fn optional_text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.chars().take(1_000).collect())
}

fn string_list(name: &str, value: Option<&Value>) -> Result<Vec<String>, String> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    if value.is_null() {
        return Ok(Vec::new());
    }
    let Some(items) = value.as_array() else {
        return Err(format!("{name} must be a list of strings"));
    };
    let mut out = Vec::new();
    for item in items {
        let Some(text) = item.as_str().map(str::trim).filter(|text| !text.is_empty()) else {
            return Err(format!("{name} must be a list of non-empty strings"));
        };
        out.push(text.chars().take(128).collect());
        if out.len() >= 64 {
            break;
        }
    }
    Ok(out)
}

fn parse_slot(raw: &Value) -> Result<PluginBlueprintSlot, String> {
    let Some(object) = raw.as_object() else {
        return Err("slot must be a mapping".to_owned());
    };
    for key in object.keys() {
        if !SLOT_FIELDS.contains(&key.as_str()) {
            return Err(format!("unknown slot field(s): {key}"));
        }
    }
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if !valid_slot_name(&name) {
        return Err(format!("invalid slot name {name:?}"));
    }
    let slot_type = object
        .get("type")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if !SLOT_TYPES.contains(&slot_type.as_str()) {
        return Err(format!("unknown slot type {slot_type:?} (slot {name})"));
    }
    let label = object
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .ok_or_else(|| format!("slot {name} label must be a non-empty string"))?
        .chars()
        .take(200)
        .collect::<String>();
    let options = match object.get("options") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().take(64).cloned().collect(),
        Some(_) => return Err(format!("slot {name} options must be a list")),
    };
    let optional = match object.get("optional") {
        None | Some(Value::Null) => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(format!("slot {name} optional must be a boolean")),
    };
    let strict = match object.get("strict") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(value)) => *value,
        Some(_) => return Err(format!("slot {name} strict must be a boolean")),
    };
    let default = match object.get("default") {
        None => None,
        Some(Value::Null) => None,
        Some(Value::String(text)) => {
            Some(Value::String(text.chars().take(1_000).collect::<String>()))
        }
        Some(Value::Number(number)) => Some(Value::Number(number.clone())),
        Some(Value::Bool(value)) => Some(Value::Bool(*value)),
        Some(_) => return Err(format!("slot {name} default must be a scalar")),
    };
    Ok(PluginBlueprintSlot {
        name,
        slot_type,
        label,
        default,
        options,
        optional,
        help: object
            .get("help")
            .and_then(Value::as_str)
            .map(|help| help.chars().take(1_000).collect())
            .unwrap_or_default(),
        strict,
    })
}

/// Scan Python-`str.format`-style `{slot}` placeholders (escaped `{{`/`}}` ignored). Rejects
/// attribute/index/conversion syntax (only plain slot names are allowed), matching upstream.
fn placeholders(template: &str, what: &str) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    let chars: Vec<char> = template.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '{' => {
                if chars.get(index + 1) == Some(&'{') {
                    index += 2;
                    continue;
                }
                let mut end = index + 1;
                while end < chars.len() && chars[end] != '}' {
                    if chars[end] == '{' {
                        return Err(format!("{what} has an unnested '{{'"));
                    }
                    end += 1;
                }
                if end >= chars.len() {
                    return Err(format!("{what} has an unclosed '{{'"));
                }
                let name: String = chars[index + 1..end].iter().collect();
                if !valid_slot_name(&name) {
                    return Err(format!(
                        "{what} placeholder {{{name}}} must be a plain slot name"
                    ));
                }
                names.push(name);
                index = end + 1;
            }
            '}' => {
                if chars.get(index + 1) == Some(&'}') {
                    index += 2;
                    continue;
                }
                return Err(format!("{what} has an unmatched '}}'"));
            }
            _ => index += 1,
        }
    }
    Ok(names)
}

/// Build and validate one blueprint from a worker registration payload (the fields a plugin
/// passed to `ctx.register_automation_blueprint`).
pub fn build_plugin_blueprint(
    plugin_key: &str,
    plugin_name: &str,
    payload: &Value,
) -> Result<PluginAutomationBlueprint, String> {
    if !valid_namespace(plugin_name) {
        return Err(format!(
            "plugin name {plugin_name:?} cannot namespace a blueprint key"
        ));
    }
    let object = payload
        .as_object()
        .ok_or_else(|| "automation blueprint must be an object".to_owned())?;
    let key = object
        .get("key")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default()
        .to_owned();
    if !valid_blueprint_key(&key) {
        return Err(format!(
            "invalid key {key:?}: use lowercase letters, digits, '-' or '_' (the '{plugin_name}:' namespace is added automatically)"
        ));
    }
    let title = required_text("title", object.get("title"))?;
    let description = required_text("description", object.get("description"))?;
    let category = match optional_text(object.get("category")) {
        Some(category) => category,
        None if object.get("category").is_none()
            || object.get("category") == Some(&Value::Null) =>
        {
            "general".to_owned()
        }
        None => return Err("category must be a non-empty string".to_owned()),
    };
    let schedule_template = required_text("schedule_template", object.get("schedule_template"))?;
    let prompt_template = required_text("prompt_template", object.get("prompt_template"))?;
    let deliver_default = match object.get("deliver_default") {
        None | Some(Value::Null) => "origin".to_owned(),
        Some(_) => required_text("deliver_default", object.get("deliver_default"))?,
    };
    let skills = string_list("skills", object.get("skills"))?;
    let tags = string_list("tags", object.get("tags"))?;
    let raw_slots = match object.get("slots") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.clone(),
        Some(_) => return Err("slots must be a list".to_owned()),
    };
    if raw_slots.len() > 32 {
        return Err("slots must contain at most 32 entries".to_owned());
    }
    let mut slots = Vec::new();
    let mut by_name: BTreeMap<String, PluginBlueprintSlot> = BTreeMap::new();
    for raw in &raw_slots {
        let slot = parse_slot(raw)?;
        if by_name.contains_key(&slot.name) {
            return Err("slot names must be unique".to_owned());
        }
        by_name.insert(slot.name.clone(), slot.clone());
        slots.push(slot);
    }
    for name in placeholders(&prompt_template, "prompt_template")? {
        let slot = by_name.get(&name).ok_or_else(|| {
            format!("prompt_template uses {{{name}}} but there is no slot named {name:?}")
        })?;
        let empty_default = slot.default.as_ref().is_none_or(|value| match value {
            Value::Null => true,
            Value::String(text) => text.is_empty(),
            _ => false,
        });
        if slot.optional && empty_default {
            return Err(format!(
                "prompt_template uses optional slot {name:?} that has no default"
            ));
        }
    }
    for name in placeholders(&schedule_template, "schedule_template")? {
        match name.as_str() {
            "minute" | "hour" => {
                if !by_name.contains_key("time") {
                    return Err(format!(
                        "schedule_template uses {{{name}}}, which needs a slot named 'time'"
                    ));
                }
            }
            "dow" => {}
            _ if !by_name.contains_key(&name) => {
                return Err(format!(
                    "schedule_template uses {{{name}}} but there is no slot named {name:?}"
                ));
            }
            _ => {}
        }
    }
    Ok(PluginAutomationBlueprint {
        plugin_key: plugin_key.to_owned(),
        plugin: plugin_name.to_owned(),
        key: format!("{plugin_name}:{key}"),
        title,
        description,
        category,
        schedule_template,
        prompt_template,
        slots,
        deliver_default,
        skills,
        tags,
    })
}

fn default_text(slot: &PluginBlueprintSlot) -> Option<String> {
    match slot.default.as_ref()? {
        Value::String(text) if !text.is_empty() => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        _ => None,
    }
}

/// Fill the schedule template from slot defaults (only when every required slot has a default)
/// and validate the resulting 5-field cron expression shape.
fn filled_schedule_valid(blueprint: &PluginAutomationBlueprint) -> bool {
    let mut values: BTreeMap<String, String> = BTreeMap::new();
    for slot in &blueprint.slots {
        if let Some(value) = default_text(slot) {
            values.insert(slot.name.clone(), value);
        }
    }
    if let Some(time) = values.get("time").cloned()
        && let Some((hour, minute)) = time.split_once(':')
    {
        values
            .entry("hour".to_owned())
            .or_insert_with(|| hour.to_owned());
        values
            .entry("minute".to_owned())
            .or_insert_with(|| minute.to_owned());
    }
    values
        .entry("minute".to_owned())
        .or_insert_with(|| "0".to_owned());
    values
        .entry("hour".to_owned())
        .or_insert_with(|| "0".to_owned());
    values
        .entry("dow".to_owned())
        .or_insert_with(|| "*".to_owned());
    let mut filled = blueprint.schedule_template.clone();
    let mut unresolved = false;
    for (name, value) in &values {
        filled = filled.replace(&format!("{{{name}}}"), value);
    }
    let chars: Vec<char> = filled.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        match chars[index] {
            '{' if chars.get(index + 1) == Some(&'{') => index += 2,
            '}' if chars.get(index + 1) == Some(&'}') => index += 2,
            '{' | '}' => {
                unresolved = true;
                break;
            }
            _ => index += 1,
        }
    }
    if unresolved {
        return false;
    }
    let fields: Vec<&str> = filled.split_whitespace().collect();
    fields.len() == 5
        && fields.iter().all(|field| {
            !field.is_empty()
                && field.chars().all(|ch| {
                    ch.is_ascii_alphanumeric() || matches!(ch, '*' | '/' | ',' | '-' | '?')
                })
        })
}

/// Check a blueprint against the profile/registered set and ensure a filled schedule is valid
/// when every required slot has a default. Returns a warning/refusal message on failure.
pub fn finalize_plugin_blueprint(
    blueprint: PluginAutomationBlueprint,
) -> Result<PluginAutomationBlueprint, String> {
    let all_defaulted = blueprint.slots.iter().all(|slot| {
        slot.optional
            || slot.default.as_ref().is_some_and(|value| match value {
                Value::Null => false,
                Value::String(text) => !text.is_empty(),
                _ => true,
            })
    });
    if all_defaulted && !filled_schedule_valid(&blueprint) {
        return Err(format!(
            "schedule_template '{}' does not resolve to a valid cron expression",
            blueprint.schedule_template
        ));
    }
    Ok(blueprint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample() -> Value {
        json!({
            "key": "digest",
            "title": "Daily digest",
            "description": "Summarize inbox",
            "schedule_template": "{minute} {hour} * * *",
            "prompt_template": "Summarize {topic}",
            "slots": [
                {"name": "time", "type": "time", "label": "When", "default": "08:00"},
                {"name": "topic", "type": "text", "label": "Topic", "default": "mail"}
            ]
        })
    }

    #[test]
    fn validates_namespaces_placeholders_slots_and_lists() {
        let blueprint = build_plugin_blueprint("plug", "demo", &sample()).expect("valid blueprint");
        assert_eq!(blueprint.key, "demo:digest");
        assert_eq!(blueprint.category, "general");
        assert_eq!(blueprint.slots.len(), 2);
        assert_eq!(blueprint.deliver_default, "origin");
        assert!(finalize_plugin_blueprint(blueprint).is_ok());

        let bad_key = json!({"key": "Bad Key", "title": "t", "description": "d",
            "schedule_template": "* * * * *", "prompt_template": "p"});
        assert!(build_plugin_blueprint("k", "demo", &bad_key).is_err());

        let missing_slot = json!({"key": "k", "title": "t", "description": "d",
            "schedule_template": "* * * * *", "prompt_template": "Use {ghost}"});
        assert!(
            build_plugin_blueprint("k", "demo", &missing_slot)
                .unwrap_err()
                .contains("ghost")
        );

        let bad_slot_type = json!({"key": "k", "title": "t", "description": "d",
            "schedule_template": "* * * * *", "prompt_template": "p",
            "slots": [{"name": "x", "type": "bogus", "label": "X"}]});
        assert!(build_plugin_blueprint("k", "demo", &bad_slot_type).is_err());

        let duplicate = json!({"key": "k", "title": "t", "description": "d",
        "schedule_template": "* * * * *", "prompt_template": "p",
        "slots": [
            {"name": "x", "type": "text", "label": "X"},
            {"name": "x", "type": "text", "label": "X"}
        ]});
        assert!(build_plugin_blueprint("k", "demo", &duplicate).is_err());

        let optional_no_default = json!({"key": "k", "title": "t", "description": "d",
            "schedule_template": "* * * * *", "prompt_template": "Use {x}",
            "slots": [{"name": "x", "type": "text", "label": "X", "optional": true}]});
        assert!(build_plugin_blueprint("k", "demo", &optional_no_default).is_err());

        let derived = json!({"key": "k", "title": "t", "description": "d",
            "schedule_template": "{minute} {hour} * * *", "prompt_template": "p"});
        assert!(
            build_plugin_blueprint("k", "demo", &derived)
                .unwrap_err()
                .contains("time")
        );

        let bad_schedule = json!({"key": "k", "title": "t", "description": "d",
            "schedule_template": "not a cron", "prompt_template": "p"});
        let blueprint = build_plugin_blueprint("k", "demo", &bad_schedule).unwrap();
        assert!(finalize_plugin_blueprint(blueprint).is_err());
    }
}
