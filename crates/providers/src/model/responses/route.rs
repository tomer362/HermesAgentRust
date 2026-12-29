//! Responses endpoint routing, issuer identity and encrypted-reasoning provenance, mirroring
//! upstream `agent/codex_responses_adapter.py` (`responses_endpoint_quirks`,
//! `_classify_responses_issuer`, `_wire_model_identity`, `strip_unverified_reasoning_items`)
//! and `agent/transports/codex.py` (`classify_responses_route`).

use hermes_contracts::Message;
use reqwest::Url;
use serde_json::Value;

/// Responses wire quirks of an endpoint, from a claiming provider profile's `responses_*` fields.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ResponsesQuirks {
    pub(crate) replay_item_ids: bool,
    pub(crate) prompt_cache_key: bool,
    pub(crate) issuer_kind: &'static str,
    pub(crate) native_compaction: bool,
    pub(crate) profile_reasoning: bool,
    pub(crate) trusts_completed_status: bool,
}

impl Default for ResponsesQuirks {
    fn default() -> Self {
        Self {
            replay_item_ids: true,
            prompt_cache_key: true,
            issuer_kind: "",
            native_compaction: true,
            profile_reasoning: false,
            trusts_completed_status: true,
        }
    }
}

fn host(base_url: &str) -> String {
    Url::parse(base_url.trim())
        .ok()
        .and_then(|url| {
            url.host_str()
                .map(|host| host.trim_end_matches('.').to_ascii_lowercase())
        })
        .unwrap_or_default()
}

fn host_matches(host: &str, domain: &str) -> bool {
    host == domain
        || host
            .strip_suffix(domain)
            .is_some_and(|rest| rest.ends_with('.'))
}

/// `_is_openai_api_origin`: exact host only.
pub(super) fn is_openai_api_origin(base_url: &str) -> bool {
    host(base_url) == "api.openai.com"
}

/// `classify_responses_route` host predicates: exact-host-or-subdomain, never substring.
pub(super) fn is_xai_responses(base_url: &str) -> bool {
    host(base_url) == "api.x.ai"
}

pub(super) fn is_codex_backend(base_url: &str) -> bool {
    let Ok(url) = Url::parse(base_url.trim()) else {
        return false;
    };
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_ascii_lowercase();
    host_matches(&host, "chatgpt.com")
        && url
            .path()
            .to_ascii_lowercase()
            .contains("/backend-api/codex")
}

/// `responses_endpoint_quirks`: the generic wire when no registered profile claims the host.
/// The port has no dynamic provider plugins; all shipped profiles use the generic quirks.
pub(super) fn endpoint_quirks(base_url: &str) -> ResponsesQuirks {
    let _ = base_url;
    ResponsesQuirks::default()
}

/// `_classify_responses_issuer`: stable identifier for the endpoint minting encrypted reasoning.
pub(super) fn classify_issuer(
    base_url: &str,
    is_xai: bool,
    is_codex: bool,
    endpoint: ResponsesQuirks,
) -> String {
    if is_xai {
        return "xai_responses".to_owned();
    }
    if !endpoint.issuer_kind.is_empty() {
        return endpoint.issuer_kind.to_owned();
    }
    if is_codex {
        return "codex_backend".to_owned();
    }
    if base_url.trim().is_empty() {
        return "other".to_owned();
    }
    format!("other:{}", normalize_route_base_url(base_url.trim()))
}

/// `normalize_route_base_url`: canonicalize only proven-equivalent URL components.
pub(super) fn normalize_route_base_url(raw: &str) -> String {
    if raw.is_empty() {
        return String::new();
    }
    if raw.chars().any(|c| (c as u32) <= 0x20) {
        return raw.to_owned();
    }
    let had_query_delimiter = raw.split('#').next().unwrap_or("").contains('?');
    let Ok(parsed) = Url::parse(raw) else {
        return raw.to_owned();
    };
    if parsed.host_str().is_none() {
        return raw.to_owned();
    }
    let mut normalized = parsed.to_string();
    if let Some(hash) = normalized.find('#') {
        normalized.truncate(hash);
    }
    // url serialization already lowercases scheme/host and drops default ports.
    let query = parsed.query().unwrap_or("");
    let path_len = normalized.find('?').unwrap_or(normalized.len());
    if normalized[..path_len].ends_with('/') {
        normalized.remove(path_len - 1);
    }
    if had_query_delimiter && query.is_empty() && !normalized.ends_with('?') {
        normalized.push('?');
    }
    normalized
}

/// `_canonical_issuer_kind`: persisted `other:<url>` stamps may carry raw trailing slash / case.
pub(super) fn canonical_issuer_kind(kind: Option<&str>) -> Option<String> {
    kind.map(|kind| {
        if let Some(url) = kind.strip_prefix("other:") {
            classify_issuer(url, false, false, ResponsesQuirks::default())
        } else {
            kind.to_owned()
        }
    })
}

const CODEX_900K_BASES: [&str; 9] = [
    "gpt-5.6-sol",
    "gpt-5.6-terra",
    "gpt-5.6-luna",
    "gpt-6-sol",
    "gpt-6-luna",
    "gpt-5.4",
    "gpt-daybreak-blue-latest",
    "gpt-6-astra",
    "gpt-6.1-sol",
];

fn is_codex_900k_base(slug: &str) -> bool {
    if slug.is_empty() || slug.ends_with("-900k") {
        return false;
    }
    if CODEX_900K_BASES.contains(&slug) {
        return true;
    }
    const SNAPSHOT_BASES: [&str; 5] = [
        "gpt-5.6-sol",
        "gpt-5.6-terra",
        "gpt-5.6-luna",
        "gpt-6-sol",
        "gpt-6-luna",
    ];
    SNAPSHOT_BASES.iter().any(|base| {
        slug.strip_prefix(base)
            .and_then(|rest| rest.strip_prefix('-'))
            .is_some_and(|date| {
                date.len() == 10
                    && date.as_bytes()[4] == b'-'
                    && date.as_bytes()[7] == b'-'
                    && date
                        .bytes()
                        .enumerate()
                        .all(|(i, b)| i == 4 || i == 7 || b.is_ascii_digit())
            })
    })
}

/// `strip_codex_context_variant_suffix`: remove a VALID `-900k` picker alias; keep vendor prefix.
pub(super) fn wire_model(model: &str) -> String {
    let raw = model.trim();
    let bare = raw
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .replace('_', "-");
    if let Some(base) = bare.strip_suffix("-900k")
        && is_codex_900k_base(base)
    {
        return raw[..raw.len() - "-900k".len()].to_owned();
    }
    raw.to_owned()
}

/// `_wire_model_identity`: canonical wire model stamped on encrypted reasoning.
pub(super) fn wire_model_identity(model: &str) -> Option<String> {
    let stripped = wire_model(model);
    let stripped = stripped.trim();
    (!stripped.is_empty()).then(|| stripped.to_owned())
}

const OPENAI_ALL_TURNS_FAMILIES: [&str; 4] = ["gpt-5.4", "gpt-5.5", "gpt-5.6", "gpt-6"];

/// `openai_reasoning_family`: family accepting `reasoning.context: "all_turns"` and sibling blobs.
pub(super) fn openai_reasoning_family(model: &str) -> Option<&'static str> {
    let name = model.trim().to_ascii_lowercase();
    OPENAI_ALL_TURNS_FAMILIES.iter().copied().find(|family| {
        name == *family
            || name.starts_with(&format!("{family}-"))
            || name.starts_with(&format!("{family}."))
    })
}

fn is_openai_api_issuer(issuer_kind: Option<&str>) -> bool {
    issuer_kind.is_some_and(|kind| {
        kind.strip_prefix("other:")
            .is_some_and(|url| host(url) == "api.openai.com")
    })
}

/// `_model_can_read_blob`: exact model everywhere; same all-turns family on api.openai.com.
pub(super) fn model_can_read_blob(
    issuer_kind: Option<&str>,
    item_model: Option<&str>,
    current_model: Option<&str>,
) -> bool {
    match (item_model, current_model) {
        (None, _) | (_, None) => true,
        (Some(item), Some(current)) if item == current => true,
        (Some(item), Some(current)) => {
            let family = openai_reasoning_family(current);
            family.is_some()
                && family == openai_reasoning_family(item)
                && is_openai_api_issuer(issuer_kind)
        }
    }
}

fn unverified_but_sent(
    item: &Value,
    issuer_kind: Option<&str>,
    issuer_model: Option<&str>,
) -> bool {
    let item_type = item
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("reasoning");
    if item_type == "compaction" {
        return false;
    }
    if item_type != "reasoning" {
        return false;
    }
    let kind = canonical_issuer_kind(item.get("_issuer_kind").and_then(Value::as_str));
    let model = item.get("_issuer_model").and_then(Value::as_str);
    if kind.as_deref() == issuer_kind && model == issuer_model {
        return false;
    }
    (kind.is_none() || kind.as_deref() == issuer_kind)
        && model_can_read_blob(issuer_kind, model, issuer_model)
}

/// `strip_unverified_reasoning_items`: first `invalid_encrypted_content` rung. Drops only
/// replayed blobs not stamped by exactly the failing endpoint + model.
pub(super) fn strip_unverified_reasoning_items(
    history: &mut [Message],
    issuer_kind: Option<&str>,
    issuer_model: Option<&str>,
) -> usize {
    let mut removed = 0;
    for message in history {
        if let Some(items) = reasoning_mut(message) {
            let before = items.len();
            items.retain(|item| !unverified_but_sent(item, issuer_kind, issuer_model));
            removed += before - items.len();
        }
    }
    removed
}

/// Strip every encrypted reasoning/compaction item from the history copy (second rung).
pub(super) fn strip_all_reasoning(history: &mut [Message]) -> usize {
    let mut removed = 0;
    for message in history {
        if let Some(items) = reasoning_mut(message) {
            let before = items.len();
            items.retain(|item| {
                let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
                !(kind == "reasoning" || kind == "compaction")
                    || item
                        .get("encrypted_content")
                        .and_then(Value::as_str)
                        .is_none_or(|text| text.trim().is_empty())
            });
            removed += before - items.len();
        }
    }
    removed
}

pub(super) fn reasoning_mut(message: &mut Message) -> Option<&mut Vec<Value>> {
    match message {
        Message::Assistant { reasoning, .. } | Message::AssistantToolCalls { reasoning, .. } => {
            Some(reasoning)
        }
        Message::User { .. } | Message::Tool { .. } => None,
    }
}

pub(super) fn reasoning_items(message: &Message) -> &[Value] {
    match message {
        Message::Assistant { reasoning, .. } | Message::AssistantToolCalls { reasoning, .. } => {
            reasoning
        }
        Message::User { .. } | Message::Tool { .. } => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_classification_is_exact_host_and_path() {
        assert!(is_xai_responses("https://api.x.ai/v1"));
        assert!(!is_xai_responses("https://api.x.ai.attacker.test/v1"));
        assert!(is_codex_backend("https://chatgpt.com/backend-api/codex"));
        assert!(is_codex_backend("https://chatgpt.com/backend-api/codex/"));
        assert!(!is_codex_backend("https://chatgpt.com/v1"));
        assert!(!is_codex_backend(
            "https://evil.test/chatgpt.com/backend-api/codex"
        ));
        assert!(is_openai_api_origin("https://API.OPENAI.COM./v1"));
        assert!(!is_openai_api_origin(
            "https://relay.test/api.openai.com/v1"
        ));
    }

    #[test]
    fn issuer_kind_canonicalizes_trailing_slash_and_host_case() {
        let one = classify_issuer("https://h/v1", false, false, ResponsesQuirks::default());
        let two = classify_issuer("https://H/v1/", false, false, ResponsesQuirks::default());
        assert_eq!(one, two);
        assert_eq!(one, "other:https://h/v1");
        assert_eq!(
            canonical_issuer_kind(Some("other:https://H/v1/")).as_deref(),
            Some("other:https://h/v1")
        );
        assert_eq!(
            classify_issuer(
                "https://api.x.ai/v1",
                true,
                false,
                ResponsesQuirks::default()
            ),
            "xai_responses"
        );
        assert_eq!(
            classify_issuer(
                "https://chatgpt.com/backend-api/codex",
                false,
                true,
                ResponsesQuirks::default()
            ),
            "codex_backend"
        );
    }

    #[test]
    fn context_variant_suffix_only_strips_eligible_900k_aliases() {
        assert_eq!(wire_model("gpt-5.6-sol-900k"), "gpt-5.6-sol");
        assert_eq!(wire_model("openai/gpt-5.6-sol-900k"), "openai/gpt-5.6-sol");
        assert_eq!(
            wire_model("gpt-5.6-sol-2026-07-09-900k"),
            "gpt-5.6-sol-2026-07-09"
        );
        assert_eq!(wire_model("gpt-5.5-900k"), "gpt-5.5-900k");
        assert_eq!(wire_model("gpt-6.2-sol-900k"), "gpt-6.2-sol-900k");
    }

    #[test]
    fn sibling_models_only_read_blobs_on_openai_issuer() {
        let openai = "other:https://api.openai.com/v1";
        assert!(model_can_read_blob(
            Some(openai),
            Some("gpt-5.6-luna"),
            Some("gpt-5.6-terra")
        ));
        assert!(!model_can_read_blob(
            Some("other:https://relay.test/v1"),
            Some("gpt-5.6-luna"),
            Some("gpt-5.6-terra")
        ));
        assert!(!model_can_read_blob(
            Some(openai),
            Some("gpt-5.6-luna"),
            Some("gpt-5.5")
        ));
    }
}
