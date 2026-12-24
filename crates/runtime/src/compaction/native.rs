//! Native OpenAI Responses server-side compaction helpers, ported from
//! `agent/native_compaction.py` at 403e2102.
//!
//! Eligibility is deliberately narrow: gpt-5.6 family on api.openai.com or the Codex backend,
//! plus gpt-6 Astra on official Codex OAuth. The local compressor stays armed as fallback and
//! the native threshold is clamped below the local trigger.

use serde_json::{Value, json};

use super::{SUMMARY_PREFIX, estimate_tokens_rough, is_summary_text};

/// Native compaction fires this far below the local trigger so the server gets the first shot.
pub const LOCAL_TRIGGER_SAFETY_MARGIN: u64 = 8_192;
/// Fallback when automatic mode has no local trigger to follow.
pub const DEFAULT_COMPACT_THRESHOLD: u64 = 200_000;
const MIN_NATIVE_THRESHOLD: u64 = 1_024;
const ELIGIBLE_MODEL_MARKER: &str = "gpt-5.6";

/// Retention budgets for plaintext user messages / local summaries carried across a native
/// compaction boundary (mirrors Codex CLI's RETAINED_MESSAGE_TOKEN_BUDGET).
pub const RETAINED_USER_MESSAGE_TOKEN_BUDGET: u64 = 64_000;
pub const RETAINED_SUMMARY_TOKEN_BUDGET: u64 = 32_000;
const CHARS_PER_TOKEN: usize = 4;

/// Inputs to `native_compaction_context_management`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NativeSettings {
    pub enabled: bool,
    pub compression_enabled: bool,
    pub checkpoint_required: bool,
    pub configured_threshold: Option<u64>,
    pub local_trigger_tokens: Option<u64>,
    pub model: String,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub is_codex_backend: bool,
    pub is_xai_responses: bool,
    pub endpoint_native_compaction: bool,
    pub trusted_openai_native_proxy: bool,
}

fn split_url(base_url: &str) -> Option<(&str, &str, Option<&str>, &str)> {
    let raw = base_url.trim();
    let (scheme, rest) = raw.split_once("://")?;
    let (authority, path) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, after) = rest.split_once(']')?;
        let port = after.strip_prefix(':');
        (host, port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        (host, Some(port))
    } else {
        (authority, None)
    };
    Some((scheme, host, port, path))
}

fn host_of(base_url: &str) -> Option<String> {
    let (_, host, _, _) = split_url(base_url)?;
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// `is_astra_model`: `gpt-6-astra` or its `-900k` picker alias, with or without vendor prefix.
pub fn is_astra_model(model: &str) -> bool {
    let bare = model
        .trim()
        .to_ascii_lowercase()
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_owned();
    matches!(bare.as_str(), "gpt-6-astra" | "gpt-6-astra-900k")
}

/// `is_official_codex_base_url`: https://chatgpt.com/backend-api/codex[/...] only.
pub fn is_official_codex_base_url(base_url: &str) -> bool {
    let Some((scheme, host, port, path)) = split_url(base_url) else {
        return false;
    };
    let path = format!("/{}", path.trim_end_matches('/'));
    scheme.eq_ignore_ascii_case("https")
        && host.eq_ignore_ascii_case("chatgpt.com")
        && matches!(port, None | Some("443" | ""))
        && (path == "/backend-api/codex" || path.starts_with("/backend-api/codex/"))
}

/// `is_native_compaction_model`: gpt-5.6 family anywhere, or Astra on official Codex OAuth.
pub fn is_native_compaction_model(
    model: Option<&str>,
    provider: Option<&str>,
    base_url: Option<&str>,
) -> bool {
    let model = model.unwrap_or("");
    model.to_ascii_lowercase().contains(ELIGIBLE_MODEL_MARKER)
        || (is_astra_model(model)
            && provider
                .unwrap_or("")
                .trim()
                .eq_ignore_ascii_case("openai-codex")
            && is_official_codex_base_url(base_url.unwrap_or("")))
}

/// `direct_default` in `resolve_native_compaction_capabilities`: provider `openai` with no
/// configured base URL uses the official default endpoint.
pub fn direct_default_openai_route(provider: Option<&str>, base_url: Option<&str>) -> bool {
    provider.is_some_and(|name| name.trim().eq_ignore_ascii_case("openai"))
        && base_url.is_none_or(|url| url.trim().is_empty())
}

/// `is_direct_openai_route`: api.openai.com or the ChatGPT Codex backend — nothing else.
pub fn is_direct_openai_route(base_url: Option<&str>, is_codex_backend: bool) -> bool {
    if is_codex_backend {
        return true;
    }
    base_url
        .and_then(host_of)
        .is_some_and(|host| host == "api.openai.com")
}

/// `resolve_native_compaction_capabilities`: a resolved `false` is distinct from unresolved and
/// must survive model switches unchanged.
pub fn resolve_native_compaction_capabilities(
    model: Option<&str>,
    base_url: Option<&str>,
    provider: Option<&str>,
    is_codex_backend: bool,
) -> bool {
    let direct_default = provider.unwrap_or("").trim().eq_ignore_ascii_case("openai")
        && base_url.is_none_or(|url| url.trim().is_empty());
    is_native_compaction_model(model, provider, base_url)
        && (direct_default || is_direct_openai_route(base_url, is_codex_backend))
}

/// `_positive_int` for an already-parsed JSON value: positive integer-like, never bool/float.
pub fn positive_threshold_value(value: &Value) -> Option<u64> {
    match value {
        // Floats (even integral ones) and booleans are rejected like upstream `reject=(bool, float)`.
        Value::Number(number) => number.as_u64().filter(|value| *value > 0),
        Value::String(text) => text.trim().parse::<u64>().ok().filter(|value| *value > 0),
        _ => None,
    }
}

/// `resolve_compact_threshold`: automatic mode (or invalid threshold) follows the local trigger
/// minus the safety margin; explicit positive values clamp down so native fires first.
pub fn resolve_compact_threshold(
    configured_threshold: Option<u64>,
    local_trigger_tokens: Option<u64>,
) -> u64 {
    let local = local_trigger_tokens.filter(|value| *value > 0);
    let upper = local.map(|local| {
        let clamped = if local > LOCAL_TRIGGER_SAFETY_MARGIN {
            local - LOCAL_TRIGGER_SAFETY_MARGIN
        } else {
            (local as f64 * 0.8) as u64
        };
        clamped.max(MIN_NATIVE_THRESHOLD)
    });
    let Some(configured) = configured_threshold.filter(|value| *value > 0) else {
        return upper.unwrap_or(DEFAULT_COMPACT_THRESHOLD);
    };
    let Some(upper) = upper else {
        return configured;
    };
    configured.min(upper).max(MIN_NATIVE_THRESHOLD)
}

/// `native_compaction_context_management`: `Some` payload sends `context_management`; `None`
/// means "do not send". Every gate is re-evaluated per request so a model switch or config
/// disable takes effect on the next call.
pub fn native_compaction_context_management(settings: &NativeSettings) -> Option<Vec<Value>> {
    if !settings.enabled || !settings.compression_enabled || settings.checkpoint_required {
        return None;
    }
    if settings.is_xai_responses || !settings.endpoint_native_compaction {
        return None;
    }
    if !is_native_compaction_model(
        Some(&settings.model),
        settings.provider.as_deref(),
        settings.base_url.as_deref(),
    ) {
        return None;
    }
    if !settings.trusted_openai_native_proxy
        && !direct_default_openai_route(settings.provider.as_deref(), settings.base_url.as_deref())
        && !is_direct_openai_route(settings.base_url.as_deref(), settings.is_codex_backend)
    {
        return None;
    }
    let threshold =
        resolve_compact_threshold(settings.configured_threshold, settings.local_trigger_tokens);
    Some(vec![
        json!({"type": "compaction", "compact_threshold": threshold}),
    ])
}

/// `has_compaction_checkpoint`: a sidecar carries a non-blank compaction checkpoint.
pub fn has_compaction_checkpoint(items: &[Value]) -> bool {
    items.iter().any(|item| {
        is_compaction_item(item)
            && item
                .get("encrypted_content")
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
    })
}

/// `merge_interim_reasoning_items`: a checkpoint from an earlier incomplete response survives a
/// continuation that does not re-emit it.
pub fn merge_interim_reasoning_items(prior: &[Value], new: &[Value]) -> Vec<Value> {
    let keep_prior: Vec<Value> = prior
        .iter()
        .filter(|item| is_compaction_item(item))
        .cloned()
        .collect();
    if has_compaction_checkpoint(new) || keep_prior.is_empty() {
        return new.to_vec();
    }
    keep_prior.into_iter().chain(new.iter().cloned()).collect()
}

const REJECTION_MARKERS: [&str; 11] = [
    "unknown",
    "unsupported",
    "invalid",
    "unexpected",
    "not permitted",
    "not allowed",
    "unrecognized",
    "extra field",
    "no such",
    "bad request",
    "not supported",
];

/// `is_native_compaction_rejection`: status 400/unknown plus field name with rejection wording.
pub fn is_native_compaction_rejection(error: &str, status_code: Option<u16>) -> bool {
    if status_code.is_some_and(|status| status != 400) {
        return false;
    }
    let text = error.to_ascii_lowercase();
    if !text.contains("context_management") && !text.contains("compact_threshold") {
        return false;
    }
    REJECTION_MARKERS.iter().any(|marker| text.contains(marker))
}

fn is_compaction_item(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("compaction")
}

fn approx_tokens(text: &str) -> u64 {
    estimate_tokens_rough(text).max(1)
}

fn head_within_budget(text: &str, budget: u64) -> String {
    let chars: Vec<char> = text.chars().collect();
    let max_chars = usize::try_from(budget)
        .unwrap_or(usize::MAX)
        .saturating_mul(CHARS_PER_TOKEN)
        .min(chars.len());
    let head: String = chars[..max_chars].iter().collect();
    if head.is_ascii() {
        return head;
    }
    let (mut low, mut high) = (0usize, max_chars);
    while low < high {
        let mid = (low + high).div_ceil(2);
        let candidate: String = chars[..mid].iter().collect();
        if approx_tokens(&candidate) <= budget {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    chars[..low].iter().collect()
}

fn extract_part_text(part: &Value) -> Option<&str> {
    if let Some(text) = part.as_str() {
        return (!text.trim().is_empty()).then_some(text);
    }
    let object = part.as_object()?;
    for key in ["text", "input_text", "output_text"] {
        if let Some(text) = object.get(key).and_then(Value::as_str)
            && !text.trim().is_empty()
        {
            return Some(text);
        }
    }
    object
        .get("metadata")
        .and_then(|meta| meta.get("text"))
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
}

/// `_extract_item_text`: measurable text from a Responses item (string/multipart/metadata).
fn extract_item_text(item: &Value) -> Option<String> {
    let object = item.as_object()?;
    let content = object.get("content").or_else(|| object.get("output_text"));
    match content {
        Some(Value::String(text)) => {
            let text = text.trim();
            (!text.is_empty()).then(|| text.to_owned())
        }
        Some(Value::Array(parts)) => {
            let mut texts = Vec::new();
            for part in parts {
                if let Some(text) = extract_part_text(part) {
                    let text = text.trim();
                    if !text.is_empty() {
                        texts.push(text.to_owned());
                    }
                }
            }
            (!texts.is_empty()).then(|| texts.join(" "))
        }
        _ => None,
    }
}

fn has_retainable_image_content(item: &Value) -> bool {
    item.get("content")
        .and_then(Value::as_array)
        .is_some_and(|parts| {
            parts.iter().any(|part| {
                let Some(object) = part.as_object() else {
                    return false;
                };
                object
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("input_image"))
                    && object
                        .get("image_url")
                        .and_then(Value::as_str)
                        .is_some_and(|url| !url.trim().is_empty())
            })
        })
}

/// `_input_text_parts_cost`: only the adapter-owned text-only typed shape; `None` otherwise.
fn input_text_parts_cost(content: &Value) -> Option<u64> {
    let parts = content.as_array()?;
    if parts.is_empty() {
        return None;
    }
    let mut total = 0u64;
    for part in parts {
        let object = part.as_object()?;
        if object.get("type").and_then(Value::as_str) != Some("input_text") {
            return None;
        }
        let text = object.get("text").and_then(Value::as_str)?;
        total += approx_tokens(text);
    }
    Some(total)
}

fn truncate_input_text_parts(parts: &[Value], mut budget: u64) -> Vec<Value> {
    let mut head = Vec::new();
    for part in parts {
        let Some(object) = part.as_object() else {
            break;
        };
        let Some(text) = object.get("text").and_then(Value::as_str) else {
            break;
        };
        let cost = approx_tokens(text);
        if cost > budget {
            let kept = head_within_budget(text, budget);
            if !kept.is_empty() {
                let mut copy = object.clone();
                copy.insert("text".to_owned(), Value::String(kept));
                head.push(Value::Object(copy));
            }
            break;
        }
        head.push(part.clone());
        budget -= cost;
    }
    head
}

fn flatten_source_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| extract_part_text(part).map(str::to_owned))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::Object(map)) => map
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        _ => String::new(),
    }
}

fn source_is_summary(source: &Value) -> bool {
    let metadata = source
        .get("_compressed_summary")
        .or_else(|| source.get("compressed_summary"))
        .and_then(Value::as_bool)
        == Some(true);
    metadata || is_summary_text(flatten_source_text(source.get("content")).trim_start())
}

/// `prune_pre_checkpoint_items`: restructure Responses input around the newest contiguous
/// compaction-checkpoint run, retaining pre-checkpoint user messages and canonical summaries
/// within budget.
///
/// `item_sources` is parallel to `items` and carries the raw chat message each item came from
/// (when the conversion was lossy); pass `&[]` when unavailable.
pub fn prune_pre_checkpoint_items(
    items: &[Value],
    retained_user_token_budget: u64,
    retained_summary_token_budget: u64,
    enable_summary_retention: bool,
    item_sources: &[Value],
) -> Vec<Value> {
    if items.is_empty() {
        return items.to_vec();
    }
    let Some(last_checkpoint) = items.iter().rposition(is_compaction_item) else {
        return items.to_vec();
    };
    let mut first_checkpoint = last_checkpoint;
    while first_checkpoint > 0 && is_compaction_item(&items[first_checkpoint - 1]) {
        first_checkpoint -= 1;
    }
    let pre = &items[..first_checkpoint];
    let has_sources = item_sources.len() == items.len();
    let mut retained_reversed: Vec<Value> = Vec::new();
    let mut user_remaining = retained_user_token_budget;
    let mut summary_remaining = retained_summary_token_budget;
    let mut seen_summaries: Vec<String> = Vec::new();

    for (offset, item) in pre.iter().enumerate().rev() {
        let source = has_sources.then(|| &item_sources[offset]);
        if enable_summary_retention
            && let Some(source) = source
            && source_is_summary(source)
        {
            let text = flatten_source_text(source.get("content"));
            if !text.trim().is_empty()
                && summary_remaining > 0
                && !seen_summaries.iter().any(|seen| seen == &text)
            {
                let cost = approx_tokens(&text);
                if cost <= summary_remaining {
                    let role = source
                        .get("role")
                        .and_then(Value::as_str)
                        .filter(|role| matches!(*role, "user" | "assistant"))
                        .unwrap_or("assistant");
                    seen_summaries.push(text.clone());
                    retained_reversed.push(json!({
                        "type": "message",
                        "role": role,
                        "content": text,
                    }));
                    summary_remaining -= cost;
                }
            }
            continue;
        }
        if item
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|kind| kind != "message")
        {
            continue;
        }
        let is_summary = enable_summary_retention
            && (is_compaction_item(item)
                || item.get("_compressed_summary").and_then(Value::as_bool) == Some(true)
                || extract_item_text(item).is_some_and(|text| is_summary_text(text.trim_start())));
        let is_user = item.get("role").and_then(Value::as_str) == Some("user");
        if !is_user && !is_summary {
            continue;
        }
        let text = match extract_item_text(item) {
            Some(text) => text,
            None => {
                if is_user && has_retainable_image_content(item) {
                    String::new()
                } else {
                    continue;
                }
            }
        };
        if is_summary {
            if summary_remaining > 0 && !seen_summaries.iter().any(|seen| seen == &text) {
                let cost = approx_tokens(&text);
                if cost <= summary_remaining {
                    seen_summaries.push(text);
                    retained_reversed.push(item.clone());
                    summary_remaining -= cost;
                }
            }
            continue;
        }
        if user_remaining == 0 {
            continue;
        }
        let content = item.get("content").cloned().unwrap_or(Value::Null);
        let parts_cost = input_text_parts_cost(&content);
        let cost = parts_cost.unwrap_or_else(|| approx_tokens(&text));
        if cost <= user_remaining {
            retained_reversed.push(item.clone());
            user_remaining -= cost;
            continue;
        }
        let (kept, keep) = match &content {
            Value::String(raw) => {
                let head = head_within_budget(raw, user_remaining);
                let keep = !head.trim().is_empty();
                (Value::String(head), keep)
            }
            _ if parts_cost.is_some() => {
                let head = truncate_input_text_parts(
                    content.as_array().expect("parts cost implies array"),
                    user_remaining,
                );
                let keep = head.iter().any(|part| {
                    part.get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|text| !text.trim().is_empty())
                });
                (Value::Array(head), keep)
            }
            _ => (Value::Null, false),
        };
        if keep {
            let mut copy = item.clone();
            copy["content"] = kept;
            retained_reversed.push(copy);
        }
        // A non-truncatable boundary must not let an older completed ask replace it.
        user_remaining = 0;
    }

    let mut result: Vec<Value> = items[first_checkpoint..=last_checkpoint].to_vec();
    result.extend(retained_reversed.into_iter().rev());
    result.extend(items[last_checkpoint + 1..].iter().cloned());
    result
}

/// Whether a message's content starts with the canonical summary prefix (exposed for provider
/// source checks/tests).
pub fn is_canonical_summary_text(text: &str) -> bool {
    text.trim_start().starts_with(SUMMARY_PREFIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(model: &str, base_url: &str) -> NativeSettings {
        NativeSettings {
            enabled: true,
            compression_enabled: true,
            checkpoint_required: false,
            configured_threshold: None,
            local_trigger_tokens: None,
            model: model.to_owned(),
            provider: Some("openai".into()),
            base_url: Some(base_url.to_owned()),
            is_codex_backend: false,
            is_xai_responses: false,
            endpoint_native_compaction: true,
            trusted_openai_native_proxy: false,
        }
    }

    #[test]
    fn model_and_route_gates_are_narrow() {
        assert!(is_native_compaction_model(Some("gpt-5.6"), None, None));
        assert!(is_native_compaction_model(Some("gpt-5.6-mini"), None, None));
        assert!(is_native_compaction_model(
            Some("GPT-5.6-2026-07-15"),
            None,
            None
        ));
        for model in [
            "gpt-5.1",
            "gpt-5.2",
            "gpt-5.3-codex",
            "gpt-4o",
            "o3",
            "",
            "gpt-6-astra",
        ] {
            assert!(
                !is_native_compaction_model(Some(model), None, None),
                "{model}"
            );
        }
        assert!(is_native_compaction_model(
            Some("gpt-6-astra"),
            Some("openai-codex"),
            Some("https://chatgpt.com/backend-api/codex")
        ));
        assert!(!is_native_compaction_model(
            Some("gpt-6-astra"),
            Some("openai-codex"),
            Some("https://chatgpt.com/backend-api/codex.evil.test")
        ));
        assert!(is_direct_openai_route(
            Some("https://api.openai.com/v1"),
            false
        ));
        assert!(is_direct_openai_route(
            Some("https://chatgpt.com/backend-api/codex"),
            true
        ));
        for url in [
            "https://openrouter.ai/api/v1",
            "https://api.x.ai/v1",
            "http://localhost:1234/v1",
            "https://api.openai.com.evil.com/v1",
            "",
        ] {
            assert!(!is_direct_openai_route(Some(url), false), "{url}");
        }
        assert!(!is_direct_openai_route(None, false));
        assert!(resolve_native_compaction_capabilities(
            Some("gpt-5.6"),
            Some("https://api.openai.com/v1"),
            None,
            false
        ));
        assert!(!resolve_native_compaction_capabilities(
            Some("gpt-5.6"),
            Some("https://openrouter.ai/v1"),
            None,
            false
        ));
        assert!(resolve_native_compaction_capabilities(
            Some("gpt-5.6"),
            None,
            Some("openai"),
            false
        ));
    }

    #[test]
    fn threshold_resolution_clamps_below_local_trigger() {
        assert_eq!(
            resolve_compact_threshold(None, None),
            DEFAULT_COMPACT_THRESHOLD
        );
        assert_eq!(resolve_compact_threshold(None, Some(250_000)), 241_808);
        assert_eq!(resolve_compact_threshold(None, Some(10_000)), 1_808);
        assert_eq!(resolve_compact_threshold(None, Some(5_000)), 4_000);
        assert_eq!(resolve_compact_threshold(None, Some(1_000)), 1_024);
        assert_eq!(
            resolve_compact_threshold(Some(100_000), Some(250_000)),
            100_000
        );
        assert_eq!(
            resolve_compact_threshold(Some(300_000), Some(250_000)),
            241_808
        );
        assert_eq!(resolve_compact_threshold(Some(100), None), 100);
        assert_eq!(positive_threshold_value(&json!(180_000)), Some(180_000));
        assert_eq!(positive_threshold_value(&json!("180000")), Some(180_000));
        assert_eq!(positive_threshold_value(&json!(180_000.0)), None);
        assert_eq!(positive_threshold_value(&json!(true)), None);
        assert_eq!(positive_threshold_value(&json!(0)), None);
    }

    #[test]
    fn request_gate_requires_opt_in_route_and_no_checkpoint_gate() {
        let eligible = settings("gpt-5.6", "https://api.openai.com/v1");
        assert_eq!(
            native_compaction_context_management(&eligible),
            Some(vec![
                json!({"type": "compaction", "compact_threshold": DEFAULT_COMPACT_THRESHOLD})
            ])
        );
        let mut disabled = eligible.clone();
        disabled.enabled = false;
        assert!(native_compaction_context_management(&disabled).is_none());
        let mut compression_off = eligible.clone();
        compression_off.compression_enabled = false;
        assert!(native_compaction_context_management(&compression_off).is_none());
        let mut checkpoint = eligible.clone();
        checkpoint.checkpoint_required = true;
        assert!(native_compaction_context_management(&checkpoint).is_none());
        let mut xai = eligible.clone();
        xai.is_xai_responses = true;
        assert!(native_compaction_context_management(&xai).is_none());
        let mut endpoint_off = eligible.clone();
        endpoint_off.endpoint_native_compaction = false;
        assert!(native_compaction_context_management(&endpoint_off).is_none());
        let mut wrong = eligible.clone();
        wrong.model = "gpt-5.1".into();
        assert!(native_compaction_context_management(&wrong).is_none());
        let mut proxy = eligible.clone();
        proxy.base_url = Some("https://proxy.example/v1".into());
        assert!(native_compaction_context_management(&proxy).is_none());
        proxy.trusted_openai_native_proxy = true;
        assert!(native_compaction_context_management(&proxy).is_some());
    }

    #[test]
    fn rejection_categories_and_checkpoint_helpers() {
        assert!(is_native_compaction_rejection(
            "400 unknown parameter context_management",
            Some(400)
        ));
        assert!(!is_native_compaction_rejection(
            "500 error echoing context_management compact_threshold unknown",
            Some(500)
        ));
        assert!(!is_native_compaction_rejection(
            "context_management echoed without rejection language",
            Some(400)
        ));
        let checkpoint = json!({"type": "compaction", "encrypted_content": "CHECKPOINT"});
        assert!(has_compaction_checkpoint(std::slice::from_ref(&checkpoint)));
        assert!(!has_compaction_checkpoint(&[
            json!({"type": "compaction", "encrypted_content": " "})
        ]));
        let prior = vec![
            json!({"type": "reasoning", "encrypted_content": "r"}),
            checkpoint.clone(),
        ];
        let newer = vec![json!({"type": "reasoning", "encrypted_content": "n"})];
        assert_eq!(
            merge_interim_reasoning_items(&prior, &newer),
            vec![
                checkpoint.clone(),
                json!({"type": "reasoning", "encrypted_content": "n"})
            ]
        );
        assert_eq!(
            merge_interim_reasoning_items(&prior, std::slice::from_ref(&checkpoint)),
            [checkpoint]
        );
    }

    #[test]
    fn pruning_retains_newest_user_within_budget_and_keeps_checkpoints() {
        let checkpoint = json!({"type": "compaction", "encrypted_content": "synthetic"});
        let items = vec![
            json!({"type": "message", "role": "user", "content": "OLDER ASK"}),
            json!({"type": "message", "role": "assistant", "content": "done"}),
            json!({"type": "message", "role": "user", "content": format!("CURRENT ASK: {}", "x".repeat(400))}),
            checkpoint.clone(),
            json!({"type": "message", "role": "assistant", "content": "post"}),
        ];
        let original = items.clone();
        let pruned = prune_pre_checkpoint_items(
            &items,
            RETAINED_USER_MESSAGE_TOKEN_BUDGET.min(20),
            RETAINED_SUMMARY_TOKEN_BUDGET,
            true,
            &[],
        );
        assert_eq!(items, original);
        assert_eq!(pruned[0], checkpoint);
        assert_eq!(pruned[1]["role"], "user");
        let text = pruned[1]["content"].as_str().unwrap();
        assert!(text.starts_with("CURRENT ASK:"));
        assert!(approx_tokens(text) <= 20);
        assert_eq!(pruned[2]["content"], "post");
        assert!(
            !pruned
                .iter()
                .any(|item| item.to_string().contains("OLDER ASK"))
        );
    }

    #[test]
    fn pruning_typed_parts_and_summaries_match_upstream_rules() {
        let checkpoint = json!({"type": "compaction", "encrypted_content": "c"});
        let user = json!({
            "type": "message",
            "role": "user",
            "content": [
                {"type": "input_text", "text": "abcd", "metadata": {"index": 0}},
                {"type": "input_text", "text": "efghijkl", "metadata": {"index": 1}},
                {"type": "input_text", "text": "trailing", "metadata": {"index": 2}}
            ]
        });
        let pruned = prune_pre_checkpoint_items(
            &[user.clone(), checkpoint.clone()],
            2,
            RETAINED_SUMMARY_TOKEN_BUDGET,
            true,
            &[],
        );
        assert_eq!(pruned[0], checkpoint);
        assert_eq!(
            pruned[1]["content"],
            json!([
                {"type": "input_text", "text": "abcd", "metadata": {"index": 0}},
                {"type": "input_text", "text": "efgh", "metadata": {"index": 1}}
            ])
        );
        // Mixed text+image boundary is not sliced and never substitutes an older ask.
        let mixed = json!({
            "type": "message",
            "role": "user",
            "content": [
                {"type": "input_text", "text": "CURRENT".repeat(20)},
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}
            ]
        });
        let pruned = prune_pre_checkpoint_items(
            &[
                json!({"role": "user", "content": "old"}),
                mixed,
                checkpoint.clone(),
            ],
            2,
            RETAINED_SUMMARY_TOKEN_BUDGET,
            true,
            &[],
        );
        assert!(
            !pruned
                .iter()
                .any(|item| item.get("role") == Some(&json!("user")))
        );
        // Image-only user item is retained whole at one-token cost.
        let image_only = json!({
            "type": "message",
            "role": "user",
            "content": [{"type": "input_image", "image_url": "data:image/png;base64,BBBB"}]
        });
        let pruned = prune_pre_checkpoint_items(
            &[image_only.clone(), checkpoint.clone()],
            1,
            RETAINED_SUMMARY_TOKEN_BUDGET,
            true,
            &[],
        );
        assert_eq!(pruned[0], checkpoint);
        assert_eq!(pruned[1], image_only);
        // Summary retained whole and deduplicated, never sliced.
        let summary = json!({"type": "message", "role": "assistant", "content": format!("{SUMMARY_PREFIX}\nbody")});
        let pruned = prune_pre_checkpoint_items(
            &[
                json!({"role": "user", "content": "older"}),
                json!({"role": "assistant", "content": format!("{SUMMARY_PREFIX}\nbody")}),
                summary.clone(),
                checkpoint.clone(),
            ],
            RETAINED_USER_MESSAGE_TOKEN_BUDGET,
            RETAINED_SUMMARY_TOKEN_BUDGET,
            true,
            &[],
        );
        assert_eq!(
            pruned
                .iter()
                .filter(|item| item.to_string().contains(SUMMARY_PREFIX))
                .count(),
            1
        );
    }

    #[test]
    fn source_based_summary_retention_survives_lossy_conversion() {
        let checkpoint = json!({"type": "compaction", "encrypted_content": "c"});
        let items = vec![
            json!({"type": "function_call_output", "call_id": "c1", "output": "lossy"}),
            checkpoint.clone(),
        ];
        let sources = vec![
            json!({"role": "assistant", "content": format!("{SUMMARY_PREFIX}\nold summary")}),
            json!({"role": "assistant", "content": ""}),
        ];
        let pruned = prune_pre_checkpoint_items(
            &items,
            RETAINED_USER_MESSAGE_TOKEN_BUDGET,
            RETAINED_SUMMARY_TOKEN_BUDGET,
            true,
            &sources,
        );
        assert_eq!(pruned[0], checkpoint);
        assert_eq!(pruned[1]["role"], "assistant");
        assert!(
            pruned[1]["content"]
                .as_str()
                .unwrap()
                .contains("old summary")
        );
    }
}
