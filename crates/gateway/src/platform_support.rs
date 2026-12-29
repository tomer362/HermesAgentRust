//! Small shared helpers for the messaging adapters (config-extra coercion, bounded lists,
//! HTTP error classification, mention-pattern compilation and plain-text markdown stripping).
//! Kept transport-independent so adapters only own their protocol-specific logic.

use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde_json::Value;

use crate::platform::{MessageType, SendErrorKind};

/// Read a scalar `extra.<key>` value (string, number or bool) as trimmed text, falling back to
/// `env(env_name)` when the config value is absent or blank.
pub fn extra_text(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<String> {
    extra
        .get(key)
        .and_then(|value| match value {
            Value::String(text) => Some(text.trim().to_owned()),
            Value::Number(number) => Some(number.to_string()),
            Value::Bool(flag) => Some(flag.to_string()),
            _ => None,
        })
        .filter(|value| !value.is_empty())
        .or_else(|| {
            env(env_name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        })
}

/// Variant that only consults config (`extra.<key>`), useful for documented env-precedence
/// overrides where the caller resolves the environment itself.
pub fn extra_text_only(extra: &BTreeMap<String, Value>, key: &str) -> Option<String> {
    extra
        .get(key)
        .and_then(|value| match value {
            Value::String(text) => Some(text.trim().to_owned()),
            Value::Number(number) => Some(number.to_string()),
            Value::Bool(flag) => Some(flag.to_string()),
            _ => None,
        })
        .filter(|value| !value.is_empty())
}

pub fn parse_boolish(raw: &str, default: bool) -> bool {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => true,
        "0" | "false" | "no" | "off" => false,
        _ => default,
    }
}

pub fn extra_bool(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    default: bool,
    env: &dyn Fn(&str) -> Option<String>,
) -> bool {
    match extra.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::String(text)) => parse_boolish(text, default),
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        _ => env(env_name).map_or(default, |text| parse_boolish(&text, default)),
    }
}

pub fn extra_usize(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    default: usize,
    env: &dyn Fn(&str) -> Option<String>,
) -> usize {
    extra_text(extra, key, env_name, env)
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(default)
        .max(1)
}

pub fn extra_u64(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    default: u64,
    env: &dyn Fn(&str) -> Option<String>,
) -> u64 {
    extra_text(extra, key, env_name, env)
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(default)
}

/// Parse a list value that may be a JSON list, a comma-separated string or a single scalar.
pub fn parse_list(value: Option<&Value>) -> Vec<String> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.trim().to_owned()),
                Value::Number(number) => Some(number.to_string()),
                Value::Bool(flag) => Some(flag.to_string()),
                _ => None,
            })
            .filter(|item| !item.is_empty())
            .collect(),
        Value::String(text) => parse_csv(text),
        Value::Number(number) => vec![number.to_string()],
        _ => Vec::new(),
    }
}

pub fn parse_csv(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.starts_with('[')
        && let Ok(Value::Array(items)) = serde_json::from_str::<Value>(trimmed)
    {
        return items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.trim().to_owned(),
                other => other.to_string(),
            })
            .filter(|item| !item.is_empty())
            .collect();
    }
    trimmed
        .split([',', '\n'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Config list falling back to a CSV/JSON env variable when the key is absent.
pub fn extra_list(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    if let Some(value) = extra.get(key) {
        let parsed = parse_list(Some(value));
        // A present-but-blank string is unset (env fallback applies), matching upstream.
        if !parsed.is_empty() || !matches!(value, Value::String(text) if text.trim().is_empty()) {
            return parsed;
        }
    }
    env(env_name)
        .map(|text| parse_csv(&text))
        .unwrap_or_default()
}

/// `200`-style classification used by the simple REST adapters.
pub fn classify_status(status: u16) -> SendErrorKind {
    match status {
        400 | 422 => SendErrorKind::BadFormat,
        401 | 403 => SendErrorKind::Forbidden,
        404 => SendErrorKind::NotFound,
        413 => SendErrorKind::TooLong,
        429 => SendErrorKind::RateLimited,
        status if status >= 500 => SendErrorKind::Transient,
        _ => SendErrorKind::Unknown,
    }
}

pub fn classify_http_error(error: &reqwest::Error) -> SendErrorKind {
    if error.is_timeout() || error.is_connect() {
        SendErrorKind::Transient
    } else if let Some(status) = error.status() {
        classify_status(status.as_u16())
    } else {
        SendErrorKind::Transient
    }
}

pub fn redact_secret(text: &str, secret: &str) -> String {
    let secret = secret.trim();
    if secret.is_empty() {
        text.to_owned()
    } else {
        text.replace(secret, "<redacted>")
    }
}

pub fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |duration| duration.as_secs_f64())
}

pub fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Compile mention regexes from an `extra` list/string or env value; defaults when configured
/// value is absent. Invalid patterns are skipped (upstream logs and ignores them).
pub fn compile_mention_patterns(raw: Option<&Value>) -> Vec<Regex> {
    let patterns: Vec<String> = match raw {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|pattern| !pattern.is_empty())
            .map(str::to_owned)
            .collect(),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Vec::new()
            } else if trimmed.starts_with('[') {
                serde_json::from_str::<Vec<String>>(trimmed).unwrap_or_default()
            } else {
                trimmed
                    .lines()
                    .flat_map(|line| line.split(','))
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned)
                    .collect()
            }
        }
        _ => Vec::new(),
    };
    patterns
        .into_iter()
        .filter_map(|pattern| Regex::new(&pattern).ok())
        .collect()
}

pub fn mention_patterns_from(
    extra: &BTreeMap<String, Value>,
    key: &str,
    env_name: &str,
    defaults: &[&str],
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<Regex> {
    let raw_value = extra.get(key).cloned();
    let patterns = if raw_value.is_some() {
        compile_mention_patterns(raw_value.as_ref())
    } else if let Some(raw) = env(env_name) {
        compile_mention_patterns(Some(&Value::String(raw)))
    } else {
        compile_mention_patterns(Some(&Value::Array(
            defaults
                .iter()
                .map(|value| Value::String((*value).to_owned()))
                .collect(),
        )))
    };
    if patterns.is_empty() && raw_value.is_none() {
        compile_mention_patterns(Some(&Value::Array(
            defaults
                .iter()
                .map(|value| Value::String((*value).to_owned()))
                .collect(),
        )))
    } else {
        patterns
    }
}

/// Strip the leading wake word matched by `patterns`; leave the rest untouched (BlueBubbles /
/// Photon behavior). Returns the original text when stripping would leave nothing.
pub fn strip_leading_mention(text: &str, patterns: &[Regex]) -> String {
    let stripped = text.trim_start();
    for pattern in patterns {
        if let Some(found) = pattern.find(stripped)
            && found.start() == 0
        {
            let remainder = stripped[found.end()..].trim_start_matches([' ', ',', ':', '-']);
            if !remainder.is_empty() {
                return remainder.to_owned();
            }
            return text.to_owned();
        }
    }
    text.to_owned()
}

/// Strip the markdown constructs that plain-text transports (BlueBubbles, Photon plain,
/// LINE) cannot render. Keeps link targets as bare URLs when `keep_link_targets` is set.
pub fn strip_markdown(content: &str, keep_link_targets: bool) -> String {
    let code_blocks = Regex::new(r"```[a-zA-Z0-9_+-]*\n?([\s\S]*?)```").unwrap();
    let inline_code = Regex::new(r"`([^`]+)`").unwrap();
    let links = Regex::new(r"\[([^\]]+)\]\((https?://[^\s)]+)\)").unwrap();
    let bold = Regex::new(r"\*\*(.+?)\*\*").unwrap();
    let italic = Regex::new(r"\*([^*\n]+)\*").unwrap();
    let headings = Regex::new(r"(?m)^#{1,6}\s+").unwrap();
    let bullets = Regex::new(r"(?m)^[\s]*[-*+]\s+").unwrap();
    let mut text = content.to_owned();
    let mut fences: Vec<String> = Vec::new();
    text = code_blocks
        .replace_all(&text, |caps: &regex::Captures| {
            fences.push(caps[1].trim_end_matches('\n').to_owned());
            format!("\u{0}FENCE{}\u{0}", fences.len() - 1)
        })
        .into_owned();
    let mut codes: Vec<String> = Vec::new();
    text = inline_code
        .replace_all(&text, |caps: &regex::Captures| {
            codes.push(caps[1].to_owned());
            format!("\u{0}CODE{}\u{0}", codes.len() - 1)
        })
        .into_owned();
    text = bold.replace_all(&text, "$1").into_owned();
    text = italic.replace_all(&text, "$1").into_owned();
    text = headings.replace_all(&text, "").into_owned();
    text = bullets.replace_all(&text, "• ").into_owned();
    if keep_link_targets {
        text = links.replace_all(&text, "$1 ($2)").into_owned();
    } else {
        text = links.replace_all(&text, "$1").into_owned();
    }
    for (index, original) in fences.iter().enumerate() {
        text = text.replace(&format!("\u{0}FENCE{index}\u{0}"), original);
    }
    for (index, original) in codes.iter().enumerate() {
        text = text.replace(&format!("\u{0}CODE{index}\u{0}"), original);
    }
    text
}

/// Map a MIME family to the normalized `MessageType` used for media attachments.
pub fn media_type_for_mime(mime: &str) -> MessageType {
    let lower = mime.trim().to_ascii_lowercase();
    if lower.starts_with("image/") {
        MessageType::Photo
    } else if lower.starts_with("video/") {
        MessageType::Video
    } else if lower.starts_with("audio/") {
        MessageType::Audio
    } else {
        MessageType::Document
    }
}

pub fn header_contains_token(
    headers: &reqwest::header::HeaderMap,
    name: &str,
    expected: &str,
) -> bool {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| crate::codec::constant_time_eq(value.as_bytes(), expected.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn list_and_bool_coercion_handles_json_and_csv() {
        assert_eq!(parse_csv("a, b"), vec!["a", "b"]);
        assert_eq!(parse_csv("[\"x\",\"y\"]"), vec!["x", "y"]);
        assert_eq!(parse_list(Some(&json!(["one", 2]))), vec!["one", "2"]);
        assert!(parse_boolish("YES", false));
        assert!(!parse_boolish("off", true));
    }

    #[test]
    fn markdown_strip_keeps_urls_when_requested() {
        assert_eq!(
            strip_markdown("**hi** [x](https://e.test)", true),
            "hi x (https://e.test)"
        );
        assert_eq!(strip_markdown("**hi** [x](https://e.test)", false), "hi x");
        assert_eq!(strip_markdown("`code`", true), "code");
    }

    #[test]
    fn mention_patterns_default_and_strip() {
        let extra = BTreeMap::new();
        let patterns = mention_patterns_from(
            &extra,
            "mention_patterns",
            "TEST_MENTION_PATTERNS",
            &[r"(?i)hermes"],
            &|_| None,
        );
        assert_eq!(strip_leading_mention("Hermes, hello", &patterns), "hello");
    }
}
