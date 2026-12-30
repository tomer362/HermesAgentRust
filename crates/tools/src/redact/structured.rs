//! Structure-aware, fail-closed secret redaction (`agent/redact_structured.py`).
//!
//! Walks a JSON-shaped payload and redacts string leaves in the context of their key while
//! preserving structure and scalar types. The result must be a fixed point of the authoritative
//! text redactor: if a soft pass cannot settle (for example because a head/tail mask is itself
//! remasked or a redactor corrupts JSON syntax), a hard pass masks every string leaf; if even
//! that never settles the payload is replaced by a content-free sentinel.

use serde_json::{Map, Value, json};

const MASK: &str = "***";
const SENTINEL: &str = "[redaction-unverified]";

fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned())
}

fn redact_leaf_with<F>(value: &str, key: Option<&str>, hard: bool, redact: &F) -> String
where
    F: Fn(&str) -> String,
{
    if hard {
        return MASK.to_owned();
    }
    let prefix = key
        .map(|key| format!("{}: ", json_string(key)))
        .unwrap_or_default();
    let mut redacted = format!("{prefix}{}", json_string(value));
    for _ in 0..4 {
        let leaf = redacted.clone();
        redacted = redact(&redacted);
        if redacted == leaf {
            break;
        }
    }
    if !redacted.starts_with(&prefix) {
        return MASK.to_owned();
    }
    let tail = &redacted[prefix.len()..];
    match serde_json::from_str::<Value>(tail) {
        Ok(Value::String(lifted)) => lifted,
        _ => MASK.to_owned(),
    }
}

fn walk_with<F>(value: &Value, key: Option<&str>, hard: bool, redact: &F) -> Value
where
    F: Fn(&str) -> String,
{
    match value {
        Value::Object(map) => {
            let mut result = Map::new();
            for (item_key, item) in map {
                let safe_key = redact_leaf_with(item_key, None, false, redact);
                let child = walk_with(item, Some(&safe_key), hard, redact);
                result.insert(safe_key, child);
            }
            Value::Object(result)
        }
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| walk_with(item, None, hard, redact))
                .collect(),
        ),
        Value::String(text) => Value::String(redact_leaf_with(text, key, hard, redact)),
        other => other.clone(),
    }
}

fn settled_with<F>(payload: &Value, redact: &F) -> bool
where
    F: Fn(&str) -> String,
{
    serde_json::to_string(payload)
        .map(|serialized| redact(&serialized) == serialized)
        .unwrap_or(false)
}

/// Redact string leaves while preserving JSON-shaped structure; never returns raw content when
/// the redactor cannot produce a settled result.
pub fn redact_structured_with<F>(payload: &Value, redact: F) -> Value
where
    F: Fn(&str) -> String,
{
    let walked = walk_with(payload, None, false, &redact);
    if settled_with(&walked, &redact) {
        return walked;
    }
    let masked = walk_with(payload, None, true, &redact);
    if settled_with(&masked, &redact) {
        return masked;
    }
    match payload {
        Value::Object(_) => json!({"_redaction": SENTINEL}),
        Value::Array(_) => json!([SENTINEL]),
        _ => Value::String(SENTINEL.to_owned()),
    }
}

/// Redact string leaves with the authoritative `redact_sensitive_text(force=true)` pass.
pub fn redact_structured(payload: &Value) -> Value {
    redact_structured_with(payload, |text| super::redact_sensitive_text(text, true))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settled(payload: &Value) -> bool {
        let serialized = serde_json::to_string(payload).unwrap();
        super::super::redact_sensitive_text(&serialized, true) == serialized
    }

    #[test]
    fn redacts_secret_leaves_and_keeps_structure_and_benign_values() {
        let benign = json!({
            "summary": "fixed the bug in run_agent.py",
            "changed_files": ["run_agent.py", "cli.py"],
            "nested": {"count": 12, "ratio": 0.75, "ok": true, "nothing": null, "empty": ""},
        });
        assert_eq!(redact_structured(&benign), benign);

        let payload = json!({
            "deep": {"inner": {"password": "Zq8xUniqueStructPassword!"}},
            "rows": [{"api_key": "structApiKeyUnique123"}, ["x-api-key: structHeaderUnique123"]],
            "note": format!("ghp_{}", "A".repeat(40)),
            "db": "postgres://user:UniqueDbPass987@localhost:5432/db",
            "counts": {format!("ghp_{}", "B".repeat(40)): "one call"},
            "keep": "plain",
        });
        let out = redact_structured(&payload);
        let serialized = serde_json::to_string(&out).unwrap();
        for secret in [
            "Zq8xUniqueStructPassword!",
            "structApiKeyUnique123",
            "structHeaderUnique123",
            &"A".repeat(40),
            "UniqueDbPass987",
            &"B".repeat(40),
        ] {
            assert!(!serialized.contains(secret), "{serialized}");
        }
        assert_eq!(out["keep"], "plain");
        assert_eq!(out["deep"]["inner"]["password"], MASK);
        assert!(out["rows"].is_array());
        assert!(settled(&out));

        let corrupting = json!({"cmd": "psql; export DB_PASSWORD=pw1longervalue99"});
        let out = redact_structured(&corrupting);
        assert!(
            !serde_json::to_string(&out)
                .unwrap()
                .contains("pw1longervalue99")
        );
        assert!(settled(&out));
    }

    #[test]
    fn nonserializable_or_secret_carrying_scalars_stay_fixed_points() {
        let long = "z".repeat(40);
        let payload = json!({
            "n": 5, "f": 1.5, "b": false, "nil": null,
            "token": format!("sk-proj-{long}"),
            "nested": [format!("OPENAI_API_KEY=sk-{long}"), "plain"],
        });
        let out = redact_structured(&payload);
        assert_eq!(out["n"], 5);
        assert_eq!(out["f"], 1.5);
        assert_eq!(out["b"], false);
        assert!(out["nil"].is_null());
        assert!(!serde_json::to_string(&out).unwrap().contains(&long));
        assert!(settled(&out));

        // Hard-pass fallback when a redactor never settles.
        let never = redact_structured_with(&json!({"tok": "sk-abcdefghijklmnopqrst"}), |text| {
            format!("{text}!")
        });
        assert_eq!(never, json!({"_redaction": "[redaction-unverified]"}));
        let array = redact_structured_with(&json!(["sk-abcdefghijklmnopqrst"]), |text| {
            format!("{text}!")
        });
        assert_eq!(array, json!(["[redaction-unverified]"]));
        let scalar =
            redact_structured_with(&json!("sk-abcdefghijklmnopqrst"), |text| format!("{text}!"));
        assert_eq!(scalar, json!("[redaction-unverified]"));

        // Truncating/garbling redactor cannot pass raw data through the leaf parser.
        let garbled = redact_structured_with(&json!({"tok": "sk-abcdefghijklmnopqrst"}), |text| {
            text.chars()
                .take(text.chars().count().saturating_sub(6))
                .collect()
        });
        assert!(
            !serde_json::to_string(&garbled)
                .unwrap()
                .contains("sk-abcdefghijklmnopqrst")
        );
    }
}
