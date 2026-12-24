//! Route-local declarative filters and prompt rendering, ported from upstream
//! `gateway/platforms/webhook_filters.py` and `webhook.py` (`_render_prompt`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use axum::http::HeaderMap;
use regex::Regex;
use serde_json::{Map, Value};

static TEMPLATE_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{([a-zA-Z0-9_.]+)\}").expect("template key pattern"));

/// Resolve a dotted filter field against payload/event/headers context.
fn resolve_field(
    field: &str,
    payload: &Value,
    event_type: &str,
    headers: &HeaderMap,
) -> Option<Value> {
    let parts: Vec<&str> = field
        .trim()
        .split('.')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    if parts.is_empty() {
        return None;
    }
    let first = parts[0];
    let body_payload = payload.get("payload").unwrap_or(payload);
    let mut current: Value = match first {
        "payload" => body_payload.clone(),
        "event" | "event_type" => Value::String(event_type.to_owned()),
        "headers" => {
            let mut map = Map::new();
            for (name, value) in headers {
                if let Ok(text) = value.to_str() {
                    map.insert(name.as_str().to_owned(), Value::String(text.to_owned()));
                }
            }
            Value::Object(map)
        }
        _ => body_payload.clone(),
    };
    let rest = if matches!(first, "payload" | "event" | "event_type" | "headers") {
        &parts[1..]
    } else {
        &parts[..]
    };
    for part in rest {
        match current {
            Value::Object(ref map) => {
                let found = map.get(*part).or_else(|| {
                    map.iter()
                        .find(|(key, _)| key.eq_ignore_ascii_case(part))
                        .map(|(_, value)| value)
                });
                current = found?.clone();
            }
            Value::Array(ref items) => {
                let index: usize = part.parse().ok()?;
                current = items.get(index)?.clone();
            }
            _ => return None,
        }
    }
    Some(current)
}

fn canonical_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted = Map::new();
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|left, right| left.0.cmp(right.0));
            for (key, item) in entries {
                sorted.insert(key.clone(), canonical_json(item));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_json).collect()),
        other => other.clone(),
    }
}

fn stringify(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        other => serde_json::to_string(&canonical_json(other)).unwrap_or_default(),
    }
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

pub(crate) fn expand_env_vars(raw: &str) -> String {
    let mut out = String::new();
    let chars: Vec<char> = raw.chars().collect();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] != '$' {
            out.push(chars[index]);
            index += 1;
            continue;
        }
        if chars.get(index + 1) == Some(&'{') {
            let mut cursor = index + 2;
            let mut name = String::new();
            while cursor < chars.len() && chars[cursor] != '}' {
                name.push(chars[cursor]);
                cursor += 1;
            }
            if cursor < chars.len()
                && chars[cursor] == '}'
                && !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
            {
                match std::env::var(&name) {
                    Ok(value) => out.push_str(&value),
                    Err(_) => out.extend(chars[index..=cursor].iter()),
                }
                index = cursor + 1;
                continue;
            }
        }
        if chars
            .get(index + 1)
            .is_some_and(|ch| ch.is_ascii_alphabetic() || *ch == '_')
        {
            let mut cursor = index + 1;
            let mut name = String::new();
            while cursor < chars.len()
                && (chars[cursor].is_ascii_alphanumeric() || chars[cursor] == '_')
            {
                name.push(chars[cursor]);
                cursor += 1;
            }
            match std::env::var(&name) {
                Ok(value) => out.push_str(&value),
                Err(_) => out.extend(chars[index..cursor].iter()),
            }
            index = cursor;
            continue;
        }
        out.push(chars[index]);
        index += 1;
    }
    out
}

fn resolve_profile_path(raw: &str, profile: Option<&Path>) -> Option<PathBuf> {
    let raw = expand_env_vars(raw.trim());
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let owned;
    let profile = match profile {
        Some(profile) => profile,
        None => {
            owned = hermes_config::credentials::active_root()?;
            &owned
        }
    };
    if raw == "~/.hermes" || raw.starts_with("~/.hermes/") {
        return Some(if raw == "~/.hermes" {
            profile.to_path_buf()
        } else {
            profile.join(&raw["~/.hermes/".len()..])
        });
    }
    let expanded = if raw == "~" {
        PathBuf::from(std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?)
    } else if let Some(rest) = raw.strip_prefix("~/") {
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(|home| PathBuf::from(home).join(rest))?
    } else {
        PathBuf::from(raw)
    };
    if expanded.is_absolute() {
        Some(expanded)
    } else {
        Some(profile.join(expanded))
    }
}

fn in_file_values(raw: &str, profile: Option<&Path>) -> Vec<Value> {
    let Some(path) = resolve_profile_path(raw, profile) else {
        return Vec::new();
    };
    let Ok(bytes) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let raw = bytes.trim_start_matches('\u{feff}');
    match serde_json::from_str::<Value>(raw) {
        Ok(Value::Array(items)) => items,
        Ok(Value::Object(map)) => map.keys().cloned().map(Value::String).collect(),
        Ok(other) => vec![other],
        Err(_) => raw
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| Value::String(line.to_owned()))
            .collect(),
    }
}

fn op_contains(value: Option<&Value>, needle: &Value) -> bool {
    let Some(value) = value else {
        return false;
    };
    match value {
        Value::Array(items) => items.iter().any(|item| value_equals(item, needle)),
        Value::Object(map) => {
            if let Value::String(key) = needle {
                map.contains_key(key)
            } else {
                map.contains_key(&stringify(needle))
            }
        }
        other => stringify(other).contains(&stringify(needle)),
    }
}

fn op_regex(value: Option<&Value>, pattern: &Value) -> bool {
    let Some(value) = value else {
        return false;
    };
    let pattern = stringify(pattern);
    match Regex::new(&pattern) {
        Ok(regex) => regex.is_match(&stringify(value)),
        Err(_) => false,
    }
}

fn value_equals(left: &Value, right: &Value) -> bool {
    if left.is_number() && right.is_number() {
        return left.as_f64() == right.as_f64();
    }
    if let (Value::Array(left), Value::Array(right)) = (left, right) {
        return left.len() == right.len()
            && left
                .iter()
                .zip(right.iter())
                .all(|(left, right)| value_equals(left, right));
    }
    if let (Value::Object(left), Value::Object(right)) = (left, right) {
        return left.len() == right.len()
            && left.iter().all(|(key, left_value)| {
                right
                    .get(key)
                    .is_some_and(|right_value| value_equals(left_value, right_value))
            });
    }
    left == right
}

fn filter_matches(
    spec: &Value,
    payload: &Value,
    event_type: &str,
    headers: &HeaderMap,
    profile: Option<&Path>,
) -> bool {
    let Some(spec) = spec.as_object() else {
        return false;
    };
    for key in ["all", "any"] {
        if let Some(combine) = spec.get(key) {
            let Some(items) = combine.as_array() else {
                return false;
            };
            let mut matched = items
                .iter()
                .map(|item| filter_matches(item, payload, event_type, headers, profile));
            return if key == "all" {
                matched.all(|item| item)
            } else {
                matched.any(|item| item)
            };
        }
    }
    if let Some(inner) = spec.get("not") {
        return !filter_matches(inner, payload, event_type, headers, profile);
    }
    let field = spec
        .get("field")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let value = resolve_field(field, payload, event_type, headers);
    if !spec.contains_key("exists") && spec.get("missing").and_then(Value::as_bool) == Some(true) {
        return value.is_none();
    }
    if let Some(exists) = spec.get("exists") {
        let expected = truthy(exists);
        return value.is_some() == expected;
    }
    if let Some(equals) = spec.get("equals") {
        return value.as_ref().is_some_and(|v| value_equals(v, equals));
    }
    if let Some(not_equals) = spec.get("not_equals") {
        return value.as_ref().is_none_or(|v| !value_equals(v, not_equals));
    }
    if let Some(contains) = spec.get("contains") {
        return op_contains(value.as_ref(), contains);
    }
    if let Some(list) = spec.get("in") {
        return value.as_ref().is_some_and(|v| {
            list.as_array()
                .is_some_and(|items| items.iter().any(|item| value_equals(item, v)))
        });
    }
    if let Some(path) = spec.get("in_file") {
        let Some(value) = value else {
            return false;
        };
        let values = path
            .as_str()
            .map(|path| in_file_values(path, profile))
            .unwrap_or_default();
        return values.iter().any(|item| value_equals(item, &value));
    }
    if let Some(pattern) = spec.get("regex") {
        return op_regex(value.as_ref(), pattern);
    }
    false
}

pub fn route_filters_match(
    route_config: &Value,
    payload: &Value,
    event_type: &str,
    headers: &HeaderMap,
    profile: Option<&Path>,
) -> bool {
    let Some(filters) = route_config.get("filters") else {
        return true;
    };
    if filters.is_null() {
        return true;
    }
    if let Some(list) = filters.as_array() {
        if list.is_empty() {
            return true;
        }
        return list
            .iter()
            .all(|spec| filter_matches(spec, payload, event_type, headers, profile));
    }
    if filters.is_object() {
        return filter_matches(filters, payload, event_type, headers, profile);
    }
    false
}

fn resolve_template_key(key: &str, payload: &Value, event_type: &str) -> String {
    if key == "__raw__" {
        return serde_json::to_string_pretty(payload)
            .unwrap_or_default()
            .chars()
            .take(4000)
            .collect();
    }
    if key == "event_type" {
        return event_type.to_owned();
    }
    let mut value = payload;
    for part in key.split('.') {
        let Some(next) = value.as_object().and_then(|map| map.get(part)) else {
            return format!("{{{key}}}");
        };
        value = next;
    }
    match value {
        Value::String(text) => text.clone(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string_pretty(value)
            .unwrap_or_default()
            .chars()
            .take(2000)
            .collect(),
        other => stringify(other),
    }
}

/// Render a prompt template with dot-notation payload access and payload truncation.
pub fn render_prompt(
    template: &str,
    payload: &Value,
    event_type: &str,
    route_name: &str,
) -> String {
    if template.is_empty() {
        let truncated: String = serde_json::to_string_pretty(payload)
            .unwrap_or_default()
            .chars()
            .take(4000)
            .collect();
        return format!(
            "Webhook event '{event_type}' on route '{route_name}':\n\n```json\n{truncated}\n```"
        );
    }
    TEMPLATE_KEY_RE
        .replace_all(template, |captures: &regex::Captures<'_>| {
            resolve_template_key(&captures[1], payload, event_type)
        })
        .into_owned()
}

/// Render `deliver_extra` string values with payload data.
pub fn render_delivery_extra(extra: Option<&Value>, payload: &Value) -> BTreeMap<String, String> {
    let mut rendered = BTreeMap::new();
    let Some(map) = extra.and_then(Value::as_object) else {
        return rendered;
    };
    for (key, value) in map {
        if let Some(text) = value.as_str() {
            rendered.insert(key.clone(), render_prompt(text, payload, "", ""));
        } else {
            rendered.insert(key.clone(), stringify(value));
        }
    }
    rendered
}

/// Startup validation of a route's `coalesce` block.
pub fn validate_coalesce_config(route_name: &str, route: &Value) -> Result<(), String> {
    let Some(coalesce) = route.get("coalesce") else {
        return Ok(());
    };
    if coalesce.is_null() {
        return Ok(());
    }
    for exclusive in ["deliver_only", "cron_job"] {
        let set = match route.get(exclusive) {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
            Some(Value::String(text)) => !text.is_empty(),
            _ => false,
        };
        if set {
            return Err(format!(
                "[webhook] Route '{route_name}' combines {exclusive} with coalesce. Coalescing only applies to agent-mode routes."
            ));
        }
    }
    let Some(coalesce) = coalesce.as_object() else {
        return Err(format!(
            "[webhook] Route '{route_name}' has an invalid coalesce block. Set coalesce.key to a payload field or template."
        ));
    };
    let key_ok = coalesce
        .get("key")
        .and_then(Value::as_str)
        .is_some_and(|key| !key.trim().is_empty());
    if !key_ok {
        return Err(format!(
            "[webhook] Route '{route_name}' has a coalesce block without a non-empty string 'key'."
        ));
    }
    for field in ["window_seconds", "max_wait_seconds"] {
        if let Some(value) = coalesce.get(field)
            && value.as_f64().is_none_or(|seconds| seconds <= 0.0)
        {
            return Err(format!(
                "[webhook] Route '{route_name}' coalesce.{field} must be a positive number."
            ));
        }
    }
    Ok(())
}

/// Inject the first matching route `skills` entry as a loaded skill block (upstream
/// `WebhookAdapter._apply_skills`). Missing/disabled/malformed skills fall through to the next
/// entry and finally to the untouched prompt; lookups are profile-scoped and sandboxed by the
/// shared `SkillsTool`.
pub fn apply_route_skills(
    profile_root: Option<&std::path::Path>,
    prompt: &str,
    route: &serde_json::Value,
) -> String {
    let Some(root) = profile_root else {
        return prompt.to_owned();
    };
    let Some(names) = route.get("skills").and_then(serde_json::Value::as_array) else {
        return prompt.to_owned();
    };
    let tool = hermes_tools::skills_tool::SkillsTool::new(root);
    for name in names
        .iter()
        .filter_map(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let response = tool.view(&serde_json::json!({"name": name}));
        let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&response) else {
            continue;
        };
        if parsed.get("success").and_then(serde_json::Value::as_bool) != Some(true) {
            eprintln!("[webhook] Skill '{name}' not found");
            continue;
        }
        let Some(content) = parsed
            .get("content")
            .and_then(serde_json::Value::as_str)
            .filter(|content| !content.trim().is_empty())
        else {
            continue;
        };
        let skill_name = parsed
            .get("name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(name);
        let note = format!(
            "[IMPORTANT: The user has invoked the \"{skill_name}\" skill, indicating they want you to follow its instructions. The full skill content is loaded below.]"
        );
        return format!("{note}\n\n{content}\n\nUser instruction: {prompt}");
    }
    prompt.to_owned()
}
