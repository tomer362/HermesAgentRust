//! Bedrock Converse prompt-caching policy and server-verdict suppression, mirroring
//! `agent/bedrock_adapter.py` (`_model_supports_prompt_cache`, `strip_cache_points`,
//! `recover_from_cache_point_rejection` and the cachePoint markers in `build_converse_kwargs`).
//!
//! Claude and Nova accept `cachePoint` blocks in system/tools/messages; other models reject
//! them, and Bedrock's accepted placements differ per family (Nova rejects `toolConfig.tools`).
//! Markers are only added for allowlisted families and each placement is dropped for the rest of
//! the process once Bedrock names it in a `ValidationException`.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, OnceLock};

use regex::Regex;
use serde_json::{Value, json};

pub(super) const PLACEMENTS: [&str; 3] = ["tools", "system", "messages"];
const CACHE_POINT_PATTERNS: [&str; 2] = ["anthropic.claude", "amazon.nova"];

static REJECTIONS: OnceLock<Mutex<BTreeMap<String, BTreeSet<String>>>> = OnceLock::new();

fn rejections() -> &'static Mutex<BTreeMap<String, BTreeSet<String>>> {
    REJECTIONS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn marker() -> Value {
    json!({"cachePoint": {"type": "default"}})
}

/// `_model_supports_prompt_cache`: unknown models stay unmarked (they reject cachePoint).
pub(super) fn supports_prompt_cache(model_id: &str) -> bool {
    let lower = model_id.to_ascii_lowercase();
    CACHE_POINT_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
}

/// Record that `model_id` refuses cachePoint blocks in `placement`.
pub(super) fn note_rejection(model_id: &str, placement: &str) {
    if !PLACEMENTS.contains(&placement) {
        return;
    }
    rejections()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(model_id.trim().to_ascii_lowercase())
        .or_default()
        .insert(placement.to_owned());
}

/// False once Bedrock has refused this placement for this model.
pub(super) fn allowed(model_id: &str, placement: &str) -> bool {
    !rejections()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&model_id.trim().to_ascii_lowercase())
        .is_some_and(|placements| placements.contains(placement))
}

/// Clear recorded cachePoint rejections (tests / profile switches).
pub fn reset_rejections() {
    rejections()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clear();
}

/// `cache_point_rejection_placement`: section named by Bedrock's JSON pointer, or `None` when
/// the error is not a cachePoint rejection. Unlocalisable placements fall back to `tools`.
pub(super) fn rejection_placement(detail: &str) -> Option<&'static str> {
    static PATH: OnceLock<Regex> = OnceLock::new();
    let lower = detail.to_ascii_lowercase();
    if !lower.contains("cachepoint")
        || (!lower.contains("not permitted") && !lower.contains("extraneous"))
    {
        return None;
    }
    let regex = PATH.get_or_init(|| {
        Regex::new(r"#/(?P<path>[A-Za-z0-9_./\[\]-]*)").expect("valid cachePoint pointer regex")
    });
    let path = regex
        .captures(detail)
        .and_then(|captures| captures.name("path"))
        .map(|matched| matched.as_str().to_ascii_lowercase())
        .unwrap_or_default();
    if path.contains("toolconfig") || path.contains("tools") {
        return Some("tools");
    }
    if path.contains("system") {
        return Some("system");
    }
    if path.contains("messages") {
        return Some("messages");
    }
    Some("tools")
}

fn is_marker(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|object| object.len() == 1 && object.contains_key("cachePoint"))
}

fn without_markers(blocks: &mut Vec<Value>) -> bool {
    let before = blocks.len();
    blocks.retain(|block| !is_marker(block));
    blocks.len() != before
}

/// Copy of the Converse body with `placement`'s cachePoint removed; returns whether anything
/// changed (a retry is futile when it did not).
pub(super) fn strip_cache_points(body: &mut Value, placement: &str) -> bool {
    match placement {
        "messages" => {
            let mut changed = false;
            if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
                for message in messages {
                    if let Some(content) = message.get_mut("content").and_then(Value::as_array_mut)
                    {
                        changed |= without_markers(content);
                    }
                }
            }
            changed
        }
        "system" => body
            .get_mut("system")
            .and_then(Value::as_array_mut)
            .is_some_and(without_markers),
        "tools" => body
            .get_mut("toolConfig")
            .and_then(|config| config.get_mut("tools"))
            .and_then(Value::as_array_mut)
            .is_some_and(without_markers),
        _ => false,
    }
}

/// `recover_from_cache_point_rejection`: classify a Bedrock rejection, strip that placement from
/// `body`, record the server verdict for `model_id`, and return whether a retry can help.
pub(super) fn recover_from_rejection(model_id: &str, detail: &str, body: &mut Value) -> bool {
    let Some(placement) = rejection_placement(detail) else {
        return false;
    };
    if !strip_cache_points(body, placement) {
        return false;
    }
    note_rejection(model_id, placement);
    true
}

/// Add cachePoint markers to system, tools, and the second-newest message (survives as the tail
/// grows) for allowlisted models whose placement has not been rejected.
pub(super) fn apply_prompt_cache_points(body: &mut Value, model_id: &str) {
    if !supports_prompt_cache(model_id) {
        return;
    }
    if allowed(model_id, "system")
        && let Some(system) = body.get_mut("system").and_then(Value::as_array_mut)
        && !system.is_empty()
    {
        system.push(marker());
    }
    if allowed(model_id, "tools")
        && let Some(tools) = body
            .get_mut("toolConfig")
            .and_then(|config| config.get_mut("tools"))
            .and_then(Value::as_array_mut)
        && !tools.is_empty()
    {
        tools.push(marker());
    }
    if allowed(model_id, "messages")
        && let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut)
        && messages.len() >= 2
    {
        let index = messages.len() - 2;
        if let Some(content) = messages
            .get_mut(index)
            .and_then(|message| message.get_mut("content"))
            .and_then(Value::as_array_mut)
            && !content.is_empty()
        {
            content.push(marker());
        }
    }
}

#[cfg(test)]
pub(super) static REJECTION_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    // Serializes tests that share the process-wide rejection store.

    fn sample_body() -> Value {
        json!({
            "system": [{"text": "Be helpful."}],
            "toolConfig": {"tools": [{"toolSpec": {"name": "test"}}]},
            "messages": [
                {"role": "user", "content": [{"text": "First"}]},
                {"role": "assistant", "content": [{"text": "Reply"}]},
                {"role": "user", "content": [{"text": "Second"}]}
            ]
        })
    }

    #[test]
    fn cache_points_apply_only_to_supported_families_on_three_placements() {
        let _guard = REJECTION_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_rejections();
        let mut claude = sample_body();
        apply_prompt_cache_points(&mut claude, "anthropic.claude-sonnet-4-6-20250514-v1:0");
        assert_eq!(claude["system"][1], marker());
        assert_eq!(claude["toolConfig"]["tools"][1], marker());
        assert_eq!(claude["messages"][1]["content"][1], marker());
        assert!(
            !claude["messages"][2]["content"]
                .as_array()
                .unwrap()
                .contains(&marker())
        );

        let mut nova = sample_body();
        apply_prompt_cache_points(&mut nova, "us.amazon.nova-pro-v1:0");
        assert_eq!(nova["system"][1], marker());

        let mut llama = sample_body();
        apply_prompt_cache_points(&mut llama, "meta.llama3-70b-instruct-v1:0");
        assert_eq!(llama, sample_body());
    }

    #[test]
    fn rejection_classification_and_stripping_are_scoped_to_placement() {
        let _guard = REJECTION_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_rejections();
        let nova = "us.amazon.nova-pro-v1:0";
        let detail = "An error occurred (ValidationException) when calling the ConverseStream operation: The model returned the following errors: Malformed input request: #/toolConfig/tools/18: extraneous key [cachePoint] is not permitted, please reformat your input and try again.";
        assert_eq!(rejection_placement(detail), Some("tools"));
        assert_eq!(
            rejection_placement(
                "Malformed input request: #/system/1: extraneous key [cachePoint] is not permitted"
            ),
            Some("system")
        );
        assert_eq!(
            rejection_placement(
                "Malformed input request: #/messages/2/content/3: extraneous key [cachePoint] is not permitted"
            ),
            Some("messages")
        );
        assert_eq!(
            rejection_placement("ThrottlingException: Too many requests"),
            None
        );
        assert_eq!(
            rejection_placement(
                "Malformed input request: #/toolConfig/tools/0: extraneous key [toolChoice] is not permitted"
            ),
            None
        );

        let mut body = sample_body();
        apply_prompt_cache_points(&mut body, nova);
        let mut retry = body.clone();
        assert!(recover_from_rejection(nova, detail, &mut retry));
        assert!(
            !retry["toolConfig"]["tools"]
                .as_array()
                .unwrap()
                .contains(&marker())
        );
        assert_eq!(retry["system"][1], marker());
        assert_eq!(retry["messages"][1]["content"][1], marker());
        assert_eq!(
            body["toolConfig"]["tools"][1],
            marker(),
            "original untouched"
        );

        // Later turns for the same model omit only the rejected placement.
        let mut rebuilt = sample_body();
        apply_prompt_cache_points(&mut rebuilt, nova);
        assert!(
            !rebuilt["toolConfig"]["tools"]
                .as_array()
                .unwrap()
                .contains(&marker())
        );
        assert_eq!(rebuilt["system"][1], marker());
        // Another model keeps all three markers.
        let mut claude = sample_body();
        apply_prompt_cache_points(&mut claude, "anthropic.claude-sonnet-4-6-20250514-v1:0");
        assert_eq!(claude["toolConfig"]["tools"][1], marker());
        // A rejection when no marker is present declines a retry.
        let mut plain = json!({"modelId": nova, "toolConfig": {"tools": [{"toolSpec": {}}]}});
        assert!(!recover_from_rejection(nova, detail, &mut plain));
        reset_rejections();
    }

    #[test]
    fn stripping_system_messages_and_tools_only_touches_markers() {
        let _guard = REJECTION_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        reset_rejections();
        let mut body = sample_body();
        apply_prompt_cache_points(&mut body, "anthropic.claude-opus-4-8-v1:0");
        assert!(strip_cache_points(&mut body, "system"));
        assert_eq!(body["system"].as_array().unwrap().len(), 1);
        assert!(!strip_cache_points(&mut body, "system"));
        assert!(strip_cache_points(&mut body, "messages"));
        assert_eq!(body["messages"][1]["content"].as_array().unwrap().len(), 1);
        assert!(strip_cache_points(&mut body, "tools"));
        assert_eq!(body["toolConfig"]["tools"].as_array().unwrap().len(), 1);
        assert!(!strip_cache_points(&mut body, "bogus"));
    }
}
