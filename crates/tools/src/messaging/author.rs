//! Turn author identity carried from a dispatcher into a recipient's turn.
//!
//! Port of upstream `agent/turn_author.py`: `bot:<profile>` for a bot on the same install,
//! `bot:<origin>/<profile>` across machines/connections, cleaned and capped.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const TURN_AUTHOR_ENV: &str = "HERMES_TURN_AUTHOR";
const MAX_FIELD_LEN: usize = 200;
const MAX_CHAIN_HOPS: u32 = 1000;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnAuthor {
    pub id: String,
    pub name: String,
    pub is_bot: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hops: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
}

/// Strip whitespace and control characters, then cap the length.
pub fn clean_text(value: &str) -> Option<String> {
    let cleaned: String = value
        .chars()
        .filter(|ch| !ch.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_FIELD_LEN)
        .collect();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// `bot:<profile>` on the same install, `bot:<origin>/<profile>` across installs/connections.
pub fn bot_author_id(profile: &str, origin: Option<&str>) -> String {
    let origin = origin.map(str::trim).unwrap_or_default();
    if origin.is_empty() {
        format!("bot:{profile}")
    } else {
        format!("bot:{origin}/{profile}")
    }
}

/// This machine's hostname as an author-id origin (slashes removed).
pub fn local_origin() -> String {
    let raw = std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .or_else(|| {
            std::process::Command::new("hostname")
                .output()
                .ok()
                .and_then(|output| String::from_utf8(output.stdout).ok())
        })
        .unwrap_or_default();
    clean_text(&raw).unwrap_or_default().replace('/', "")
}

/// Normalize a JSON value or JSON string into a `TurnAuthor`; `None` without id and name.
pub fn parse_turn_author(raw: &Value) -> Option<TurnAuthor> {
    let value = match raw {
        Value::String(text) => serde_json::from_str::<Value>(text).ok()?,
        other => other.clone(),
    };
    let object = value.as_object()?;
    let id = object
        .get("id")
        .and_then(Value::as_str)
        .and_then(clean_text);
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .and_then(clean_text);
    if id.is_none() && name.is_none() {
        return None;
    }
    let is_bot = match object.get("is_bot") {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_i64().is_some_and(|value| value != 0),
        Some(Value::String(text)) => matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        ),
        _ => false,
    };
    let hops = object
        .get("hops")
        .and_then(Value::as_u64)
        .filter(|hops| *hops > 0 && *hops <= MAX_CHAIN_HOPS as u64)
        .map(|hops| hops as u32);
    let origin = object
        .get("origin")
        .and_then(Value::as_str)
        .and_then(clean_text);
    let id = match (id, origin.as_deref()) {
        (Some(id), Some(origin)) if id.starts_with("bot:") && !id["bot:".len()..].contains('/') => {
            Some(bot_author_id(&id["bot:".len()..], Some(&origin)))
        }
        (id, _) => id,
    };
    Some(TurnAuthor {
        id: id.unwrap_or_default(),
        name: name.unwrap_or_default(),
        is_bot,
        hops,
        origin: None,
    })
}

/// Parse `HERMES_TURN_AUTHOR` from an environment lookup.
pub fn turn_author_from_env(lookup: &dyn Fn(&str) -> Option<String>) -> Option<TurnAuthor> {
    let raw = lookup(TURN_AUTHOR_ENV)?;
    let value = serde_json::from_str::<Value>(raw.trim()).unwrap_or(Value::String(raw));
    parse_turn_author(&value)
}

/// Environment entry a dispatcher merges into a child environment.
pub fn turn_author_env(author: &TurnAuthor) -> (String, String) {
    (
        TURN_AUTHOR_ENV.to_owned(),
        serde_json::to_string(author).unwrap_or_default(),
    )
}

/// `a2a:<bot id>` for a bot author, shared memory scope name.
pub fn a2a_key(author: Option<&TurnAuthor>) -> Option<String> {
    let author = author?;
    (author.is_bot && !author.id.is_empty()).then(|| format!("a2a:{}", author.id))
}

/// Debug/serialization map shape used by JSON receipts.
pub fn author_json(author: &TurnAuthor) -> Value {
    serde_json::to_value(author).unwrap_or(Value::Null)
}

/// Convert a generic JSON object into a `TurnAuthor` if it carries id/name.
pub fn from_object_map(map: &BTreeMap<String, Value>) -> Option<TurnAuthor> {
    parse_turn_author(&Value::Object(map.clone().into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn author_ids_and_normalization() {
        assert_eq!(bot_author_id("default", None), "bot:default");
        assert_eq!(bot_author_id("coder", Some("host")), "bot:host/coder");
        let parsed = parse_turn_author(
            &json!({"id": "bot:coder", "name": "Coder", "is_bot": true, "hops": 2}),
        )
        .unwrap();
        assert_eq!(parsed.id, "bot:coder");
        assert!(parsed.is_bot);
        assert_eq!(parsed.hops, Some(2));
        let qualified = parse_turn_author(
            &json!({"id": "bot:coder", "name": "Coder", "is_bot": "true", "origin": "box"}),
        )
        .unwrap();
        assert_eq!(qualified.id, "bot:box/coder");
        assert!(qualified.is_bot);
        assert!(parse_turn_author(&json!({"other": 1})).is_none());
        assert_eq!(
            clean_text("  hi\u{0000}there  ").as_deref(),
            Some("hithere")
        );
        let normalized = parse_turn_author(&json!({"id": "x", "name": "y"})).unwrap();
        let (key, value) = turn_author_env(&normalized);
        assert_eq!(key, "HERMES_TURN_AUTHOR");
        assert!(value.contains("\"id\":\"x\""));
    }
}
