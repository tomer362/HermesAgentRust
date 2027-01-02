//! Per-channel ephemeral prompt resolution ported from upstream
//! `gateway/platforms/base.py::resolve_channel_prompt`.
//!
//! `platforms.<name>.extra.channel_prompts` maps a channel/topic id to a prompt string. Exact
//! channel ids win; thread/topic children inherit their parent's prompt when their own entry is
//! absent or blank. Blank / non-scalar prompts count as absent.

use std::collections::BTreeMap;

use serde_json::Value;

/// Resolve `extra["channel_prompts"]` for *channel_id*, falling back to *parent_id*.
pub fn resolve_channel_prompt(
    extra: &BTreeMap<String, Value>,
    channel_id: &str,
    parent_id: Option<&str>,
) -> Option<String> {
    let prompts = extra.get("channel_prompts")?.as_object()?;
    for key in [Some(channel_id), parent_id].into_iter().flatten() {
        if key.is_empty() {
            continue;
        }
        let Some(value) = prompts.get(key) else {
            continue;
        };
        let text = match value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Bool(flag) => flag.to_string(),
            _ => continue,
        };
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn extra(prompts: Value) -> BTreeMap<String, Value> {
        BTreeMap::from([("channel_prompts".to_owned(), prompts)])
    }

    #[test]
    fn exact_channel_wins_and_threads_inherit_parent() {
        let extra = extra(json!({
            "100": "Research mode",
            "200": "  Parent prompt  ",
            "201": "Own topic",
            "202": "   ",
        }));
        assert_eq!(
            resolve_channel_prompt(&extra, "100", None).as_deref(),
            Some("Research mode")
        );
        assert_eq!(
            resolve_channel_prompt(&extra, "201", Some("200")).as_deref(),
            Some("Own topic")
        );
        assert_eq!(
            resolve_channel_prompt(&extra, "999", Some("200")).as_deref(),
            Some("Parent prompt")
        );
        // A blank exact entry falls through to the parent prompt.
        assert_eq!(
            resolve_channel_prompt(&extra, "202", Some("200")).as_deref(),
            Some("Parent prompt")
        );
        assert_eq!(resolve_channel_prompt(&extra, "999", Some("nope")), None);
    }

    #[test]
    fn missing_malformed_and_null_prompts_are_absent() {
        assert_eq!(resolve_channel_prompt(&BTreeMap::new(), "1", None), None);
        assert_eq!(
            resolve_channel_prompt(&extra(json!(["not", "a", "map"])), "1", None),
            None
        );
        assert_eq!(
            resolve_channel_prompt(
                &extra(json!({"1": null, "2": {"nested": true}, "3": ["a"]})),
                "1",
                Some("2")
            ),
            None
        );
        assert_eq!(
            resolve_channel_prompt(&extra(json!({"1": 42})), "1", None).as_deref(),
            Some("42")
        );
    }
}
