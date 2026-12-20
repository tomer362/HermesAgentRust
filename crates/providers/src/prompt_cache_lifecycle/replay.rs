//! What a keep-alive replays (`agent/prompt_cache_lifecycle/replay.py`).

use serde_json::{Value, json};

/// Wires the warmer can replay a request on.
pub const WARMABLE_API_MODES: &[&str] = &["anthropic_messages", "chat_completions"];

/// True when the payload carries at least one `cache_control` marker.
pub fn has_cache_markers(payload: &Value) -> bool {
    fn walk(node: &Value) -> bool {
        match node {
            Value::Object(object) => {
                object.contains_key("cache_control") || object.values().any(walk)
            }
            Value::Array(items) => items.iter().any(walk),
            _ => false,
        }
    }
    ["system", "tools", "messages"]
        .iter()
        .any(|key| payload.get(*key).is_some_and(walk))
}

fn requests_effort(payload: &Value) -> bool {
    let off = ["none", "disabled", "off"];
    let extra = payload.get("extra_body");
    if let Some(reasoning) = extra.and_then(|value| value.get("reasoning"))
        && reasoning.is_object()
        && reasoning
            .get("enabled")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        && reasoning
            .get("effort")
            .and_then(Value::as_str)
            .is_none_or(|effort| !off.contains(&effort.trim().to_ascii_lowercase().as_str()))
    {
        return true;
    }
    let efforts = [
        payload.get("reasoning_effort").and_then(Value::as_str),
        extra
            .and_then(|value| value.get("reasoning_effort"))
            .and_then(Value::as_str),
    ];
    efforts
        .into_iter()
        .flatten()
        .any(|effort| !off.contains(&effort.trim().to_ascii_lowercase().as_str()))
}

fn supports_adaptive_thinking(model: &str) -> bool {
    let model = model.to_lowercase();
    let legacy = [
        "claude-3",
        "claude-opus-4-0",
        "claude-opus-4.0",
        "claude-opus-4-1",
        "claude-opus-4.1",
        "claude-sonnet-4-0",
        "claude-sonnet-4.0",
        "claude-opus-4-2025",
        "claude-sonnet-4-2025",
        "claude-opus-4-5",
        "claude-opus-4.5",
        "claude-sonnet-4-5",
        "claude-sonnet-4.5",
        "claude-haiku-4-5",
    ];
    model.contains("kimi")
        || (model.contains("claude") && !legacy.iter().any(|prefix| model.contains(prefix)))
}

/// Whether replaying with the small output cap leaves the cache entry untouched.
pub fn is_replayable(payload: &Value) -> bool {
    if let Some(thinking) = payload.get("thinking")
        && thinking.get("type").and_then(Value::as_str) == Some("enabled")
        && thinking.get("budget_tokens").is_some()
    {
        return false;
    }
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    if model.to_lowercase().contains("claude") && requests_effort(payload) {
        return supports_adaptive_thinking(model);
    }
    true
}

/// Smallest output cap the replay may carry: OpenAI GPT-5/o-series refuse under 16.
pub fn replay_output_cap(model: &str) -> u64 {
    let model = model.to_lowercase();
    let bare = model.rsplit('/').next().unwrap_or("");
    let reasoning = bare.starts_with("o")
        && bare.chars().nth(1).is_some_and(|c| c.is_ascii_digit())
        || ["gpt-5", "gpt-6", "gpt-7", "gpt-8", "gpt-9"]
            .iter()
            .any(|prefix| bare.starts_with(prefix));
    if reasoning { 16 } else { 1 }
}

const EXTRA_BODY_OUTPUT_CAPS: [&str; 3] =
    ["max_tokens", "max_completion_tokens", "max_output_tokens"];

/// The Chat Completions keep-alive: same prompt, smallest accepted output cap, not streamed, and
/// no `extra_body` field that could lift that cap.
pub fn bounded_chat_replay(payload: &Value, model: &str) -> Value {
    let mut kwargs = payload.as_object().cloned().unwrap_or_default();
    kwargs.remove("stream");
    kwargs.remove("stream_options");
    kwargs.remove("timeout");
    let key = if kwargs.contains_key("max_completion_tokens") {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    kwargs.insert(key.into(), json!(replay_output_cap(model)));
    if let Some(extra) = kwargs.get_mut("extra_body").and_then(Value::as_object_mut) {
        for key in EXTRA_BODY_OUTPUT_CAPS {
            extra.remove(key);
        }
    }
    Value::Object(kwargs)
}

/// Whether a client honours the bounded replay cap as given. The port's own clients send the cap
/// as passed; unknown/foreign clients are not warmed.
pub fn replay_cap_honoured(
    reported_effective_cap: Option<u64>,
    payload: &Value,
    model: &str,
    api_mode: &str,
) -> bool {
    let replay = if api_mode == "chat_completions" {
        bounded_chat_replay(payload, model)
    } else {
        let mut copy = payload.clone();
        copy["max_tokens"] = json!(1);
        copy
    };
    let cap = replay
        .get("max_completion_tokens")
        .or_else(|| replay.get("max_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(1);
    match reported_effective_cap {
        Some(effective) => effective <= cap,
        None => true,
    }
}

/// Rough token estimate used for request split (characters / 4, minimum 1 per non-empty value).
pub fn estimate_tokens(value: &Value) -> u64 {
    fn chars(value: &Value) -> usize {
        match value {
            Value::String(text) => text.len(),
            Value::Array(items) => items.iter().map(chars).sum(),
            Value::Object(object) => object.values().map(chars).sum::<usize>() + object.len() * 2,
            _ => 0,
        }
    }
    chars(value).div_ceil(4) as u64
}

fn carries_marker(value: &Value) -> bool {
    match value {
        Value::Object(object) => {
            object.contains_key("cache_control") || object.values().any(carries_marker)
        }
        Value::Array(items) => items.iter().any(carries_marker),
        _ => false,
    }
}

/// `(cached, uncached)` rough prompt tokens of a request payload once it is sent.
pub fn request_split(payload: &Value) -> (u64, u64) {
    let empty = Vec::new();
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let system = payload.get("system");
    let tools = payload.get("tools").cloned().unwrap_or_else(|| json!([]));
    let mut head = estimate_tokens(&tools);
    if let Some(system) = system.filter(|value| !value.is_null()) {
        head += estimate_tokens(system);
    }
    let marked = messages
        .iter()
        .enumerate()
        .filter(|(_, message)| carries_marker(message))
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    let has_head_marker =
        system.is_some_and(carries_marker) || payload.get("tools").is_some_and(carries_marker);
    if marked.is_empty() && !has_head_marker {
        return (head + estimate_tokens(&Value::Array(messages.clone())), 0);
    }
    let cut = marked.last().map_or(0, |index| index + 1);
    let cached = head + estimate_tokens(&Value::Array(messages[..cut].to_vec()));
    let uncached = estimate_tokens(&Value::Array(messages[cut..].to_vec()));
    (cached, uncached)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_caps_follow_openai_reasoning_families() {
        assert_eq!(replay_output_cap("deepseek/deepseek-v4-flash"), 1);
        assert_eq!(replay_output_cap("openai/gpt-5.6-luna"), 16);
        assert_eq!(replay_output_cap("o3"), 16);
        assert_eq!(replay_output_cap("grok-4"), 1);
    }

    #[test]
    fn bounded_chat_replay_drops_stream_and_lifting_caps() {
        let payload = json!({
            "model": "gemini-4-pro",
            "max_tokens": 8192,
            "stream": true,
            "stream_options": {"include_usage": true},
            "messages": [],
            "extra_body": {"thinking_config": {"thinkingBudget": 0}, "max_output_tokens": 1_048_576},
        });
        let replay = bounded_chat_replay(&payload, "gemini-4-pro");
        assert_eq!(replay["max_tokens"], 1);
        assert!(replay.get("stream").is_none());
        assert!(replay.get("stream_options").is_none());
        assert!(replay["extra_body"].get("max_output_tokens").is_none());
        assert!(replay["extra_body"].get("thinking_config").is_some());
    }

    #[test]
    fn budget_thinking_is_not_replayable() {
        assert!(!is_replayable(&json!({
            "thinking": {"type": "enabled", "budget_tokens": 2048}
        })));
        assert!(is_replayable(&json!({"thinking": {"type": "adaptive"}})));
        assert!(!is_replayable(&json!({
            "model": "claude-opus-4-5",
            "reasoning_effort": "high"
        })));
        assert!(is_replayable(&json!({
            "model": "claude-opus-4-7",
            "reasoning_effort": "high"
        })));
    }

    #[test]
    fn markers_and_request_split() {
        let unmarked = json!({
            "messages": [{"role": "user", "content": "hello"}]
        });
        assert!(!has_cache_markers(&unmarked));
        let (cached, uncached) = request_split(&unmarked);
        assert!(cached > 0 && uncached == 0);

        let marked = json!({
            "system": [{"type": "text", "text": "sys", "cache_control": {"type": "ephemeral"}}],
            "messages": [
                {"role": "user", "content": [{"type": "text", "text": "hi", "cache_control": {"type": "ephemeral"}}]},
                {"role": "assistant", "content": "tail"}
            ]
        });
        assert!(has_cache_markers(&marked));
        let (cached, uncached) = request_split(&marked);
        assert!(cached > uncached && uncached > 0);
    }
}
