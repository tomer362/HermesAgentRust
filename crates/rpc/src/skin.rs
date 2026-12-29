//! Resolved active skin payload for `gateway.ready` and `skin.changed`.
//!
//! Upstream loads `<profile>/skins/<display.skin>.yaml` through its skin engine. This
//! bounded port reads the same profile config/file without the color-derivation engine:
//! the payload carries the configured name and any colors/branding the YAML declares.

use std::fs;
use std::path::Path;

use hermes_config::document::{get_path, merged_config, parse_document};
use hermes_config::profile_config::read_config;
use serde_json::{Map, Value, json};

fn string_field(object: &Map<String, Value>, key: &str) -> String {
    object
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn string_map(value: Option<&Value>) -> Map<String, Value> {
    value
        .and_then(Value::as_object)
        .map(|object| {
            object
                .iter()
                .filter(|(_, value)| value.is_string())
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect()
        })
        .unwrap_or_default()
}

fn skin_name(profile_root: &Path) -> String {
    let raw = read_config(profile_root).unwrap_or_default();
    let merged = merged_config(&raw).unwrap_or(Value::Null);
    get_path(&merged, "display.skin")
        .ok()
        .flatten()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("default")
        .to_owned()
}

fn empty_payload(name: &str) -> Map<String, Value> {
    let mut payload = Map::new();
    payload.insert("name".to_owned(), json!(name));
    payload.insert("description".to_owned(), json!(""));
    payload.insert("colors".to_owned(), json!({}));
    payload.insert("light_colors".to_owned(), json!({}));
    payload.insert("dark_colors".to_owned(), json!({}));
    payload.insert("branding".to_owned(), json!({}));
    payload.insert("banner_logo".to_owned(), json!(""));
    payload.insert("banner_hero".to_owned(), json!(""));
    payload.insert("tool_prefix".to_owned(), json!(""));
    payload.insert("help_header".to_owned(), json!(""));
    payload.insert("customCSS".to_owned(), json!(""));
    payload
}

/// Resolve the active skin payload. A malformed skin file returns `{}` (upstream's
/// broken-skin fallback), while an absent user file keeps the named empty payload.
pub(crate) fn resolve_skin(profile_root: &Path) -> Value {
    let name = skin_name(profile_root);
    let path = profile_root.join("skins").join(format!("{name}.yaml"));
    let Ok(text) = fs::read_to_string(&path) else {
        return Value::Object(empty_payload(&name));
    };
    let Ok(document) = parse_document(&text) else {
        return json!({});
    };
    let Some(object) = document.as_object() else {
        return json!({});
    };
    let mut payload = empty_payload(&name);
    if let Some(description) = object.get("description").and_then(Value::as_str) {
        payload.insert("description".to_owned(), json!(description));
    }
    let branding = string_map(object.get("branding"));
    let help_header = branding
        .get("help_header")
        .and_then(Value::as_str)
        .or_else(|| object.get("help_header").and_then(Value::as_str))
        .unwrap_or("")
        .to_owned();
    payload.insert(
        "colors".to_owned(),
        Value::Object(string_map(object.get("colors"))),
    );
    payload.insert(
        "light_colors".to_owned(),
        Value::Object(string_map(object.get("light_colors"))),
    );
    payload.insert(
        "dark_colors".to_owned(),
        Value::Object(string_map(object.get("dark_colors"))),
    );
    payload.insert("branding".to_owned(), Value::Object(branding));
    for (field, source) in [
        ("banner_logo", "banner_logo"),
        ("banner_hero", "banner_hero"),
        ("tool_prefix", "tool_prefix"),
    ] {
        if let Some(value) = object.get(source).and_then(Value::as_str) {
            payload.insert(field.to_owned(), json!(value));
        }
    }
    payload.insert("help_header".to_owned(), json!(help_header));
    let custom_css = object
        .get("customCSS")
        .or_else(|| object.get("custom_css"))
        .and_then(Value::as_str)
        .unwrap_or("");
    payload.insert("customCSS".to_owned(), json!(custom_css));
    let _ = string_field(object, "name");
    Value::Object(payload)
}
